//! Resolve agent -> model -> provider; build Rig agent.

use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rig::DynModel;
use rig::agent::{
    Agent, AgentBuilder, AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction,
    DispatchEvent, HookContext, ModelTurnAction, ModelTurnFinished, OutcomeAction, OutcomeEvent,
    StepEventKind,
};
use rig::completion::message::AssistantContent;
use rig::completion::{Message, PromptError};
use rig::driver::Model;
use rig::run::policy::{InvalidToolCallAction, InvalidToolCallContext, InvalidToolCallReason};
use rig::effect::model_key;
use rig::handlers::Handlers;
use rig::http_client::DynHttpClient;
use rig::operation::Completion;
use rig::providers::anthropic::wire::{
    ANTHROPIC, AnthropicConfig, Dialect, Messages, Quirks, ToolInputStreaming,
};
use rig::providers::openai::OpenAIConfig;
use rig::tool::ToolContext;
use thiserror::Error;

use crate::notice::notice;
use crate::error::{CliError, Result};
use crate::session_tool::{self, SessionTool, SharedTools};
use outrig::config::{ApiStyle, Config, DEFAULT_TOOL_CALL_MAX, LlmProvider};

/// Hard max on tool calls per turn. The per-turn [`OutrigPromptHook`] trips
/// this and surfaces a controllable message. rig's own `max_turns` is a
/// backstop set a little higher: it counts *total* model calls (initial
/// completion + one continuation per tool call), so callers pass
/// `tool_call_max + 2` to preserve the effective allowance and keep the hook
/// -- not rig -- the limiter that fires first.
#[cfg_attr(not(feature = "internal-test-api"), allow(dead_code))]
pub const MAX_TOOL_CALLS: usize = DEFAULT_TOOL_CALL_MAX as usize;

/// Default byte ceiling applied to each individual MCP tool result before it
/// is handed to Rig and appended to model-visible chat history.
#[cfg_attr(not(feature = "internal-test-api"), allow(dead_code))]
pub const DEFAULT_TOOL_RESULT_MAX_BYTES: usize =
    outrig::config::DEFAULT_TOOL_RESULT_MAX_BYTES as usize;

/// Default per-request HTTP timeout for remote providers when
/// `request-timeout-secs` is unset (see `doc/reference/config.md`). Generous
/// enough not to truncate long reasoning completions, and above typical proxy
/// timeouts so a client-side timeout never races a still-in-flight server
/// request.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 600;

/// Output-token ceiling for a Claude identifier this build of rig has no
/// published ceiling for -- typically a model newer than the pinned rig, or a
/// proxy's own naming. Anthropic rejects a request that carries no ceiling at
/// all, so *something* has to fill the gap; see `build_agent`'s Anthropic arm
/// for when this one does.
///
/// High enough that a real reply is not clipped, and below every
/// current-generation ceiling. An identifier whose true limit is *lower* (the
/// 3.x families) draws a 400 from Anthropic naming that limit -- loud, and
/// fixable with one config line, which is the trade this number is chosen for.
pub const ANTHROPIC_FALLBACK_MAX_TOKENS: u64 = 32_768;

/// Anthropic's own dialect under another name, for a model built not to ask
/// the API to drop stale thinking: rig asks only on the dialect it knows as
/// Anthropic's, so a request through this one carries neither the field nor
/// its beta. Same endpoint, same key, same quirks.
const ANTHROPIC_UNBOUND: Dialect = Dialect {
    name: "anthropic-unbound",
    quirks: Quirks::anthropic(),
    ..ANTHROPIC
};

pub mod failover;
pub mod retry;

/// Failures that surface while walking `agents -> models -> providers` or
/// constructing the Rig client. Wrapped into [`crate::error::OutrigError`]
/// at the top level via `#[from]`.
#[derive(Debug, Error)]
pub enum LlmResolveError {
    #[error(
        "agent {name:?} is not defined; pass --agent <name> or set \
         default-agent in config. Known agents: {known}"
    )]
    UnknownAgent { name: String, known: String },

    #[error("agent {agent:?} omits 'model' and no default-model is set")]
    AgentMissingModel { agent: String },

    #[error("no model selected; pass --model <name> or set default-model in config")]
    MissingModel,

    #[error("model {name:?} is not defined under [models.<name>]")]
    UnknownModel { name: String },

    #[error("provider {name:?} is not defined under [providers.<name>]")]
    UnknownProvider { name: String },

    #[error(
        "provider {name:?} uses a provider style this build of outrig does \
         not know how to reach"
    )]
    UnsupportedProvider { name: String },

    /// A `[models.<name>]` row that is neither shape. Validation rejects it and
    /// `Model::source` panics on it, so this is reachable only through a
    /// `ModelSourceRef` variant added after this match was written.
    #[error("model {model:?} names neither a provider nor an alias")]
    ModelHasNoProvider { model: String },

    /// Every candidate of an alias was rejected before the session started.
    /// `tried` is pre-rendered one candidate per line: a list of three that
    /// fail for three different reasons is exactly the case a single-line
    /// error wastes an afternoon on.
    #[error("no usable model for alias {alias:?}; tried:\n{tried}")]
    NoUsableAliasCandidate { alias: String, tried: String },

    #[error("failed to build rig client: {0}")]
    RigClientBuild(String),
}

/// Runtime-shaped provider view -- mirrors the config `LlmProvider` enum, but
/// with the env-var-backed `ApiKeyRef` already resolved to a plain `String`.
/// Variants are kept in sync with `LlmProvider`'s.
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedProvider {
    ChatCompletions {
        base_url: String,
        api_key: String,
        request_timeout_secs: Option<u64>,
        retry_budget_secs: Option<u64>,
    },
    Responses {
        base_url: String,
        api_key: String,
        request_timeout_secs: Option<u64>,
        retry_budget_secs: Option<u64>,
    },
    Messages {
        base_url: String,
        api_key: String,
        request_timeout_secs: Option<u64>,
        retry_budget_secs: Option<u64>,
    },
}

impl ResolvedProvider {
    /// This provider's retry budget, the top-level value already folded in.
    /// `None` is an answer -- "the compiled default" -- not an absence.
    fn retry_budget_secs(&self) -> Option<u64> {
        match self {
            Self::ChatCompletions {
                retry_budget_secs, ..
            }
            | Self::Responses {
                retry_budget_secs, ..
            }
            | Self::Messages {
                retry_budget_secs, ..
            } => *retry_budget_secs,
        }
    }
}

/// One concrete `[models.<name>]` row a session may run against, fully
/// resolved.
///
/// These five fields used to sit directly on [`ResolvedAgent`], describing the
/// one row a session had picked. Under failover they travel *per candidate*: an
/// alias over three provider-equivalent rows resolves to three of these, and
/// the chain moves between them within one `completion()` call. Everything that
/// is a property of the *agent* rather than of the row it runs on -- the
/// preamble, the temperature, the tool limits -- stays on `ResolvedAgent`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedCandidate {
    /// The *concrete* `[models.<name>]` row: never the alias's name, per
    /// candidate as much as per session.
    pub model_name: String,
    pub model_identifier: String,
    pub provider_name: String,
    pub provider: ResolvedProvider,
    /// This row's output-token ceiling: the agent's if it set one, this
    /// model's otherwise.
    ///
    /// Per candidate because the fallback half is, and because a chain that
    /// moved the identifier while keeping candidate one's ceiling would send a
    /// number the new endpoint never agreed to.
    pub max_tokens: Option<u32>,
}

/// Fully-resolved view of one agent: every knob the agent loop needs to
/// build a Rig client and run a turn.
///
/// The api-key is resolved from the env at construction time. The struct
/// lives in the agent loop, not in session metadata, so it should never get
/// serialized.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedAgent {
    /// `None` for a session that named no agent: `outrig run` with neither
    /// `--agent` nor `default-agent`. Every knob below then comes from the
    /// top-level config and the built-in defaults, exactly as it would for an
    /// `[agents.<name>]` block with no keys set.
    pub agent_name: Option<String>,
    /// The rows this session may run against, in preference order, and never
    /// empty.
    ///
    /// One element for a direct model name or a single-target alias, which is
    /// every pre-failover session and stays exactly that. More than one only
    /// for a multi-candidate alias, where the extras are what a mid-turn
    /// failure moves to. The first is what every reader that wants "the model"
    /// means, which is why [`primary`](Self::primary) exists rather than
    /// indexing at each site.
    pub candidates: Vec<ResolvedCandidate>,
    /// The name the caller asked for, when it was an alias standing for the
    /// candidates below; `None` when no alias was involved. Kept beside them
    /// rather than replacing them so attribution can show the hop while every
    /// per-model key stays on the concrete row.
    pub alias_name: Option<String>,
    /// `None` sends no system prompt at all. That is what an agent which omits
    /// `preamble` resolves to, and what every agentless session resolves to.
    pub preamble: Option<String>,
    pub temperature: Option<f32>,
    pub tool_call_max: usize,
    pub tool_result_max_bytes: usize,
    /// Maximum subagent nesting depth: the primary is the root at depth 1, and
    /// an agent at depth `D` may launch subagents while `D < subagent_depth_max`.
    pub subagent_depth_max: u32,
    /// Maximum number of live subagents this agent may launch at once.
    pub subagent_width_max: u32,
    pub image: Option<String>,
}

impl ResolvedAgent {
    /// The first candidate: the row this session runs against until something
    /// fails.
    ///
    /// Every reader that predates failover means this one, so it is a method
    /// rather than an index at each site -- and the `expect` states the
    /// invariant once. Resolution builds the list from a walk that either
    /// yields at least one candidate or returns an error, so an empty chain is
    /// a construction bug rather than a config the user can write.
    pub fn primary(&self) -> &ResolvedCandidate {
        self.candidates
            .first()
            .expect("a resolved agent always has at least one candidate")
    }

    /// The candidates after the first: what a mid-turn failure moves to, in
    /// order. Empty for every single-candidate session.
    ///
    /// For attribution. A chain means one session can span two models, so the
    /// banner names the fallbacks up front rather than leaving the first move
    /// to be the first the user hears of them.
    pub fn fallback_names(&self) -> Vec<&str> {
        self.candidates[1..]
            .iter()
            .map(|candidate| candidate.model_name.as_str())
            .collect()
    }

    /// The concrete row this session runs against. See [`primary`](Self::primary).
    pub fn model_name(&self) -> &str {
        &self.primary().model_name
    }

    /// The wire identifier the first candidate sends.
    pub fn model_identifier(&self) -> &str {
        &self.primary().model_identifier
    }

    /// The `[providers.<name>]` entry serving the first candidate.
    pub fn provider_name(&self) -> &str {
        &self.primary().provider_name
    }

    /// The first candidate's resolved provider.
    pub fn provider(&self) -> &ResolvedProvider {
        &self.primary().provider
    }

    /// The first candidate's output-token ceiling.
    #[cfg_attr(not(feature = "internal-test-api"), allow(dead_code))]
    pub fn max_tokens(&self) -> Option<u32> {
        self.primary().max_tokens
    }

    /// The model as it should be *shown*: `alias -> concrete` when an alias was
    /// involved, and the bare name otherwise.
    ///
    /// One function behind every surface that prints a model name -- the
    /// banner, the subagent launch trace, and the transcript header -- because
    /// static selection is otherwise invisible by construction. Picking a
    /// candidate from a list because of an environment variable is exactly the
    /// kind of decision that stays hidden until it is wrong.
    ///
    /// The arrow appears only when an alias was actually involved, so a direct
    /// model name prints exactly what it printed before aliases existed.
    pub(crate) fn model_display(&self) -> String {
        match &self.alias_name {
            Some(alias) => format!("{alias} -> {}", self.model_name()),
            None => self.model_name().to_string(),
        }
    }
}

/// Why a concrete model is not a candidate this build could pick.
///
/// Every arm that has a canonical error elsewhere *is* that error rather than a
/// second wording of it, so the same misconfiguration reads identically whether
/// the user named the model directly or reached it through an alias -- the
/// drift this predicate exists to prevent.
#[derive(Debug)]
pub(crate) enum Unselectable {
    /// No `[models.<name>]` row, or one naming no provider. Unreachable through
    /// either caller today, since both feed names that came out of
    /// `Config::model_candidates`; kept so the predicate stays total on a
    /// hand-built config.
    NotConcrete,
    /// Carries the resolver's own error for the two cases it also reports.
    AsResolved(LlmResolveError),
    /// The rendered `ApiKeyError` -- unset, or not valid UTF-8. Held as text
    /// because `ApiKeyRef::resolve` returns the library crate's `OutrigError`.
    ApiKey(String),
    /// `ApiKeyError` has no "set but empty" variant, so this one is ours.
    ApiKeyEmpty(String),
}

impl std::fmt::Display for Unselectable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConcrete => write!(f, "names neither a provider nor an alias"),
            Self::AsResolved(e) => write!(f, "{e}"),
            Self::ApiKey(message) => write!(f, "{message}"),
            Self::ApiKeyEmpty(var) => write!(f, "api-key env var {var} is set but empty"),
        }
    }
}

/// Whether this build could actually reach `model_name`, which must be a
/// concrete (provider-shape) row.
///
/// The one predicate behind two callers -- [`first_selectable`] below and
/// `subagent::usable_model_names`, which advertises a name when any of its
/// candidates passes. They were separate filters that agreed by coincidence.
///
/// The bar is "not a guaranteed failure" rather than "works". A wrong key and a
/// down endpoint are both invisible from here and stay so -- no network I/O, no
/// client construction, so the synchronous schema-building path can call it.
///
/// It predicts one later stage: the api-key resolution in
/// `resolve_agent_with_overrides`. A precondition added there without being
/// added here goes stale silently -- aliases would pick a candidate that then
/// dies, and the subagent schema would over-advertise.
///
/// One divergence is deliberate: an *empty* api-key variable counts as unset,
/// where `ApiKeyRef::resolve` accepts it (`std::env::var` returns `Ok("")` for
/// `FOO=`) and the request then fails at the endpoint with a provider-side auth
/// error. Making `resolve` reject empty values would move an existing error
/// path for direct model names, which is a separate decision -- so the two
/// differ on purpose, in the safe direction: under-advertise, never
/// over-advertise.
///
/// Reads `provider` directly rather than through `Model::source()`, which
/// panics on an unvalidated row. This must stay total.
pub(crate) fn selectability(
    cfg: &Config,
    model_name: &str,
) -> std::result::Result<(), Unselectable> {
    let model = cfg.models.get(model_name).ok_or(Unselectable::NotConcrete)?;
    let provider_name = model.provider.as_deref().ok_or(Unselectable::NotConcrete)?;
    let provider = cfg.providers.get(provider_name).ok_or_else(|| {
        Unselectable::AsResolved(LlmResolveError::UnknownProvider {
            name: provider_name.to_string(),
        })
    })?;
    let known_style = matches!(
        model.effective_style(provider),
        ApiStyle::ChatCompletions | ApiStyle::Responses | ApiStyle::Messages
    );
    match provider {
        LlmProvider::ChatCompletions { api_key, .. }
        | LlmProvider::Responses { api_key, .. }
        | LlmProvider::Messages { api_key, .. }
            if known_style =>
        {
            // Through `resolve` rather than `env::var` so "not set" and "not
            // valid UTF-8" read exactly as they will when the session resolves.
            match api_key.resolve() {
                Ok(value) if !value.is_empty() => Ok(()),
                Ok(_) => Err(Unselectable::ApiKeyEmpty(api_key.var_name().to_string())),
                Err(e) => Err(Unselectable::ApiKey(e.to_string())),
            }
        }
        // `LlmProvider` and `ApiStyle` are `#[non_exhaustive]`: a style this
        // function has not been taught about, the provider's or the model's
        // own, is not selectable.
        _ => Err(Unselectable::AsResolved(
            LlmResolveError::UnsupportedProvider {
                name: provider_name.to_string(),
            },
        )),
    }
}

/// The first candidate this build could reach, or every candidate paired with
/// why it was skipped.
///
/// Shared by the alias selector and `subagent::usable_model_names` so the
/// *traversal* is common, not just the per-candidate predicate: a future
/// selection rule cannot land in one and not the other.
///
/// Selection is deliberately blind to whether an endpoint is *up* -- building a
/// remote client does no I/O, so this answers "am I configured for this" and
/// not "is this working". Moving to another candidate when one fails mid-turn
/// is a separate mechanism.
pub(crate) fn first_selectable<'a>(
    cfg: &Config,
    candidates: &[&'a str],
) -> std::result::Result<&'a str, Vec<(&'a str, Unselectable)>> {
    // Infallible indexing: `selectable_candidates` returns `Ok` only for a
    // non-empty list.
    selectable_candidates(cfg, candidates).map(|kept| kept[0])
}

/// *Every* candidate this build could reach, in preference order, or every
/// candidate paired with why it was skipped.
///
/// The failover counterpart of [`first_selectable`], and the same traversal:
/// selection answers "am I configured for this", so a chain is built from the
/// candidates that pass it and failover decides among *those* which is working.
/// Dropping the unreachable ones here rather than at the first turn is what
/// keeps a chain from spending a move on a candidate whose api-key was never
/// set.
///
/// Returns `Err` only when nothing survives, carrying the same per-candidate
/// reasons a single selection would have reported.
pub(crate) fn selectable_candidates<'a>(
    cfg: &Config,
    candidates: &[&'a str],
) -> std::result::Result<Vec<&'a str>, Vec<(&'a str, Unselectable)>> {
    let mut kept = Vec::new();
    let mut tried = Vec::new();
    for candidate in candidates {
        match selectability(cfg, candidate) {
            Ok(()) => kept.push(*candidate),
            Err(reason) => tried.push((*candidate, reason)),
        }
    }
    if kept.is_empty() { Err(tried) } else { Ok(kept) }
}

/// [`selectable_candidates`] with the alias's name attached, rendering the
/// failure as one line per candidate.
///
/// Only reached when there is a genuine choice to make -- a single-target alias
/// resolves its one target directly, so this never turns a legible single-model
/// error into a list of one. The per-candidate shape is for the case worth
/// serving: three candidates failing for three different reasons, where one
/// line costs the user an afternoon.
fn select_candidates<'a>(cfg: &Config, alias: &str, candidates: &[&'a str]) -> Result<Vec<&'a str>> {
    selectable_candidates(cfg, candidates).map_err(|tried| {
        let rows: Vec<_> = tried
            .iter()
            .map(|(name, reason)| (*name, reason.to_string()))
            .collect();
        LlmResolveError::NoUsableAliasCandidate {
            alias: alias.to_string(),
            tried: render_candidate_reasons(&rows),
        }
        .into()
    })
}

/// One line per candidate: the name, padded so the reasons align, and why that
/// candidate is not the one serving this turn.
///
/// Shared by the two halves of the same message. The static half reports it
/// when no candidate is *selectable* at resolve time; the chain reports it when
/// every selectable candidate has *failed* mid-turn. Same list, same question
/// from the user's side -- "what did you try, and what went wrong with each" --
/// at two different moments, so one renderer rather than two that drift on
/// alignment or separator with nothing failing.
pub(crate) fn render_candidate_reasons(rows: &[(&str, String)]) -> String {
    let width = rows.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    rows.iter()
        .map(|(name, reason)| format!("  {name:width$} -- {reason}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Walk `cfg.agents -> models -> providers` to resolve every knob the agent
/// loop needs. Bails with a descriptive error if a reference is dangling or
/// the api-key env var is unset.
///
/// `agent_name` is optional: `None` resolves the *agentless* session that
/// `outrig run` starts when neither `--agent` nor `default-agent` names one.
/// That case behaves as an `[agents.<name>]` block with no keys set -- no
/// preamble, no image hint, every limit from the top-level config -- so the
/// only thing it still needs from somewhere is a model.
///
/// Each lookup is re-checked here -- the function does not assume
/// `cfg.validate()` was called -- so errors carry the resolution context
/// (which agent, which model) regardless.
#[cfg_attr(not(feature = "internal-test-api"), allow(dead_code))]
pub fn resolve_agent(cfg: &Config, agent_name: Option<&str>) -> Result<ResolvedAgent> {
    resolve_agent_with_overrides(cfg, agent_name, None)
}

pub fn resolve_agent_with_overrides(
    cfg: &Config,
    agent_name: Option<&str>,
    model_override: Option<&str>,
) -> Result<ResolvedAgent> {
    // The agentless session resolves against an empty agent rather than a
    // parallel code path, so every fallback below is written once and cannot
    // drift between the two cases.
    let empty;
    let agent = match agent_name {
        Some(name) => cfg.agents.get(name).ok_or_else(|| {
            let known = if cfg.agents.is_empty() {
                "(none)".to_string()
            } else {
                cfg.agents
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            LlmResolveError::UnknownAgent {
                name: name.to_string(),
                known,
            }
        })?,
        None => {
            empty = outrig::config::Agent::default();
            &empty
        }
    };

    let model_name = model_override
        .or(agent.model.as_deref())
        .or(cfg.default_model.as_deref())
        .ok_or_else(|| match agent_name {
            Some(agent) => LlmResolveError::AgentMissingModel {
                agent: agent.to_string(),
            },
            None => LlmResolveError::MissingModel,
        })?;

    let root = cfg
        .models
        .get(model_name)
        .ok_or_else(|| LlmResolveError::UnknownModel {
            name: model_name.to_string(),
        })?;
    let mut alias_name = None;

    // A model names either a provider that serves it or other models it stands
    // for. Branching on the shape rather than on how many candidates an alias
    // happens to flatten to is what keeps the no-alias path *textually* the
    // code it has always been, rather than merely arguably equivalent to it.
    //
    // Read from the raw field rather than through `Model::source()`, which
    // panics on a row that is both shapes or neither. This function promises
    // above that it does not assume `cfg.validate()` ran, and a hand-built or
    // mutated `Config` can reach it through the library API -- a promise of a
    // `Result` has to be kept with a `Result`.
    let concrete: Vec<&str> = if root.alias.is_some() {
        let candidates = cfg
            .model_candidates(model_name)
            .map_err(|e| CliError::Outrig(e.into()))?;

        let chain = match candidates.as_slice() {
            // One candidate is renaming, not choosing. Resolve it exactly as if
            // the user had typed it, rather than filtering it: that keeps every
            // existing error with its own text *and its own remedy* -- an unset
            // api key names the variable rather than becoming one line of a
            // list.
            [only] => vec![*only],
            // Every selectable candidate, not just the first: the extras are
            // the chain a mid-turn failure moves along. Selection still drops
            // the ones this build could never reach, so failover only ever
            // chooses among candidates that were configured.
            _ => select_candidates(cfg, model_name, &candidates)?,
        };

        alias_name = Some(model_name);
        chain
    } else {
        vec![model_name]
    };

    // From here down each row resolves exactly as the single row did before
    // aliases existed -- the loop is the only new thing.
    let mut resolved = Vec::with_capacity(concrete.len());
    for name in concrete {
        resolved.push(resolve_candidate(cfg, agent, name)?);
    }

    Ok(ResolvedAgent {
        agent_name: agent_name.map(str::to_string),
        candidates: resolved,
        alias_name: alias_name.map(str::to_string),
        preamble: agent.preamble.clone(),
        temperature: agent.temperature,
        tool_call_max: agent
            .tool_call_max
            .or(cfg.tool_call_max)
            .unwrap_or(DEFAULT_TOOL_CALL_MAX) as usize,
        tool_result_max_bytes: agent
            .tool_result_max
            .or(cfg.tool_result_max)
            .unwrap_or(outrig::config::DEFAULT_TOOL_RESULT_MAX_BYTES)
            as usize,
        subagent_depth_max: agent
            .subagent_depth_max
            .or(cfg.subagent_depth_max)
            .unwrap_or(outrig::config::DEFAULT_SUBAGENT_DEPTH_MAX),
        subagent_width_max: agent
            .subagent_width_max
            .or(cfg.subagent_width_max)
            .unwrap_or(outrig::config::DEFAULT_SUBAGENT_WIDTH_MAX),
        image: agent.image.clone(),
    })
}

/// Resolve one concrete `[models.<name>]` row against the provider serving it.
///
/// Lifted out of [`resolve_agent_with_overrides`] whole when failover made the
/// resolution happen `N` times instead of once. Every error it raises names the
/// row it was resolving, so a chain's candidate reports the same text it would
/// have if the user had named it directly -- the property the static half's
/// `Unselectable` also exists to preserve.
fn resolve_candidate(
    cfg: &Config,
    agent: &outrig::config::Agent,
    model_name: &str,
) -> Result<ResolvedCandidate> {
    let model = cfg
        .models
        .get(model_name)
        .ok_or_else(|| LlmResolveError::UnknownModel {
            name: model_name.to_string(),
        })?;

    let Some(provider_name) = model.provider.as_deref() else {
        // A row that is neither shape. Validation rejects it on every load
        // path, so this is reachable only through a `Config` built or mutated
        // in code -- which is exactly the case the check above exists for. Say
        // what is wrong rather than looking up the empty string and blaming a
        // provider named "".
        return Err(LlmResolveError::ModelHasNoProvider {
            model: model_name.to_string(),
        }
        .into());
    };

    let provider =
        cfg.providers
            .get(provider_name)
            .ok_or_else(|| LlmResolveError::UnknownProvider {
                name: provider_name.to_string(),
            })?;

    // `LlmProvider` and `ApiStyle` are `#[non_exhaustive]` and live in another
    // crate, so neither match below can be exhaustive: a new style that forgets
    // its arm lands in the fallback instead of failing to compile. There is no
    // generic way to reach a style this build has no client for, so say so
    // rather than guess at one.
    let unsupported = || LlmResolveError::UnsupportedProvider {
        name: provider_name.to_string(),
    };
    // Every style's row holds the same keys, so they are read from whichever
    // the provider is, and the model's own `style`, else the provider's, says
    // which protocol they are used in.
    let (LlmProvider::ChatCompletions {
        base_url,
        api_key,
        request_timeout_secs,
        retry_budget_secs,
        ..
    }
    | LlmProvider::Responses {
        base_url,
        api_key,
        request_timeout_secs,
        retry_budget_secs,
        ..
    }
    | LlmProvider::Messages {
        base_url,
        api_key,
        request_timeout_secs,
        retry_budget_secs,
        ..
    }) = provider
    else {
        return Err(unsupported().into());
    };
    let base_url = base_url.clone();
    let api_key = api_key.resolve()?;
    let request_timeout_secs = request_timeout_secs.or(cfg.request_timeout_secs);
    let retry_budget_secs = retry_budget_secs.or(cfg.retry_budget_secs);
    let resolved_provider = match model.effective_style(provider) {
        ApiStyle::ChatCompletions => ResolvedProvider::ChatCompletions {
            base_url,
            api_key,
            request_timeout_secs,
            retry_budget_secs,
        },
        ApiStyle::Responses => ResolvedProvider::Responses {
            base_url,
            api_key,
            request_timeout_secs,
            retry_budget_secs,
        },
        ApiStyle::Messages => ResolvedProvider::Messages {
            base_url,
            api_key,
            request_timeout_secs,
            retry_budget_secs,
        },
        _ => return Err(unsupported().into()),
    };

    Ok(ResolvedCandidate {
        // The *concrete* row, never the alias. The name the caller asked for
        // rides in `ResolvedAgent::alias_name` instead.
        model_name: model_name.to_string(),
        // Every style names its model the same way: the configured identifier,
        // falling back to the model's own name.
        model_identifier: model
            .identifier
            .clone()
            .unwrap_or_else(|| model_name.to_string()),
        provider_name: provider_name.to_string(),
        provider: resolved_provider,
        // The agent's ceiling wins; the model's is the fallback. A model that
        // carries one covers every agent pointed at it, which is what an
        // Anthropic identifier rig does not recognize needs -- it has no
        // provider-side default and errors without a ceiling from somewhere.
        //
        // Per candidate because the fallback half is: two rows in one chain can
        // publish different ceilings, and the one that travels must be the one
        // belonging to the row actually being called.
        max_tokens: agent.max_tokens.or(model.max_tokens),
    })
}

/// The output-token ceiling one candidate sends, next to the one configured.
///
/// Carried out of [`build_agent_with_ceilings`] because the two differ on the
/// Anthropic arm -- a configured value above the identifier's published
/// ceiling is lowered, and an unset one becomes rig's ceiling or outrig's
/// fallback -- and the operator-facing warning for a cut-off report has to
/// name the number that reached the wire (#258). Elsewhere `sent` is the
/// configured value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EffectiveCeiling {
    /// The `[models.<name>]` row, never the alias's name.
    pub(crate) model_name: String,
    /// What the agent's or model's `max-tokens` said.
    pub(crate) configured: Option<u32>,
    /// What the candidate's requests carry; `None` when no ceiling is sent.
    pub(crate) sent: Option<u32>,
}

impl EffectiveCeiling {
    fn new(candidate: &ResolvedCandidate, sent: Option<u32>) -> Self {
        Self {
            model_name: candidate.model_name.clone(),
            configured: candidate.max_tokens,
            sent,
        }
    }
}

/// A Rig agent over a failover chain of the resolved candidates: rig's runner,
/// and the chain it dispatches every model call to, which is what a turn
/// reads of the agent's model -- a 0.45 `Agent` has no public model of its
/// own.
pub struct BuiltAgent {
    agent: Agent,
    chain: failover::FailoverModel,
    tool_call_max: usize,
}

/// A built agent, by what its chain was built over. Every agent's model is a
/// chain, of one candidate when no alias names more; the variant says which
/// provider style a lone candidate was, for a caller that checks the style a
/// model resolved to.
pub enum RigAgent {
    ChatCompletions(BuiltAgent),
    Responses(BuiltAgent),
    Messages(BuiltAgent),
    /// A multi-candidate alias: a chain that moves between provider-equivalent
    /// rows when one fails mid-turn, which may span both styles.
    Failover(BuiltAgent),
}

/// The retry policy every remote provider gets, from the provider's
/// `retry-budget-secs` or [`DEFAULT_RETRY_BUDGET_SECS`]. Both retry layers take
/// the same one, so `retry-budget-secs = 0` switches off both.
///
/// `retry-budget-secs` is not the whole policy: the default carries a second,
/// much shorter bound for a call that never reaches the endpoint, which config
/// cannot reach. It never widens this one -- the loop applies whichever is
/// smaller -- so `0` still means no retries anywhere. See
/// [`RetryPolicy::connect_budget`].
///
/// [`RetryPolicy::connect_budget`]: retry::RetryPolicy::connect_budget
///
/// [`DEFAULT_RETRY_BUDGET_SECS`]: outrig::config::DEFAULT_RETRY_BUDGET_SECS
fn retry_policy(retry_budget_secs: Option<u64>) -> retry::RetryPolicy {
    retry::RetryPolicy {
        budget: std::time::Duration::from_secs(
            retry_budget_secs.unwrap_or(outrig::config::DEFAULT_RETRY_BUDGET_SECS),
        ),
        ..retry::RetryPolicy::default()
    }
}

/// The HTTP client every remote provider gets: one per-request timeout, from
/// the provider's `request-timeout-secs`, then the top-level default, then
/// [`DEFAULT_REQUEST_TIMEOUT_SECS`],
/// wrapped in the transient-retry loop `policy` bounds. Shared so neither
/// default can drift between the styles.
fn remote_http_client(
    request_timeout_secs: Option<u64>,
    policy: retry::RetryPolicy,
) -> Result<retry::RetryingHttpClient> {
    let timeout =
        std::time::Duration::from_secs(request_timeout_secs.unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS));
    // Two ceilings, on two different things. `timeout` bounds the whole
    // request, and is high because a non-streaming completion answers only
    // when the model has finished. `connect_timeout` bounds getting connected
    // at all, which no completion is waiting on -- without it, a host that
    // silently drops packets would hold an attempt open for the full request
    // timeout, and the retry loop's much shorter budget for an endpoint that
    // never answered could not stop it (see [`retry::CONNECT_TIMEOUT`]).
    //
    // No redirect is followed. reqwest drops `Authorization` from a request a
    // redirect sends to another origin, but not `x-api-key`, the header
    // Anthropic's wire carries the key in, and a `307` or `308` sends the
    // conversation again besides. A redirect is taken as any other status that
    // is not a success: the call fails, and the address it names is sent
    // nothing.
    let builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(retry::CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());

    // Unit tests point providers at loopback fixtures. reqwest picks up
    // `HTTP_PROXY` / `ALL_PROXY` automatically and has no loopback exemption of
    // its own, so on a machine behind a proxy every fixture request would be
    // sent to that proxy instead of the fixture -- leaking the request and
    // hanging the test rather than failing it usefully. Real runs keep
    // automatic proxy detection, which is how a user reaches a hosted provider
    // from behind one.
    #[cfg(test)]
    let builder = builder.no_proxy();

    let inner = builder
        .build()
        .map_err(|e| LlmResolveError::RigClientBuild(e.to_string()))?;
    Ok(retry::RetryingHttpClient::new(inner, policy))
}

/// Build a Rig `Agent` ready to receive a turn. Preamble, sampling params,
/// and the dynamic-tool list come from `resolved` plus the caller-supplied
/// MCP-backed adapters.
///
/// Building does no I/O: each candidate gets an HTTP client, handed to Rig.
pub async fn build_agent(resolved: &ResolvedAgent, tools: Vec<SessionTool>) -> Result<RigAgent> {
    build_agent_with_ceilings(resolved, tools)
        .await
        .map(|(agent, _)| agent)
}

/// [`build_agent`], also returning each candidate's [`EffectiveCeiling`] in
/// chain order, for a caller that has to describe the ceiling in effect.
pub(crate) async fn build_agent_with_ceilings(
    resolved: &ResolvedAgent,
    tools: Vec<SessionTool>,
) -> Result<(RigAgent, Vec<EffectiveCeiling>)> {
    // One policy for the whole chain, so its `chain_deadline` is the same
    // handle in every candidate's HTTP client and model wrapper. Arming it once
    // per `completion()` call is what bounds the chain's worst case at one
    // budget rather than one per candidate.
    //
    // The budget itself comes from the first candidate's provider. A chain
    // spanning providers that disagree on `retry-budget-secs` has no single
    // right answer, and the head of a preference order is the defensible one --
    // it is the endpoint the user said to use. A head that inherits the
    // compiled default has still answered, so a later candidate's override does
    // not govern it. A chain of one is bounded by the one provider it has.
    let policy = retry_policy(resolved.provider().retry_budget_secs());

    let mut candidates: Vec<Box<dyn failover::Candidate>> =
        Vec::with_capacity(resolved.candidates.len());
    let mut ceilings = Vec::with_capacity(resolved.candidates.len());
    for candidate in &resolved.candidates {
        let (built, ceiling) = build_candidate(candidate, &policy)?;
        candidates.push(built);
        ceilings.push(ceiling);
    }

    let chain = failover::FailoverModel::new(candidates, policy);
    let built = BuiltAgent {
        agent: finish_agent(chain.clone(), resolved, tools)?,
        chain,
        tool_call_max: resolved.tool_call_max,
    };
    let agent = match (resolved.candidates.len(), resolved.provider()) {
        (1, ResolvedProvider::ChatCompletions { .. }) => RigAgent::ChatCompletions(built),
        (1, ResolvedProvider::Responses { .. }) => RigAgent::Responses(built),
        (1, ResolvedProvider::Messages { .. }) => RigAgent::Messages(built),
        _ => RigAgent::Failover(built),
    };
    Ok((agent, ceilings))
}

/// Build one link of the chain: its client, its retry stack, its model, and
/// the ceiling its calls carry, behind the object-safe shim a chain holds.
///
/// Every candidate takes the *chain's* policy rather than its own provider's,
/// so they share one deadline. The rest -- the client, the ceiling precedence,
/// the Anthropic cap -- is per candidate.
fn build_candidate(
    candidate: &ResolvedCandidate,
    policy: &retry::RetryPolicy,
) -> Result<(Box<dyn failover::Candidate>, EffectiveCeiling)> {
    match &candidate.provider {
        ResolvedProvider::ChatCompletions {
            base_url,
            api_key,
            request_timeout_secs,
            ..
        } => {
            let http = remote_http_client(*request_timeout_secs, policy.clone())?;
            let answered = http.answered();
            // Chat Completions, never Responses: an OpenAI-compatible proxy
            // serves `/chat/completions`, and the configured `base-url` is
            // sent as written.
            let model = OpenAIConfig::new(api_key.as_str())
                .with_base_url(base_url)
                .connect(DynHttpClient::new(http))
                .chat(&candidate.model_identifier);
            Ok((
                link(candidate, policy, model, candidate.max_tokens, None, answered),
                EffectiveCeiling::new(candidate, candidate.max_tokens),
            ))
        }
        ResolvedProvider::Responses {
            base_url,
            api_key,
            request_timeout_secs,
            ..
        } => {
            let http = remote_http_client(*request_timeout_secs, policy.clone())?;
            let answered = http.answered();
            // `{base-url}/responses`, the whole conversation on every call.
            let model = OpenAIConfig::new(api_key.as_str())
                .with_base_url(base_url)
                .connect(DynHttpClient::new(http))
                .responses(&candidate.model_identifier);
            Ok((
                Box::new(
                    failover::ModelCandidate::new(
                        retry::RetryingModel::new(model, policy.clone()).with_answered(answered),
                        &candidate.model_name,
                        &candidate.model_identifier,
                        candidate.max_tokens,
                        None,
                    )
                    .stateless(),
                ),
                EffectiveCeiling::new(candidate, candidate.max_tokens),
            ))
        }
        ResolvedProvider::Messages {
            base_url,
            api_key,
            request_timeout_secs,
            ..
        } => {
            let http = remote_http_client(*request_timeout_secs, policy.clone())?;
            let answered = http.answered();
            let http = DynHttpClient::new(http);
            // Rig's client owns the protocol: `x-api-key`, the
            // `anthropic-version` header, `POST {base-url}/v1/messages`, and the
            // native content blocks. It also normalizes a trailing `/v1` or
            // `/messages` off the configured base URL.
            //
            // Calls ask for `drop_block`, as rig does for a model it knows to
            // bind its thinking, until the endpoint refuses that and they go
            // through the same model built not to ask.
            let (bound, max_tokens) = anthropic_model(
                AnthropicConfig::new(api_key.as_str()).with_base_url(base_url),
                http.clone(),
                candidate,
            );
            let (unbound, _) = anthropic_model(
                AnthropicConfig::with_key(&ANTHROPIC_UNBOUND, api_key.as_str())
                    .with_base_url(base_url),
                http,
                candidate,
            );
            Ok((
                link(candidate, policy, bound, Some(max_tokens), Some(unbound), answered),
                EffectiveCeiling::new(candidate, Some(max_tokens)),
            ))
        }
    }
}

/// `model`, retried under `policy`, as `candidate`'s link of the chain: its
/// calls carry `max_tokens`, and a body rig rejects is read from `answered`,
/// its client's, for the finish reason (#742). With `unbound`, they go through
/// it instead once the endpoint has refused a request that asked for
/// `drop_block`. What every provider's link shares.
fn link<M>(
    candidate: &ResolvedCandidate,
    policy: &retry::RetryPolicy,
    model: M,
    max_tokens: Option<u32>,
    unbound: Option<M>,
    answered: retry::AnsweredBody,
) -> Box<dyn failover::Candidate>
where
    M: Into<DynModel<Completion>>,
{
    let retried = |model: M| {
        retry::RetryingModel::new(model, policy.clone()).with_answered(answered.clone())
    };
    let binding = unbound.map(|model| failover::Binding::new(retried(model)));
    Box::new(failover::ModelCandidate::new(
        retried(model),
        &candidate.model_name,
        &candidate.model_identifier,
        max_tokens,
        binding,
    ))
}

/// One candidate's Anthropic model at `config` over `http`, and the
/// output-token ceiling that reaches the wire with it.
///
/// Precedence, highest first: the agent's or model's `max-tokens` (already
/// merged into the candidate by `resolve_candidate`), then rig's published
/// ceiling for an identifier it recognizes, then ours. Anthropic rejects a
/// request carrying no ceiling at all, so the last tier has to exist; filling
/// it *silently* is the failure mode the warning exists to prevent. Under a
/// chain it runs per candidate, which is what makes the ceiling travel with
/// the identifier instead of staying candidate one's.
///
/// Tier 2 is also a cap, not only a default. A configured ceiling above what
/// this identifier can serve is a request the API refuses outright, so the
/// whole turn fails rather than being cut short -- lowering it is the only
/// outcome that runs at all, and the number is not invented, it is what the
/// model publishes. Only reachable for an identifier rig recognizes; for one
/// it does not there is no ceiling to compare against, and outrig guesses
/// none.
///
/// The number handed back is the one in force, whichever tier it came from:
/// it is what the chain puts on every request, and what
/// `report_textless_completion` names when a reply is cut off at it.
///
/// Rig sends no `cache_control` unless asked, so without prompt caching every
/// request pays full price for the whole history. Asked, it marks the last
/// tool and the last system block -- the part every call shares -- and the
/// last block of the last user message, which is the breakpoint that moves as
/// the history grows. Three of the four breakpoints a request may carry, at
/// the default five-minute TTL. `tests/anthropic_mock.rs` pins them.
///
/// The model sends its tools without `eager_input_streaming`: nothing here
/// streams, and a gateway that does not know the field refuses the request.
fn anthropic_model(
    config: AnthropicConfig,
    http: DynHttpClient,
    candidate: &ResolvedCandidate,
) -> (Model<Messages>, u32) {
    let mut model = config.connect(http).completion(&candidate.model_identifier);
    // rig's own ceiling for the identifier, from its catalog, or none for one
    // it does not recognize -- which is the signal the fallback below keys off.
    let published = model.wire.default_max_tokens;
    let max_tokens = match (candidate.max_tokens, published) {
        (Some(want), Some(ceiling)) => u64::from(want).min(ceiling),
        (Some(want), None) => u64::from(want),
        (None, Some(ceiling)) => ceiling,
        (None, None) => {
            warn_fallback_ceiling(candidate);
            ANTHROPIC_FALLBACK_MAX_TOKENS
        }
    };
    model.wire.default_max_tokens = Some(max_tokens);
    model.wire = model
        .wire
        .with_prompt_caching()
        .with_tool_input_streaming(ToolInputStreaming::Off);
    (model, u32::try_from(max_tokens).unwrap_or(u32::MAX))
}

/// Say, once per model, that outrig picked an output-token ceiling nobody asked
/// for.
///
/// The whole hazard of a fallback ceiling is that a reply cut off at it looks
/// like a bad model rather than a config gap, so the operator hears about it
/// before the first turn. Not once per *build*: `build_agent` runs again on
/// `/sidecar add` and once more per subagent launch, and a fan-out of subagents
/// repeating an identical line would bury the traces around it.
///
/// Keyed per concrete model rather than by a process-wide `Once`, which is what
/// failover asks of it: a chain builds several candidates, and a `Once` would
/// spend the warning on the first and stay silent about a second candidate with
/// a different published ceiling -- exactly the case where a reply cut short
/// reads as the model's doing. The name is the concrete row, so two agents on
/// one model still warn once between them.
fn warn_fallback_ceiling(candidate: &ResolvedCandidate) {
    static WARNED: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    // The guard drops with the condition's temporary, so the warning below is
    // printed unlocked.
    if !WARNED
        .lock()
        .expect("fallback ceiling warnings")
        .insert(candidate.model_name.clone())
    {
        return;
    }
    notice!(
        "[outrig] {} has no published output-token ceiling in this build, so turns \
         are capped at {ANTHROPIC_FALLBACK_MAX_TOKENS}. Set [models.{}].max-tokens \
         (or the agent's) to choose your own.",
        candidate.model_identifier, candidate.model_name,
    );
}

impl RigAgent {
    /// Run one user turn: prompt the model, drive the model->tool->model loop,
    /// extend `history` with everything emitted (user prompt + tool turns +
    /// final assistant reply), and return the assistant's text reply.
    ///
    /// The per-turn [`OutrigPromptHook`] prints `[outrig] tool call: ...` to
    /// stderr for every tool invocation and terminates the loop after
    /// the resolved tool-call max. If the hook terminates the loop, Rig
    /// returns the partial chat history it had accumulated; outrig splices in
    /// that new suffix so the user can send a follow-up prompt to continue.
    /// A turn whose later model call fails for good, or whose future is
    /// dropped part-way (Ctrl-C), keeps its partial history the same way, up
    /// to its latest model call -- see [`OutrigPromptHook`]'s `checkpoint`.
    pub async fn run_turn(&self, prompt: &str, history: &mut Vec<Message>) -> Result<TurnEnd> {
        let hook = OutrigPromptHook::new(self.tool_call_max());
        self.run_turn_with(prompt, history, hook).await
    }

    /// Run one round for a subagent: traces carry `label`, and the last result
    /// of each tool batch carries whatever the parent has queued through
    /// `injections` to the model.
    ///
    /// Subagent outcomes come from `outrig__set_result`, not from this return
    /// value -- the text is for the transcript log, and
    /// [`TurnEnd::stopped`] is the cause the round driver passes on to the
    /// parent when nothing was published.
    pub async fn run_turn_captured(
        &self,
        prompt: &str,
        history: &mut Vec<Message>,
        label: &str,
        injections: InjectionSource,
    ) -> Result<TurnEnd> {
        // Scoped around the whole round, not only the hook: the lines rig's
        // own layers print -- a retry, a failover move, a textless turn --
        // come from below the hook, where there is nothing to ask for a label.
        // See `TURN_LABEL`.
        with_turn_label(label, async move {
            let hook = OutrigPromptHook::for_subagent(self.tool_call_max(), label, injections);
            self.run_turn_with(prompt, history, hook).await
        })
        .await
    }

    /// What was built, whichever variant it is.
    fn built(&self) -> &BuiltAgent {
        match self {
            RigAgent::ChatCompletions(built)
            | RigAgent::Responses(built)
            | RigAgent::Messages(built)
            | RigAgent::Failover(built) => built,
        }
    }

    fn tool_call_max(&self) -> usize {
        self.built().tool_call_max
    }

    /// The one dispatch both turn kinds share; they differ only in `hook`.
    async fn run_turn_with(
        &self,
        prompt: &str,
        history: &mut Vec<Message>,
        hook: OutrigPromptHook,
    ) -> Result<TurnEnd> {
        run_turn_inner(&self.built().agent, prompt, history, hook).await
    }

    /// The candidates of a chain that answered a model call since this was last
    /// asked, as indices into [`ResolvedAgent::candidates`] -- the chain is
    /// built from that list in order -- ascending (#265).
    ///
    /// Empty for a single-candidate agent, whose one candidate is index 0 and
    /// the model it was launched on. For a chain it is what a transcript needs
    /// to attribute a round honestly: a launch label names the head, but a call
    /// that failed over was answered by a later candidate.
    pub(crate) fn take_answered(&self) -> Vec<usize> {
        match self {
            RigAgent::Failover(built) => built.chain.take_answered(),
            // Read anyway, so a lone candidate's record does not grow for the
            // session.
            RigAgent::ChatCompletions(built)
            | RigAgent::Responses(built)
            | RigAgent::Messages(built) => {
                built.chain.take_answered();
                Vec::new()
            }
        }
    }
}

/// A [`RigAgent`] plus the recipe to rebuild it when `/sidecar add` grows
/// the tool list mid-session. The rig agent's toolset is frozen at build
/// time, so [`RebuildingAgent::extend_mcp_tools`] only marks the agent stale;
/// the next [`RebuildingAgent::run_turn`] rebuilds over the full list
/// (a fresh HTTP client, so the first turn after a rebuild re-handshakes rather
/// than reusing the pooled connection).
///
/// What it adds also joins the session's [`SharedTools`], which subagents
/// launch from: growing the primary is the only way the session gains a tool,
/// so no later launch misses one. Only MCP tools go that way -- the `outrig__`
/// launch tools hold a subagent registry, which holds that list.
///
/// Interior mutability (`RefCell`/`Cell`) because the wrapper is shared by
/// `&` between the REPL's prompt path and its `/sidecar` command; the
/// binary's runtime is current-thread and callbacks run sequentially, so
/// borrows never overlap and none is held across an await.
pub struct RebuildingAgent {
    resolved: ResolvedAgent,
    tools: RefCell<Vec<SessionTool>>,
    /// The session's MCP tools, without the built-ins `tools` also holds.
    mcp_tools: SharedTools,
    dirty: Cell<bool>,
    // The agent rides in an inner `Rc` so a turn clones it out and never
    // holds the `RefCell` borrow across the run_turn await (a rebuild in a
    // later turn just swaps the Rc).
    agent: RefCell<Rc<RigAgent>>,
}

impl RebuildingAgent {
    /// Wrap an already-built agent. The first build stays with the caller
    /// so any error it raises surfaces there.
    pub fn new(
        agent: RigAgent,
        tools: Vec<SessionTool>,
        mcp_tools: SharedTools,
        resolved: ResolvedAgent,
    ) -> Self {
        Self {
            resolved,
            tools: RefCell::new(tools),
            mcp_tools,
            dirty: Cell::new(false),
            agent: RefCell::new(Rc::new(agent)),
        }
    }

    /// Append MCP tool adapters, here and to the shared list, and mark the
    /// agent stale; the next [`RebuildingAgent::run_turn`] rebuilds over the
    /// extended list.
    pub fn extend_mcp_tools(&self, new: Vec<SessionTool>) {
        self.mcp_tools.extend(new.iter().cloned());
        self.tools.borrow_mut().extend(new);
        self.dirty.set(true);
    }

    /// Snapshot view of the current tool list. Do not hold across an await.
    pub fn tools(&self) -> Ref<'_, [SessionTool]> {
        Ref::map(self.tools.borrow(), Vec::as_slice)
    }

    /// The per-result byte ceiling the agent was resolved with; adapters
    /// built for tools added mid-session use the same limit.
    pub fn tool_result_max_bytes(&self) -> usize {
        self.resolved.tool_result_max_bytes
    }

    /// Rebuild the agent if the tool list grew since the last turn, then
    /// delegate to [`RigAgent::run_turn`].
    pub async fn run_turn(&self, prompt: &str, history: &mut Vec<Message>) -> Result<TurnEnd> {
        self.rebuild_if_stale().await?;
        let turn_agent = self.agent.borrow().clone();
        turn_agent.run_turn(prompt, history).await
    }
}

impl RebuildingAgent {
    /// Rebuild the agent over the tool list if it grew since it was built. The
    /// history the next turn is sent outlives the agent, so the rebuilt chain
    /// takes up who answered each reply in it.
    async fn rebuild_if_stale(&self) -> Result<()> {
        if !self.dirty.get() {
            return Ok(());
        }
        let tools_snapshot = self.tools.borrow().clone();
        let rebuilt = build_agent(&self.resolved, tools_snapshot).await?;
        rebuilt
            .built()
            .chain
            .inherit_issuers(&self.agent.borrow().built().chain);
        *self.agent.borrow_mut() = Rc::new(rebuilt);
        self.dirty.set(false);
        Ok(())
    }
}

/// How a turn ended, for callers that need more than the text.
///
/// The agent loop has always known the difference between "the model finished"
/// and "we cut it off", but [`handle_prompt_error`] used to flatten both into
/// the same string. A subagent round needs the distinction: a round stopped
/// part-way published nothing *because* it was stopped, and telling its parent
/// only that it "stopped without calling outrig__set_result" names the symptom
/// and drops the cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEnd {
    /// The assistant's closing text.
    pub reply: String,
    /// Why the loop was cut short, when it was. `None` means the model
    /// finished on its own.
    pub stopped: Option<TurnStop>,
    /// Non-text assistant content recovered from a turn whose `reply` came
    /// back blank -- reasoning, in practice.
    ///
    /// Rig's `output` is the concatenation of the final turn's *text* parts
    /// only, so a turn that produced reasoning and nothing else arrives here
    /// as an empty string even though the model generated (and the user paid
    /// for) real content. Rig hands the structured turn back alongside it;
    /// this is what outrig salvages from it, so the work is reported rather
    /// than dropped. `None` whenever the reply has visible text -- blank, not
    /// non-empty, since a whitespace reply shows the user nothing and is
    /// salvaged from like any other ([`is_blank`]).
    pub recovered: Option<String>,
}

impl TurnEnd {
    /// A turn that ended with nothing to show and no reason given for it.
    ///
    /// The model finished on its own -- no hook stop, no dead endpoint, no
    /// exhausted budget -- and still produced no text. Every deliberate stop
    /// prints its own explanation on the way out, so this is the one outcome
    /// that would otherwise reach the user as pure silence, which reads as
    /// outrig having ignored the prompt.
    /// Whitespace does not count as a reply, matching
    /// `report_textless_completion`'s reading of an all-whitespace text part.
    /// One predicate, so a turn cannot be textless to the model layer and
    /// spoken-for to this one.
    pub fn is_silent(&self) -> bool {
        is_blank(&self.reply) && self.stopped.is_none()
    }

    /// The one-line cause, for a subagent's parent.
    ///
    /// A parent that is only told its subagent "stopped without calling
    /// outrig__set_result" would read a model that never got to speak as a
    /// model that declined to report. Naming which of the two happened is the
    /// difference between a retry that might work and one that cannot.
    pub fn silent_reason(&self) -> &'static str {
        match self.recovered {
            Some(_) => {
                "the model ended its turn having produced only hidden reasoning and no reply \
                 text, which usually means it was cut off at the provider's output-token ceiling"
            }
            None => "the model ended its turn without producing any content at all",
        }
    }

    /// What to tell the user about a silent turn, recovered content included.
    ///
    /// Kept beside [`TurnEnd::is_silent`] so the REPL and a subagent round
    /// describe the same outcome the same way.
    pub fn silent_report(&self) -> String {
        let mut report = format!("[outrig] {}.", self.silent_reason());
        if let Some(recovered) = &self.recovered {
            report.push_str(" Recovered reasoning follows.\n");
            report.push_str(recovered);
        }
        report
    }
}

/// Whether a reply is anything the user could actually have seen.
///
/// Whitespace is not: it renders as a blank line and tells them nothing.
/// Several sites need this question answered the same way -- whether to salvage
/// the turn's non-text content, and whether the turn was silent -- and they
/// disagreed once already, which put a turn in the state of being reported as
/// having produced nothing while its reasoning sat unread. Named, so they
/// cannot drift apart again.
fn is_blank(reply: &str) -> bool {
    reply.trim().is_empty()
}

/// Salvage a display string from a final turn that carried no text.
///
/// Only reasoning is recoverable in practice; images and tool calls either
/// cannot be rendered here or mean the turn was not textless in the first
/// place. Returns `None` when there is nothing worth showing, so the caller
/// can say "nothing at all" rather than print an empty block.
///
/// Blankness is [`is_blank`] here too, for that contract to hold: a reasoning
/// block that is all whitespace is nothing worth showing, and returning it
/// would have `silent_reason` claim the model produced hidden reasoning and
/// `silent_report` promise "Recovered reasoning follows" above an empty block.
fn recover_non_text(content: &[AssistantContent]) -> Option<String> {
    let recovered = content
        .iter()
        .filter_map(|part| match part {
            // Redacted reasoning has no text to show.
            AssistantContent::Reasoning(reasoning) if !reasoning.redacted => {
                (!is_blank(&reasoning.text)).then(|| reasoning.text.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!is_blank(&recovered)).then_some(recovered)
}

/// Why a turn stopped short of the model finishing.
///
/// Both variants are recoverable and the REPL treats them alike -- end the
/// turn, keep the session. They part ways at a subagent round, which is why
/// this is an enum rather than a reason string plus a flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStop {
    /// The tool-call budget ran out, or a hook stopped the loop. Whatever the
    /// turn managed is spliced into the history, so it can be continued.
    Interrupted(String),
    /// The LLM endpoint stayed broken -- rate-limited, unreachable, or
    /// answering with nothing usable -- for as long as retries allowed.
    /// Whatever the turn completed before the failing call is spliced into the
    /// history, as for `Interrupted`. Only a turn that failed on its first call
    /// has nothing to splice, and only there is the prompt itself what wants
    /// resending. A subagent round publishes this as a *failed* round rather
    /// than a quiet stop: an unreachable endpoint is infrastructure for the
    /// parent to act on, not a report the model declined to write. A round
    /// that reported, and that its parent sent nothing since, keeps the report
    /// instead (#310).
    EndpointFailed(String),
}

impl TurnStop {
    /// The reason, for display.
    ///
    /// Exercised only by this module's own tests today -- callers so far have
    /// matched the variant directly to get an owned `String` -- but it stays a
    /// real inherent method (not a test helper) because it is the read-only
    /// counterpart callers that only need the text, not the variant, should
    /// reach for.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn reason(&self) -> &str {
        match self {
            Self::Interrupted(reason) | Self::EndpointFailed(reason) => reason,
        }
    }
}

/// Keeps what a turn completed if the turn is dropped while rig drives it.
///
/// The REPL drops an in-flight turn on Ctrl-C, and `Drop` is the only code that
/// runs then: no error comes back to splice from, so the tool calls the turn
/// already ran would leave with rig's copy of the history, and the next prompt
/// could run them again (#197). Armed only across rig's loop. Every way out
/// past it commits the turn's history itself, so once disarmed there is
/// nothing left for this to do.
struct KeepOnDrop<'h> {
    history: Option<&'h mut Vec<Message>>,
    hook: &'h OutrigPromptHook,
}

impl<'h> KeepOnDrop<'h> {
    fn arm(history: &'h mut Vec<Message>, hook: &'h OutrigPromptHook) -> Self {
        Self {
            history: Some(history),
            hook,
        }
    }

    /// Rig's loop is over: hand `history` back for the turn to commit.
    fn disarm(mut self) -> &'h mut Vec<Message> {
        self.history.take().expect("armed until disarmed")
    }
}

impl Drop for KeepOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(history) = self.history.take() {
            self.hook.keep_checkpoint(history);
        }
    }
}

/// Puts back what a turn's tool calls changed outside the conversation, for
/// every call whose result the turn's history ends up without.
///
/// `outrig__get_result` is why this exists. It moves the parent's read
/// position past the result it returns as the call runs, but the result
/// reaches the history only when the turn keeps it, and rig keeps a batch's
/// results together or not at all. A turn dropped while a later call in the
/// same batch was still running (Ctrl-C), or one that ended in an error, left
/// the result out of the history and the read position past it, so the next
/// read of a subagent that had gone idle blocked for good (#251). A steer that
/// went out on a tool result is taken back the same way: see
/// [`InjectionSource`].
///
/// Reaches the tool calls through the scope of rig's per-run [`ToolContext`],
/// which keeps this module unaware of the subagent registry, as
/// [`InjectionSource`] does. Settled in step with the history: what the hook's `checkpoint`
/// carries stands wherever the checkpoint is kept, everything stands wherever
/// rig's whole transcript is, and the rest is undone, newest first, when the
/// turn's last handle drops. A drop because it is the one way out every path
/// shares -- a turn dropped on Ctrl-C runs no other code.
#[derive(Clone, Default)]
pub struct TurnUndo(Arc<std::sync::Mutex<UndoLog>>);

#[derive(Default)]
struct UndoLog {
    /// The undos, in the order the tool calls that recorded them ran.
    entries: Vec<Box<dyn FnOnce() + Send>>,
    /// How many of `entries` the hook's checkpoint carries: those recorded
    /// before the turn's latest model call.
    carried: usize,
}

impl TurnUndo {
    /// The turn a tool call is part of, from the context rig hands the call.
    /// `None` outside a turn, where nothing is put back.
    ///
    /// Carried in the context's scope rather than as one of its values: a
    /// value is serialized with the context, and an undo is a closure.
    pub(crate) fn of(context: &ToolContext) -> Option<Arc<TurnUndo>> {
        context.scope::<TurnUndo>()
    }

    /// Record how to undo what the running tool call changed, should the turn's
    /// history not keep the call's result.
    pub(crate) fn record(&self, undo: impl FnOnce() + Send + 'static) {
        self.log().entries.push(Box::new(undo));
    }

    /// A model call is going out, and its checkpoint carries every tool call
    /// recorded so far.
    fn carry(&self) {
        let mut log = self.log();
        log.carried = log.entries.len();
    }

    /// The history kept the checkpoint: what it carries stands.
    fn keep_carried(&self) {
        let mut log = self.log();
        let carried = std::mem::take(&mut log.carried);
        log.entries.drain(..carried);
    }

    /// The history kept rig's whole transcript: everything stands.
    fn keep_all(&self) {
        let mut log = self.log();
        log.entries.clear();
        log.carried = 0;
    }

    /// The context that carries this log to the turn's tool calls.
    fn tool_context(&self) -> ToolContext {
        ToolContext::new().with_scope(Arc::new(self.clone()))
    }

    fn log(&self) -> std::sync::MutexGuard<'_, UndoLog> {
        self.0.lock().expect("turn-undo mutex poisoned")
    }
}

impl Drop for UndoLog {
    fn drop(&mut self) {
        // Newest first, so each undo finds things as its own call left them:
        // two reads of one subagent put back oldest first would leave the
        // position where the later read found it, not the earlier.
        while let Some(undo) = self.entries.pop() {
            undo();
        }
    }
}

async fn run_turn_inner(
    agent: &Agent,
    prompt: &str,
    history: &mut Vec<Message>,
    hook: OutrigPromptHook,
) -> Result<TurnEnd> {
    let max_turns = hook.max + 2;
    // Cloned rather than moved: the clone shares the hook's atomics, so it can
    // still be asked afterwards whether the stop was OutRig's doing.
    let observer = hook.clone();
    let turn = agent
        .prompt(prompt.to_string())
        .history(history.clone())
        .max_turns(max_turns)
        .tool_context(observer.undo.tool_context())
        .add_hook(hook);
    let kept = KeepOnDrop::arm(history, &observer);
    let result = turn.await;
    let history = kept.disarm();

    match result {
        Ok(response) => {
            // `output` is the final turn's *text* parts concatenated, so a turn
            // that produced only reasoning lands here as "". Rig hands the
            // structured turn back in `content`; consulting it is what keeps a
            // textless turn reportable instead of indistinguishable from a turn
            // that never happened.
            let output = response.output();
            let recovered = is_blank(&output)
                .then(|| recover_non_text(&response.content))
                .flatten();
            history.extend(response.messages);
            observer.undo.keep_all();
            Ok(TurnEnd {
                reply: output,
                // A hook stop normally surfaces as an error, but reading the
                // reason back unconditionally means a stop can never be lost to
                // a path that ends the run cleanly instead.
                stopped: observer.stop_reason().map(TurnStop::Interrupted),
                recovered,
            })
        }
        Err(other) => handle_prompt_error(other, history, &observer),
    }
}

/// What the user is told when the primary's turn ends early with its completed
/// work kept.
///
/// One line for every such end -- a hook stop, the tool-call max, an endpoint
/// that failed past the turn's first model call -- because each leaves the same
/// thing behind: history ending in tool calls and their answers, for the next
/// prompt to carry on from.
const PARTIAL_HISTORY_RETAINED: &str = "[outrig] partial history retained -- send another prompt \
     (e.g. \"continue\") to keep going, or \"/reset\" to drop it.";

/// What the user is told when the primary's turn ends having kept nothing: its
/// first model call failed, so the prompt itself is what wants resending.
const HISTORY_UNCHANGED: &str =
    "[outrig] history unchanged -- send the prompt again to retry, or \"/quit\" to stop.";

/// End the *turn* -- not the session -- because the endpoint failed.
///
/// The shared tail of [`handle_prompt_error`]'s three endpoint arms: a chain
/// that exhausted every candidate, one endpoint that stayed transiently broken
/// for its whole budget, and a response rig could not use. They differ in
/// `reason`, and the chain additionally prints its per-candidate report through
/// `tried`; everything after that is common.
///
/// The failed call's error carries no history, so what the turn completed
/// comes from the hook's checkpoint instead. Past the turn's first model call
/// the checkpoint holds tool calls that already ran, so the advice is the
/// "continue" the truncation paths give: sending the prompt again would run
/// them a second time. A turn that failed on its first call has nothing to
/// keep, and only there is the prompt itself what wants resending. A
/// subagent's round keeps its checkpoint the same way, for the parent's next
/// send to carry on from, but is given neither: see
/// [`OutrigPromptHook::turn_end_notice`]. No budget is named, because with
/// `retry-budget-secs = 0` there was none; the retry progress lines above name
/// it whenever there was one.
fn endpoint_failed(
    reason: String,
    tried: Option<&str>,
    history: &mut Vec<Message>,
    hook: &OutrigPromptHook,
) -> Result<TurnEnd> {
    let advice = if hook.keep_checkpoint(history) {
        PARTIAL_HISTORY_RETAINED
    } else {
        HISTORY_UNCHANGED
    };
    notice!("{}", hook.turn_end_notice(&reason, tried, advice));
    Ok(TurnEnd {
        // Nothing belongs on stdout: the model never spoke, or spoke only in
        // tool calls, which the history now holds. `repl.rs`'s
        // `if !reply.is_empty()` guard handles it.
        reply: String::new(),
        stopped: Some(TurnStop::EndpointFailed(reason)),
        // Nothing to salvage: the call that failed produced no turn to salvage
        // from. The `stopped` reason above is what gets reported.
        recovered: None,
    })
}

/// Turn a loop-ending error into a [`TurnEnd`], or pass it on.
///
/// `hook` is the turn's own hook, consulted to tell OutRig's deliberate stops
/// from a cancellation rig raised for itself. Both arrive as
/// `PromptError::Cancelled` and are indistinguishable by shape, so without
/// this an internal fault -- a driver protocol violation, say -- would be
/// reported to a subagent's parent as an ordinary "stopped before reporting",
/// which reads like the model's doing and hides a bug.
///
/// The remaining recoverable cases are the endpoint's doing: one that stayed
/// transiently broken -- rate-limited, or unreachable -- for the whole retry
/// budget, a chain whose candidates all failed with at least one of them that
/// way, and one that answered with a body rig could not turn into a
/// completion. Each used to end the process: the error reached `repl.rs`'s
/// `res?` and unwound past the REPL loop, tearing down the containers and
/// dropping the conversation. They end the *turn* instead, keeping what it
/// completed, so the user can wait out the window and carry on in the same
/// session.
fn handle_prompt_error(
    err: PromptError,
    history: &mut Vec<Message>,
    hook: &OutrigPromptHook,
) -> Result<TurnEnd> {
    // A whole chain gave up, which is a different claim from either of the two
    // below: `exhausted_transient_label`'s wording is about *one* endpoint that
    // stayed broken for its budget, and under a chain that sentence would be
    // false. The three do not depend on this order to stay apart -- they are
    // disjoint by the code the chain's report carries, and what keeps them so
    // is a property of `FailoverModel` rather than of the sequence here: a
    // chain aggregates its candidates into a report of its own class instead
    // of letting any one candidate's failure escape as the whole's.
    //
    // Whether a chain's exhaustion ends the turn or the process is the
    // question a single candidate's failure already answers, asked of all of
    // them: if even one failed for a reason a resend could fix -- a rate limit,
    // an unusable body -- then waiting and resending is worth advising. If
    // every one was terminal, a resend is futile and this has to end the
    // process exactly as the same failure on a lone candidate does. A revoked
    // key on all three vendors is not an outage to wait out.
    if let Some(chain) = failover::chain_exhausted_label(&err) {
        let recoverable = chain.recoverable;
        let tried = chain.tried.to_string();
        if !recoverable {
            // The message already carries every candidate and its reason, so
            // propagating it names them all without re-rendering.
            return Err(err.into());
        }
        return endpoint_failed(
            "every model candidate failed".to_string(),
            Some(&tried),
            history,
            hook,
        );
    }

    // Handled ahead of the match because it shares almost nothing with the
    // other two: the error carries no history, so what the turn keeps comes
    // from the hook's checkpoint, and there is no reply to print.
    if let Some(label) = retry::exhausted_transient_label(&err) {
        return endpoint_failed(
            format!("LLM endpoint failed and did not recover ({label})"),
            None,
            history,
            hook,
        );
    }

    // A response rig could not use, still unusable after `RetryingModel` spent
    // its attempts. Handled the same way, and for the same reasons.
    if let Some(detail) = retry::unusable_response_label(&err) {
        return endpoint_failed(
            format!("the model returned a response outrig could not use ({detail})"),
            None,
            history,
            hook,
        );
    }

    let (reason, chat_history) = match err {
        PromptError::Cancelled {
            reason,
            chat_history,
        } => match hook.stop_reason() {
            Some(ours) => (ours, chat_history),
            // Nothing in OutRig asked for this, so it is rig's own. Propagating
            // keeps it an error: the round driver treats it as a failed round,
            // which names it as a fault rather than a tidy stop.
            None => {
                return Err(PromptError::Cancelled {
                    reason,
                    chat_history,
                }
                .into());
            }
        },
        PromptError::MaxTurns {
            max_turns,
            chat_history,
            ..
        } => (
            format!("tool-call iteration max ({max_turns}) reached"),
            chat_history,
        ),
        other => return Err(other.into()),
    };
    notice!(
        "{}",
        hook.turn_end_notice(&reason, None, PARTIAL_HISTORY_RETAINED)
    );
    extend_history_with_new_suffix(history, chat_history);
    // Everything stands, not only what the checkpoint carries: the hook stops
    // the loop only at a model call, and rig runs out of turns only before
    // one, so every batch that ran is in rig's transcript. Rig's own
    // `MaxTurnsError` comes before the hook sees that call, so its last batch
    // is in the transcript but in no checkpoint.
    hook.undo.keep_all();
    Ok(TurnEnd {
        reply: format!("(turn ended: {reason})"),
        stopped: Some(TurnStop::Interrupted(reason)),
        // The reply above already says why the turn ended, and `stopped`
        // carries the reason for callers that need it.
        recovered: None,
    })
}

fn extend_history_with_new_suffix(history: &mut Vec<Message>, returned: Vec<Message>) {
    let existing_len = history.len();
    if returned.len() >= existing_len && returned[..existing_len] == history[..] {
        history.extend(returned.into_iter().skip(existing_len));
    } else {
        history.extend(returned);
    }
}

/// Supplies the steers a parent has queued for the round in flight, each
/// already marked as the parent's, to append to the last result of a tool
/// batch that a model call is going to read. `crate::subagent::injection` says
/// why a result, and why that one.
///
/// A closure rather than a concrete type so this module stays unaware of the
/// subagent registry: `subagent` hands one in that reads its queued steers.
/// What it returns counts as delivered, and it records on the turn's
/// [`TurnUndo`] how to take that back, for a turn whose history ends up
/// without the result.
pub type InjectionSource = Arc<dyn Fn(&TurnUndo) -> Vec<String> + Send + Sync>;

/// Consecutive identical failures before the model is told that repeating the
/// call is pointless.
const REPEAT_NUDGE_AT: u32 = 2;

/// Consecutive identical failures before the round is ended outright.
///
/// A nudge the model ignores twice is a nudge it is not reading. Past that the
/// remaining tool-call budget buys nothing, and ending the round hands the
/// parent its (failed) outcome now rather than after the budget drains.
const REPEAT_TERMINATE_AT: u32 = 4;

/// What to do about a tool call that keeps failing the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatVerdict {
    /// Nothing unusual -- first failure, a different call, or a success.
    Allow,
    /// Append a note to the model-visible result saying repetition will not
    /// help.
    Nudge,
    /// End the round.
    Stop,
}

/// Counts consecutive identical failing tool calls within one round.
///
/// A model that cannot act on a tool error tends to re-emit the identical call
/// rather than try something else, and every repeat costs a model call. Rig
/// hands back tool failures as ordinary results, so nothing else in the loop
/// notices; this does, and is deliberately keyed on the arguments too -- the
/// same tool called with *different* arguments is a model making progress, not
/// a model stuck.
///
/// Nothing here is specific to `outrig__set_result` -- any tool can be looped
/// on. It is withheld from the primary agent because a human is sitting in
/// front of that one and can interrupt it, while a subagent loops unattended
/// inside a parent's tool call. Enforced by construction: `for_subagent` is the
/// only constructor that sets the tracker.
#[derive(Debug, Default)]
pub struct RepeatTracker {
    /// The `(tool, args)` of the last failing call, absent once anything
    /// succeeds.
    last_failure: Option<(String, String)>,
    consecutive: u32,
}

impl RepeatTracker {
    /// Fold in one tool result and say what should happen.
    pub fn observe(&mut self, tool_name: &str, args: &str, failed: bool) -> RepeatVerdict {
        if !failed {
            self.last_failure = None;
            self.consecutive = 0;
            return RepeatVerdict::Allow;
        }
        let call = (tool_name.to_string(), args.to_string());
        if self.last_failure.as_ref() == Some(&call) {
            self.consecutive += 1;
        } else {
            self.last_failure = Some(call);
            self.consecutive = 1;
        }
        match self.consecutive {
            n if n >= REPEAT_TERMINATE_AT => RepeatVerdict::Stop,
            n if n >= REPEAT_NUDGE_AT => RepeatVerdict::Nudge,
            _ => RepeatVerdict::Allow,
        }
    }
}

tokio::task_local! {
    /// The subagent whose turn the current task is running, as the path
    /// [`SubagentRegistry::path_of`] spells it.
    ///
    /// Everything a turn prints *above* the model carries its label already:
    /// the hook holds one and prefixes its own traces with it. Below the hook
    /// there is no hook to ask. `RetryingModel`, the retrying HTTP client, and
    /// a failover chain each print lines of their own, and each is reached
    /// through rig, which carries nothing of outrig's. With two subagents in
    /// flight those lines landed among the parent's traces naming no one
    /// (#381).
    ///
    /// Task-local rather than a field on the model, because a model is not the
    /// agent that is using it: a rebuilt agent, a relaunched subagent, and the
    /// parent can all reach the same row, so a label stamped at build time
    /// would say whose agent built it rather than whose turn is running. A
    /// turn, by contrast, belongs to exactly one agent for its whole length,
    /// and a subagent's round is already a task of its own ([`run_rounds`]), so
    /// scoping the turn labels every line it reaches no matter how deep.
    /// Nothing between here and the model spawns: rig drives a completion
    /// inline in the awaiting task, so the scope is still in force when the
    /// model prints.
    ///
    /// Unset for the primary agent, whose lines keep the shape they have
    /// always had.
    ///
    /// [`SubagentRegistry::path_of`]: crate::subagent::SubagentRegistry::path_of
    /// [`run_rounds`]: crate::subagent::run_rounds
    static TURN_LABEL: Arc<str>;
}

/// `  [audit] ` while a subagent's turn is running, and `""` otherwise.
///
/// The same shape [`OutrigPromptHook::trace_prefix`] produces, so a model-layer
/// line lands in the same column as the tool-call traces around it.
fn turn_label_prefix() -> String {
    TURN_LABEL
        .try_with(|label| format!("  [{label}] "))
        .unwrap_or_default()
}

/// One `[outrig]` line from below the hook, labeled for whichever agent's turn
/// is running.
///
/// The one place that knows how such a line is assembled: every caller passes
/// only what it has to say, so no site can print the prefix in the wrong place
/// or forget it.
pub(crate) fn labeled_line(body: impl std::fmt::Display) -> String {
    format!("[outrig] {}{body}", turn_label_prefix())
}

/// Run `turn` with everything it prints attributed to `label`.
async fn with_turn_label<F: std::future::Future>(label: &str, turn: F) -> F::Output {
    TURN_LABEL.scope(Arc::from(label), turn).await
}

/// Per-request hook that traces every tool call to stderr and stops the agent
/// loop after `max` calls. Cloned by rig per request; shared atomics keep a
/// single turn's calls counting against the same max.
#[derive(Clone)]
pub struct OutrigPromptHook {
    counter: Arc<AtomicUsize>,
    cap_reached: Arc<AtomicBool>,
    max: usize,
    /// Prefixes trace lines so concurrent subagents are tellable apart. The
    /// primary agent leaves it unset and its traces keep their original shape,
    /// down to the advice its turn ends with: see
    /// [`OutrigPromptHook::turn_end_notice`].
    label: Option<Arc<str>>,
    /// Present for subagents only: the parent's steers, which the last result
    /// of each tool batch carries to the model. See [`InjectionSource`].
    injections: Option<InjectionSource>,
    /// How many results of the running tool batch are still to come, so the
    /// last of them can carry the parent's steers. Set from the model turn
    /// that asks for the batch, before any of it runs.
    batch_left: Arc<AtomicUsize>,
    /// Present for subagents only, which is what keeps the breaker off the
    /// primary agent's loop. See [`RepeatTracker`].
    repeats: Option<Arc<std::sync::Mutex<RepeatTracker>>>,
    /// The breaker's stop reason, once it has tripped, held until the next
    /// model call ends the round.
    ///
    /// Not a terminate from the failing call's result: rig records a batch's
    /// results only once the whole batch settles, so the history it hands
    /// back would end in a tool call with no result -- which OpenAI and
    /// Anthropic reject on every later round (#231). Kept apart from
    /// `stop_reason` until then, so a cancellation rig raises for itself in
    /// between is not taken for this stop.
    breaker_stop: Arc<std::sync::OnceLock<String>>,
    /// Why this hook asked the loop to stop, once it has.
    ///
    /// Recorded here rather than recovered from the cancellation rig reports,
    /// because rig raises `PromptCancelled` for its own internal faults too --
    /// a driver protocol violation looks exactly like a deliberate stop from
    /// the outside. Only a reason this hook put here is one OutRig chose, so
    /// anything else can be surfaced as the fault it is instead of being
    /// dressed up as an orderly end.
    stop_reason: Arc<std::sync::Mutex<Option<String>>>,
    /// The turn's whole transcript as of its latest model call past the first:
    /// the history it started from, its prompt, and every tool call that has
    /// run, each answered by its result.
    ///
    /// Rig hands a turn's history back when the turn finishes and when a hook
    /// cancels it, but not when a model call fails: an endpoint that stayed
    /// down, or a response that stayed unusable, arrives as a report, which
    /// carries none. A turn whose future is dropped returns nothing at all.
    /// Either way the tool calls that already ran would leave with rig's copy,
    /// and the next prompt could run them again (#197). The completion-call
    /// event is where rig shows that copy whole, so the hook keeps it there:
    /// rig's own record, the one a cancellation carries out in `chat_history`,
    /// rather than a second one assembled from tool events that could drift
    /// from it.
    ///
    /// Skipped on the first call, which no tool has run before: a turn that
    /// fails there leaves the history as it was.
    checkpoint: Arc<std::sync::Mutex<Option<Vec<Message>>>>,
    /// The turn's [`TurnUndo`], settled alongside `checkpoint`.
    undo: TurnUndo,
}

impl OutrigPromptHook {
    pub fn new(max: usize) -> Self {
        Self {
            counter: Arc::new(AtomicUsize::new(0)),
            cap_reached: Arc::new(AtomicBool::new(false)),
            max,
            label: None,
            injections: None,
            batch_left: Arc::default(),
            repeats: None,
            breaker_stop: Arc::default(),
            stop_reason: Arc::new(std::sync::Mutex::new(None)),
            checkpoint: Arc::default(),
            undo: TurnUndo::default(),
        }
    }

    /// The reason this hook stopped the loop, if it did.
    fn stop_reason(&self) -> Option<String> {
        self.stop_reason
            .lock()
            .expect("stop-reason mutex poisoned")
            .clone()
    }

    /// Why the turn's next model call is not going to be made, once that is
    /// already decided: the breaker tripped, or the tool-call cap was reached.
    ///
    /// A bare reason, no "ending turn": `handle_prompt_error` prints it and a
    /// subagent's parent is shown it, so a suffix here reads twice in the log
    /// and lands in the parent's error as trailing noise.
    fn pending_stop(&self) -> Option<String> {
        if let Some(reason) = self.breaker_stop.get() {
            return Some(reason.clone());
        }
        self.cap_reached
            .load(Ordering::SeqCst)
            .then(|| format!("tool-call iteration max ({}) reached", self.max))
    }

    /// The breaker's verdict on a call to `tool_name` with `args` that
    /// returned, or that rig answered without running: the note to put under
    /// its result, if any. A verdict that ends the round does so at its next
    /// model call. Only subagents run the breaker.
    fn repeat_note(&self, tool_name: &str, args: &str, failed: bool) -> Option<String> {
        let verdict = match &self.repeats {
            Some(repeats) => repeats
                .lock()
                .expect("repeat-tracker mutex poisoned")
                .observe(tool_name, args, failed),
            None => RepeatVerdict::Allow,
        };
        match verdict {
            RepeatVerdict::Allow => None,
            // Rewrite rather than skip: the tool already ran, and the model
            // needs to keep seeing *why* it failed alongside the note that
            // repeating it will not change that.
            RepeatVerdict::Nudge => Some(format!(
                "[outrig] this is the same call to {tool_name} with the same arguments as \
                 the previous one, and it failed the same way. Repeating it will not change \
                 the outcome -- change the arguments or do something else.",
            )),
            // No trace of its own: `handle_prompt_error` prints every
            // terminate reason, and the round driver passes this one to the
            // parent as the cause it stopped.
            RepeatVerdict::Stop => {
                let reason = format!(
                    "{tool_name} failed {REPEAT_TERMINATE_AT} times in a row with identical \
                     arguments"
                );
                let note = format!(
                    "[outrig] {reason}, so the turn was ended here. Repeating it will not \
                     change the outcome -- change the arguments or do something else."
                );
                // Set once at most: every call after this one is skipped by
                // `on_dispatch`, and a skip is not a failure.
                let _ = self.breaker_stop.set(reason);
                Some(note)
            }
        }
    }

    /// Record the reason and hand it back for rig, so the same string reaches
    /// the log, the caller, and -- for a subagent -- its parent.
    fn stop(&self, reason: String) -> String {
        *self.stop_reason.lock().expect("stop-reason mutex poisoned") = Some(reason.clone());
        reason
    }

    /// Splice what the turn completed before its latest model call into
    /// `history`, and say whether there was anything to keep. What those
    /// calls changed outside the conversation stands with them.
    ///
    /// Taken rather than read, so the work is kept once whichever way out of
    /// the turn reaches it first.
    fn keep_checkpoint(&self, history: &mut Vec<Message>) -> bool {
        let checkpoint = self
            .checkpoint
            .lock()
            .expect("checkpoint mutex poisoned")
            .take();
        let Some(transcript) = checkpoint else {
            return false;
        };
        extend_history_with_new_suffix(history, transcript);
        self.undo.keep_carried();
        true
    }

    /// The subagent form: traces carry the subagent's name, the last result of
    /// each tool batch carries whatever the parent has queued, and a tool call
    /// that keeps failing identically stops the round.
    pub fn for_subagent(max: usize, label: &str, injections: InjectionSource) -> Self {
        Self {
            label: Some(Arc::from(label)),
            injections: Some(injections),
            repeats: Some(Arc::new(std::sync::Mutex::new(RepeatTracker::default()))),
            ..Self::new(max)
        }
    }

    fn trace_prefix(&self) -> String {
        match &self.label {
            Some(label) => format!("  [{label}] "),
            None => String::new(),
        }
    }

    /// What stderr is told when the turn ends early: why, and for the primary,
    /// what to do next.
    ///
    /// The reason carries this hook's label, as its tool-call traces do, and so
    /// does a failed chain's `tried:` report under it. `advice` is about the
    /// primary's conversation -- send the prompt again, `continue`, `/reset`,
    /// `/quit` -- so a subagent's round leaves it out. What a subagent does
    /// next is its parent's call, and following the advice acted on the
    /// primary instead: `/reset` cleared the primary's history (#309).
    ///
    /// Returned rather than printed, so the wording is assertable without
    /// capturing stderr.
    fn turn_end_notice(&self, reason: &str, tried: Option<&str>, advice: &str) -> String {
        let prefix = self.trace_prefix();
        let mut lines = vec![format!("[outrig] {prefix}{reason}; ending turn")];
        lines.extend(tried.map(|tried| format!("[outrig] {prefix}tried:\n{tried}")));
        if self.label.is_none() {
            lines.push(advice.to_string());
        }
        lines.join("\n")
    }

    /// The parent's steers for the tool result rig is reporting: whatever is
    /// queued, if this is its batch's last result and no stop is pending for
    /// the model call after it, and nothing otherwise. Rig's own turn budget is
    /// set past the cap, so no other stop comes first.
    fn steers_for_result(&self) -> Vec<String> {
        let Some(source) = &self.injections else {
            return Vec::new();
        };
        // A batch rig never sized wraps the count, and a wrapped count reads
        // as no batch's last until the next turn sets it.
        let last = self.batch_left.fetch_sub(1, Ordering::SeqCst) == 1;
        if !last || self.pending_stop().is_some() {
            return Vec::new();
        }
        source(&self.undo)
    }

    /// A tool outcome, normalized before repeat and steer bookkeeping.
    fn tool_outcome(&self, event: OutcomeEvent<'_>) -> OutcomeAction {
        let Some(tool_name) = event.tool_name() else {
            return OutcomeAction::Proceed;
        };
        // Rig contains handler panics as raw reports and converts them to tool
        // failures only after this hook. Normalize them here so the breaker
        // and the parent's steers see the same failed result the model will.
        // Keep the engine's terminal reports terminal, and denials refused.
        let normalized = match event.outcome {
            Err(report) => {
                use rig::error::ErrorKind;
                if matches!(
                    report.kind,
                    ErrorKind::Cancelled | ErrorKind::HandlerUnavailable | ErrorKind::Divergence
                ) {
                    return OutcomeAction::Proceed;
                }
                let report = if report.kind == ErrorKind::Denied {
                    report.clone().refused()
                } else {
                    report.clone()
                };
                Some(Ok(rig::effect::Answered::ToolResult {
                    result: rig::tool::ToolResult::failed(report.into()),
                }))
            }
            _ => None,
        };
        let event = OutcomeEvent {
            outcome: normalized.as_ref().unwrap_or(event.outcome),
            ..event
        };
        let Some(result) = event.tool_result() else {
            return OutcomeAction::Proceed;
        };
        // A skipped call neither failed nor succeeded.
        let note = self.repeat_note(
            tool_name,
            event.tool_args().unwrap_or_default(),
            result.is_error() || result.is_refused(),
        );
        // After the verdict, which can stop the round at its next model call
        // and so leave this result for no model to read.
        let notes: Vec<String> = note.into_iter().chain(self.steers_for_result()).collect();
        if notes.is_empty() {
            return normalized.map_or(OutcomeAction::Proceed, OutcomeAction::Replace);
        }
        // The rewrite keeps the result's disposition: a failed call stays
        // failed to the model, its note under it.
        OutcomeAction::rewrite_tool_result(
            &event,
            format!("{}\n\n{}", result.output().render(), notes.join("\n\n")),
        )
    }
}

impl AgentHook for OutrigPromptHook {
    /// Rig asks every hook about each completion call and each finished model
    /// turn; only the dispatch events are gated here. A tool dispatch is where
    /// the cap and the trace are, and its outcome is where a subagent's
    /// breaker and steers are; the completion dispatch has nothing for it.
    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(kind, StepEventKind::ToolDispatch)
    }

    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        // Rig's transcript as of this call, kept in case the call fails or
        // the turn is dropped during it, along with the tool calls it
        // carries. See `checkpoint` and `undo`.
        if event.turn > 1 {
            *self.checkpoint.lock().expect("checkpoint mutex poisoned") = Some(
                event
                    .history
                    .iter()
                    .map(|message| Message::clone(message))
                    .chain([event.prompt.clone()])
                    .collect(),
            );
            self.undo.carry();
        }
        if let Some(reason) = self.pending_stop() {
            return CompletionCallAction::Stop(self.stop(reason));
        }
        CompletionCallAction::Continue
    }

    async fn on_model_turn_finished(
        &self,
        _ctx: &HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        if self.injections.is_some() {
            // Every call the model asked for gets a result -- the skipped
            // ones through `on_outcome`, those rig will not dispatch through
            // `on_invalid_tool_call` -- so this counts down to the batch's
            // last.
            let calls = event
                .content
                .iter()
                .filter(|part| matches!(part, AssistantContent::ToolCall(_)))
                .count();
            self.batch_left.store(calls, Ordering::SeqCst);
        }
        ModelTurnAction::Continue
    }

    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        let Some(tool_name) = event.tool_name() else {
            return DispatchAction::Proceed;
        };
        // The round ends at its next model call, so what the model batched
        // after the call that tripped the breaker must not run. Rig runs a
        // batch's calls one at a time, so "after" is call order. Ahead of the
        // cap, so the skip is not counted against it and the breaker stays
        // the reason the round reports.
        if let Some(reason) = self.breaker_stop.get() {
            return DispatchAction::skip(format!(
                "[outrig] tool call not executed: {reason}, so the turn was ended before \
                 this call could run. Repeat the tool call if still needed."
            ));
        }
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        if n > self.max {
            self.cap_reached.store(true, Ordering::SeqCst);
            return DispatchAction::skip(format!(
                "[outrig] tool call not executed: per-turn tool-call max ({}) was reached \
                 before this call could run. The user may continue with a fresh max; repeat \
                 the tool call if still needed.",
                self.max
            ));
        }
        notice!(
            "[outrig] {}tool call: {tool_name}({})",
            self.trace_prefix(),
            event.tool_args().unwrap_or_default()
        );
        DispatchAction::Proceed
    }

    /// A tool call rig will not dispatch: its arguments are no JSON object, or
    /// it names no tool. Neither reaches `on_dispatch` or `on_outcome`, so
    /// what those do is done here: the trace; the cap and the breaker, which
    /// counted such a call when it reached the tool and failed there, and
    /// without which a model that keeps sending one would run to rig's turn
    /// limit; and the batch's last result carrying the parent's steers. The
    /// call is answered with a note saying why it did not run, the breaker's
    /// note and the steers under it as a result `on_outcome` rewrote carries
    /// them. rig's own default for a tool it does not know fails the whole
    /// turn, where the model could simply call the right one; it still
    /// answers the batch's other calls as not run itself, through no hook,
    /// so a steer due at one of those waits for the next batch or the round's
    /// end.
    async fn on_invalid_tool_call(
        &self,
        _ctx: &HookContext,
        event: &InvalidToolCallContext,
    ) -> Option<InvalidToolCallAction> {
        let why = match &event.reason {
            InvalidToolCallReason::MalformedArguments { error } => format!(
                "the arguments for `{}` are not a JSON object ({error}). Call the tool again \
                 with a JSON object as its arguments",
                event.tool_name
            ),
            InvalidToolCallReason::UnknownTool => format!(
                "there is no tool named `{}`. The tools are: {}",
                event.tool_name,
                event.available_tools.join(", ")
            ),
            _ => return None,
        };
        let args = event.args.as_deref().unwrap_or_default();
        notice!(
            "[outrig] {}tool call: {}({args}) -- not run",
            self.trace_prefix(),
            event.tool_name
        );
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        if n > self.max {
            self.cap_reached.store(true, Ordering::SeqCst);
        }
        // The verdict first: it can stop the round at its next model call,
        // which leaves no steer to fold in.
        let notes = self
            .repeat_note(&event.tool_name, args, true)
            .into_iter()
            .chain(self.steers_for_result());
        let reason = std::iter::once(format!("[outrig] tool call not executed: {why}."))
            .chain(notes)
            .collect::<Vec<_>>()
            .join("\n\n");
        Some(InvalidToolCallAction::Skip { reason })
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        self.tool_outcome(event)
    }
}

/// Rig's runner over `chain`, which it dispatches every model call to. Every
/// other field is the resolved agent's as-is. No `max_tokens`: the chain sets
/// each attempt's to its candidate's, capped for Anthropic at what the
/// identifier publishes.
fn finish_agent(
    chain: failover::FailoverModel,
    resolved: &ResolvedAgent,
    tools: Vec<SessionTool>,
) -> Result<Agent> {
    // The chain is the agent's model: rig dispatches every model call to the
    // handler registered under the label the agent is built over.
    let handlers = Handlers::default();
    handlers
        .register(model_key(failover::CHAIN_LABEL), chain)
        .map_err(|report| LlmResolveError::RigClientBuild(report.message))?;
    // A finish reason rig does not know is a normal stop, as it was before rig
    // told them apart: a proxy's own word for one must not fail a turn.
    let mut builder = AgentBuilder::over_handlers(
        handlers,
        failover::CHAIN_LABEL,
        model_key(failover::CHAIN_LABEL),
    )
    .accept_unknown_finish_reasons(true);
    // Skipped rather than passed as "": a builder that never saw a preamble
    // sends no system prompt, which is what an unset `preamble` now means.
    if let Some(preamble) = &resolved.preamble {
        builder = builder.preamble(preamble);
    }
    if let Some(temperature) = resolved.temperature {
        builder = builder.temperature(f64::from(temperature));
    }
    Ok(builder
        .dynamic_tools(session_tool::dynamic(&tools))
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_tool_reports_bypass_repeat_and_steer_bookkeeping() {
        use rig::effect::{EffectId, EffectKind};
        use rig::error::{ErrorKind, ErrorReport};
        let deliveries = Arc::new(AtomicUsize::new(0));
        let source = deliveries.clone();
        let hook = OutrigPromptHook::for_subagent(
            10,
            "probe",
            Arc::new(move |_| {
                source.fetch_add(1, Ordering::SeqCst);
                vec!["steer".to_string()]
            }),
        );
        let kind = EffectKind::ToolCall {
            name: "panics".into(),
            args: "{}".into(),
        };
        for kind_of_error in [
            ErrorKind::Cancelled,
            ErrorKind::HandlerUnavailable,
            ErrorKind::Divergence,
        ] {
            hook.batch_left.store(1, Ordering::SeqCst);
            let outcome = Err(ErrorReport::new(kind_of_error, "terminal"));
            for _ in 0..4 {
                let action = hook.tool_outcome(OutcomeEvent {
                    id: EffectId::from_raw(1),
                    kind: &kind,
                    outcome: &outcome,
                    turn: 1,
                    call_id: None,
                    context: None,
                });
                assert!(matches!(action, OutcomeAction::Proceed));
            }
            assert_eq!(hook.batch_left.load(Ordering::SeqCst), 1);
            assert!(hook.pending_stop().is_none());
        }
        assert_eq!(deliveries.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn raw_tool_reports_keep_their_failure_and_refusal_dispositions() {
        use rig::effect::{Answered, EffectId, EffectKind};
        use rig::error::{ErrorKind, ErrorReport};
        let hook = OutrigPromptHook::new(10);
        let kind = EffectKind::ToolCall {
            name: "tool".into(),
            args: "{}".into(),
        };
        for error_kind in [ErrorKind::Internal, ErrorKind::Denied] {
            let outcome = Err(ErrorReport::new(error_kind, "raw failure"));
            let action = hook.tool_outcome(OutcomeEvent {
                id: EffectId::from_raw(1),
                kind: &kind,
                outcome: &outcome,
                turn: 1,
                call_id: None,
                context: None,
            });
            let OutcomeAction::Replace(Ok(Answered::ToolResult { result })) = action else {
                panic!("a nonterminal report must become a failed result");
            };
            assert_eq!(result.is_refused(), error_kind == ErrorKind::Denied);
            assert!(result.is_error() || result.is_refused());
            assert!(result.output().render().contains("raw failure"));
        }
    }

    /// A candidate on `provider`, with only the fields these tests read.
    fn candidate(name: &str, provider: ResolvedProvider) -> ResolvedCandidate {
        ResolvedCandidate {
            model_name: name.to_string(),
            model_identifier: name.to_string(),
            provider_name: name.to_string(),
            provider,
            max_tokens: None,
        }
    }

    fn remote(retry_budget_secs: Option<u64>) -> ResolvedProvider {
        ResolvedProvider::ChatCompletions {
            base_url: "http://127.0.0.1:9".to_string(),
            api_key: "k".to_string(),
            request_timeout_secs: None,
            retry_budget_secs,
        }
    }

    /// Feed one failing call repeatedly and collect the verdict each time.
    fn repeat_verdicts(times: usize) -> Vec<RepeatVerdict> {
        let mut tracker = RepeatTracker::default();
        (0..times)
            .map(|_| tracker.observe("outrig__set_result", r#"{"status":"result"}"#, true))
            .collect()
    }

    /// The shape this breaker exists for: one call, failing identically, over
    /// and over. The first failure is ordinary, the second earns a nudge, and
    /// the fourth ends the round rather than spending the rest of the
    /// tool-call budget on it.
    #[test]
    fn an_identical_failure_is_nudged_then_stopped() {
        assert_eq!(
            repeat_verdicts(4),
            vec![
                RepeatVerdict::Allow,
                RepeatVerdict::Nudge,
                RepeatVerdict::Nudge,
                RepeatVerdict::Stop,
            ]
        );
    }

    /// The same tool with *different* arguments is a model trying something
    /// else, which is exactly the behavior the nudge asks for -- counting it
    /// toward the limit would punish taking the hint.
    #[test]
    fn changing_the_arguments_restarts_the_count() {
        let mut tracker = RepeatTracker::default();
        assert_eq!(
            tracker.observe("fs__read_file", r#"{"path":"a"}"#, true),
            RepeatVerdict::Allow
        );
        assert_eq!(
            tracker.observe("fs__read_file", r#"{"path":"a"}"#, true),
            RepeatVerdict::Nudge
        );
        assert_eq!(
            tracker.observe("fs__read_file", r#"{"path":"b"}"#, true),
            RepeatVerdict::Allow,
            "different arguments are progress, not a loop"
        );
    }

    /// Only *consecutive* failures count. A tool that works in between means
    /// the subagent is getting somewhere.
    #[test]
    fn a_success_clears_the_count() {
        let mut tracker = RepeatTracker::default();
        for _ in 0..3 {
            tracker.observe("shell__exec", r#"{"cmd":"build"}"#, true);
        }
        assert_eq!(
            tracker.observe("shell__exec", r#"{"cmd":"build"}"#, false),
            RepeatVerdict::Allow
        );
        assert_eq!(
            tracker.observe("shell__exec", r#"{"cmd":"build"}"#, true),
            RepeatVerdict::Allow,
            "the count restarts after a success, so this is a first failure"
        );
    }

    /// The breaker and steers are subagent-only: only the subagent constructor
    /// arms them, which is what keeps them off the primary agent's loop.
    #[test]
    fn only_subagent_hooks_run_the_breaker_and_take_steers() {
        let injections: InjectionSource = Arc::new(|_: &TurnUndo| Vec::new());
        let subagent = OutrigPromptHook::for_subagent(10, "audit", injections);
        let primary = OutrigPromptHook::new(10);

        assert!(subagent.repeats.is_some() && subagent.injections.is_some());
        assert!(
            primary.repeats.is_none() && primary.injections.is_none(),
            "the primary agent keeps its existing behavior"
        );
    }

    /// A cut-short turn has to carry *why* out of the loop. Flattening both
    /// exits into one canned string is what left a subagent's parent reading
    /// "stopped without calling outrig__set_result" when the real cause was the
    /// budget running out.
    /// A hook that stopped the loop records why, and that reason is what the
    /// caller -- and a subagent's parent -- is told.
    #[test]
    fn a_cut_short_turn_reports_the_reason_it_stopped() {
        let hook = OutrigPromptHook::new(50);
        hook.stop("outrig__set_result failed 4 times in a row".to_string());

        let mut history = Vec::new();
        let end = handle_prompt_error(
            PromptError::Cancelled {
                reason: "outrig__set_result failed 4 times in a row".to_string(),
                chat_history: Vec::new(),
            },
            &mut history,
            &hook,
        )
        .expect("a cut-short turn is not an error to the caller");

        assert_eq!(
            end.stopped.as_ref().map(TurnStop::reason),
            Some("outrig__set_result failed 4 times in a row")
        );
        assert!(end.reply.contains("failed 4 times"), "got: {}", end.reply);
    }

    /// Rig raises `PromptCancelled` for its own internal faults, which look
    /// identical to a deliberate stop. Passing one through would report a bug
    /// to a subagent's parent as an ordinary "stopped before reporting" -- the
    /// model's fault, apparently. It has to stay an error.
    #[test]
    fn a_cancellation_outrig_did_not_ask_for_stays_an_error() {
        let hook = OutrigPromptHook::new(50);
        let mut history = Vec::new();

        let err = handle_prompt_error(
            PromptError::Cancelled {
                reason: "agent run driver protocol violation".to_string(),
                chat_history: Vec::new(),
            },
            &mut history,
            &hook,
        )
        .expect_err("an internal fault must not be downgraded to a tidy stop");

        assert!(
            err.to_string().contains("protocol violation"),
            "the fault must reach the caller intact, got: {err}"
        );
    }

    /// The turn budget is the other way a round ends early, and it reaches the
    /// parent down the same path. Rig raises it, not the hook, so it is
    /// recognized by its variant rather than by a recorded reason.
    #[test]
    fn exhausting_the_turn_budget_names_the_budget() {
        let hook = OutrigPromptHook::new(50);
        let mut history = Vec::new();
        let end = handle_prompt_error(
            PromptError::MaxTurns {
                max_turns: 52,
                chat_history: Vec::new(),
                prompt: Message::user("go"),
            },
            &mut history,
            &hook,
        )
        .expect("exhaustion is not an error to the caller");

        let stopped = end.stopped.expect("the budget is a reason");
        assert!(
            matches!(stopped, TurnStop::Interrupted(_)),
            "a spent tool-call budget is a continuable stop, got: {stopped:?}",
        );
        assert!(stopped.reason().contains("(52)"), "got: {stopped:?}");
    }

    /// #309: a subagent's round that ended early printed the primary's lines,
    /// unlabeled, with advice about the primary's conversation -- `/reset`
    /// cleared the primary's history. The round's end now carries its label,
    /// as its tool calls do, and no advice, whichever the turn would have
    /// given.
    #[test]
    fn a_subagent_round_ends_under_its_label_without_advice() {
        let injections: InjectionSource = Arc::new(|_: &TurnUndo| Vec::new());
        let hook = OutrigPromptHook::for_subagent(10, "probe", injections);

        for advice in [PARTIAL_HISTORY_RETAINED, HISTORY_UNCHANGED] {
            assert_eq!(
                hook.turn_end_notice("tool-call iteration max (10) reached", None, advice),
                "[outrig]   [probe] tool-call iteration max (10) reached; ending turn"
            );
        }
        assert_eq!(
            hook.turn_end_notice(
                "every model candidate failed",
                Some("  fast -- HTTP 503"),
                HISTORY_UNCHANGED
            ),
            "[outrig]   [probe] every model candidate failed; ending turn\n\
             [outrig]   [probe] tried:\n  fast -- HTTP 503"
        );
    }

    /// The primary's turn ends with the lines the REPL has always printed,
    /// advice included.
    #[test]
    fn the_primary_turn_ends_with_its_advice() {
        let hook = OutrigPromptHook::new(10);

        assert_eq!(
            hook.turn_end_notice(
                "tool-call iteration max (10) reached",
                None,
                PARTIAL_HISTORY_RETAINED
            ),
            "[outrig] tool-call iteration max (10) reached; ending turn\n\
             [outrig] partial history retained -- send another prompt (e.g. \"continue\") \
             to keep going, or \"/reset\" to drop it."
        );
        assert_eq!(
            hook.turn_end_notice(
                "every model candidate failed",
                Some("  fast -- HTTP 503"),
                HISTORY_UNCHANGED
            ),
            "[outrig] every model candidate failed; ending turn\n\
             [outrig] tried:\n  fast -- HTTP 503\n\
             [outrig] history unchanged -- send the prompt again to retry, or \"/quit\" to stop."
        );
    }

    /// Both turn paths read the stop cause straight off the hook, so a hook
    /// that stopped nothing is what makes an ordinary turn report no cause.
    /// Were it to report one, every normal round would hand its parent a
    /// spurious reason.
    #[test]
    fn a_hook_that_stopped_nothing_reports_no_reason() {
        assert_eq!(OutrigPromptHook::new(50).stop_reason(), None);
    }

    /// The reason has to survive the clone: rig takes ownership of the hook, so
    /// only the copy left behind can be asked afterwards what happened.
    #[test]
    fn a_stop_reason_is_visible_through_a_clone() {
        let hook = OutrigPromptHook::new(50);
        let observer = hook.clone();
        hook.stop("tool-call iteration max (50) reached".to_string());

        assert_eq!(
            observer.stop_reason().as_deref(),
            Some("tool-call iteration max (50) reached")
        );
    }

    /// What a turn's tool calls changed is undone for exactly the calls the
    /// history did not keep, newest first, and only once the turn's last
    /// handle is gone: rig holds two of its own, in the hook it was given and
    /// in the extensions its tool calls read.
    #[test]
    fn a_turn_undoes_what_its_history_did_not_keep_newest_first() {
        let undone = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = |undo: &TurnUndo, call: u32| {
            let undone = undone.clone();
            undo.record(move || undone.lock().expect("undone poisoned").push(call));
        };
        let take = || std::mem::take(&mut *undone.lock().expect("undone poisoned"));

        // The checkpoint carries the first call, and the history keeps the
        // checkpoint. The two calls after it ran in a batch it never got.
        let undo = TurnUndo::default();
        record(&undo, 1);
        undo.carry();
        record(&undo, 2);
        record(&undo, 3);
        undo.keep_carried();
        let rigs = undo.clone();
        drop(undo);
        assert!(take().is_empty(), "nothing is undone while a handle is left");
        drop(rigs);
        assert_eq!(take(), [3, 2]);

        // The history keeps rig's whole transcript.
        let undo = TurnUndo::default();
        record(&undo, 1);
        undo.carry();
        record(&undo, 2);
        undo.keep_all();
        drop(undo);
        assert!(take().is_empty());

        // The history keeps nothing -- the turn errored -- so a call the
        // checkpoint carried is undone too.
        let undo = TurnUndo::default();
        record(&undo, 1);
        undo.carry();
        record(&undo, 2);
        drop(undo);
        assert_eq!(take(), [2, 1]);
    }

    #[test]
    fn cancelled_history_retains_only_new_suffix_when_full_history_returned() {
        let original = vec![Message::user("first"), Message::assistant("done")];
        let mut history = original.clone();
        let mut returned = original;
        returned.push(Message::user("second"));
        returned.push(Message::assistant("partial"));

        extend_history_with_new_suffix(&mut history, returned);

        assert_eq!(
            history,
            vec![
                Message::user("first"),
                Message::assistant("done"),
                Message::user("second"),
                Message::assistant("partial"),
            ],
        );
    }

    #[test]
    fn cancelled_history_appends_when_returned_history_is_only_partial() {
        let mut history = vec![Message::user("first")];
        let returned = vec![Message::assistant("partial")];

        extend_history_with_new_suffix(&mut history, returned);

        assert_eq!(
            history,
            vec![Message::user("first"), Message::assistant("partial")],
        );
    }

    /// A chain candidate that records the label in force at the moment the
    /// chain called it.
    ///
    /// The whole question these label tests ask: everything below the hook --
    /// the retry loops, a failover move -- prints from inside the model call,
    /// and the label has to still be there when it does.
    struct PrefixObserving(Arc<std::sync::Mutex<Vec<String>>>);

    impl failover::Candidate for PrefixObserving {
        fn model_name(&self) -> &str {
            "observer"
        }

        fn model_identifier(&self) -> &str {
            "observer"
        }

        fn max_tokens(&self) -> Option<u64> {
            None
        }

        fn capabilities(&self) -> rig::completion::ProviderCapabilities {
            rig::completion::ProviderCapabilities::new()
        }

        fn completion(
            &self,
            _request: rig::completion::CompletionRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = std::result::Result<
                            rig::completion::CompletionResponse,
                            rig::error::ProviderError,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                // Yield first: a label that survived only because nothing
                // awaited in between would not survive a real provider call.
                tokio::task::yield_now().await;
                self.0
                    .lock()
                    .expect("observed prefixes")
                    .push(turn_label_prefix());
                Ok(rig::completion::CompletionResponse::new(
                    vec![rig::completion::AssistantContent::text("ok")],
                    rig::completion::Usage::new(),
                    rig::completion::message::Origin::new("mock.script", "mock", "observer"),
                    serde_json::Value::Null,
                ))
            })
        }
    }

    /// Run one turn -- a subagent's under `label`, the primary's without one
    /// -- through rig's whole drive, and report the prefix the model saw.
    async fn prefix_seen_by_the_model(label: Option<&str>) -> String {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let chain = failover::FailoverModel::new(
            vec![Box::new(PrefixObserving(Arc::clone(&seen)))],
            retry::RetryPolicy::default(),
        );
        let resolved = crate::subagent::fixtures::test_resolved(1);
        let agent = RigAgent::Failover(BuiltAgent {
            agent: finish_agent(chain.clone(), &resolved, Vec::new()).expect("the agent builds"),
            chain,
            tool_call_max: 10,
        });
        let mut history = Vec::new();
        match label {
            Some(label) => {
                let injections: InjectionSource = Arc::new(|_: &TurnUndo| Vec::new());
                agent
                    .run_turn_captured("hi", &mut history, label, injections)
                    .await
                    .expect("the scripted turn succeeds");
            }
            None => {
                agent
                    .run_turn_with("hi", &mut history, OutrigPromptHook::new(10))
                    .await
                    .expect("the scripted turn succeeds");
            }
        }
        let seen = seen.lock().expect("observed prefixes");
        assert_eq!(seen.len(), 1, "one model call per turn: {seen:?}");
        seen[0].clone()
    }

    /// The bug (#381): a line printed from under the hook -- by `RetryingModel`,
    /// the HTTP retry loop, or a chain -- reached stderr naming no one, because
    /// rig carries nothing of outrig's down to the model. The label has to
    /// cross the whole of rig's drive, awaits and all.
    #[tokio::test]
    async fn a_subagents_label_reaches_the_model_layer() {
        assert_eq!(prefix_seen_by_the_model(Some("audit")).await, "  [audit] ");
    }

    /// The primary agent has no label, and its lines keep the shape they have
    /// always had -- which is what lets every existing wording test go on
    /// asserting the unprefixed string.
    #[tokio::test]
    async fn the_primary_agents_turn_labels_nothing() {
        assert_eq!(prefix_seen_by_the_model(None).await, "");
    }

    /// The case the report is written against: two subagents in flight at
    /// once. Each model call must see its *own* turn's label, which is the
    /// whole reason this is scoped per turn rather than stored in a global
    /// that the last launch would win.
    #[tokio::test]
    async fn concurrent_turns_each_keep_their_own_label() {
        let (a, b) = tokio::join!(
            prefix_seen_by_the_model(Some("parent-a/audit")),
            prefix_seen_by_the_model(Some("parent-b/audit")),
        );
        assert_eq!(a, "  [parent-a/audit] ");
        assert_eq!(b, "  [parent-b/audit] ");
    }

    /// The label has to survive the retry loop as well as rig's drive: a
    /// retried call sleeps in between, and the second attempt's report is
    /// exactly the one a reader needs attributed. Wrapped in the real
    /// `RetryingModel` rather than a stand-in, so the production stack is what
    /// is being measured.
    #[tokio::test(start_paused = true)]
    async fn the_label_survives_a_retry_inside_one_model_call() {
        use rig::driver::{Exchange, Model, Opened, Opening, Transport};
        use rig::test_utils::{MOCK_API, MOCK_PROVIDER, MockFrame, MockScript};

        /// Fails once with the class `RetryingModel` retries, then answers.
        #[derive(Clone)]
        struct Flaky(Arc<std::sync::Mutex<Vec<String>>>);

        impl Transport<MockScript> for Flaky {
            fn send(
                &self,
                _request: rig::completion::CompletionRequest,
                _exchange: Exchange,
            ) -> Opening<MockFrame> {
                let mut seen = self.0.lock().expect("observed prefixes");
                seen.push(turn_label_prefix());
                let first = seen.len() == 1;
                drop(seen);
                let frame = if first {
                    Err(rig::error::ProviderError::Response("empty".into()))
                } else {
                    Ok(MockFrame::Response(Box::new(
                        rig::completion::CompletionResponse::new(
                            vec![rig::completion::AssistantContent::text("ok")],
                            rig::completion::Usage::new(),
                            rig::completion::message::Origin::new(MOCK_API, MOCK_PROVIDER, ""),
                            serde_json::Value::Null,
                        ),
                    )))
                };
                Opening::ready(Opened::new(futures_util::stream::iter([frame])))
            }
        }

        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let model = retry::RetryingModel::new(
            Model::new(MockScript::default(), Flaky(Arc::clone(&seen))).erase(),
            retry::RetryPolicy::default(),
        );

        with_turn_label("audit", async {
            model
                .completion(rig::completion::CompletionRequest::new("hi"))
                .await
                .expect("the retry carries the call through the unusable response");
        })
        .await;

        let seen = seen.lock().expect("observed prefixes");
        assert_eq!(
            *seen,
            vec!["  [audit] ".to_string(), "  [audit] ".to_string()],
            "both the failing attempt and the retry after the wait are the \
             subagent's, and both print from here",
        );
    }

    /// A model-layer line has to land in the same column as the hook's
    /// tool-call traces around it, or the log reads as two unrelated streams.
    /// Pinned against the hook rather than against a literal, so the two
    /// cannot drift apart.
    #[test]
    fn a_model_layer_line_is_prefixed_exactly_as_the_hooks_traces_are() {
        let injections: InjectionSource = Arc::new(|_: &TurnUndo| Vec::new());
        let hook = OutrigPromptHook::for_subagent(10, "audit", injections);
        let prefix = hook.trace_prefix();

        assert_eq!(
            TURN_LABEL
                .sync_scope(Arc::from("audit"), || labeled_line("something happened")),
            format!("[outrig] {prefix}something happened"),
        );
    }
    /// A model name resolved through an alias shows the hop it took. Static
    /// selection is otherwise invisible: picking a candidate because of an
    /// environment variable is exactly the kind of decision that stays hidden
    /// until it is wrong, so every surface that prints a model prints this.
    /// `recover_non_text` returns nothing when there is nothing worth showing,
    /// whitespace included.
    ///
    /// Its callers treat `Some` as proof the model produced hidden reasoning:
    /// `silent_reason` says so and `silent_report` prints "Recovered reasoning
    /// follows" above it. A whitespace-only block satisfying that would put
    /// both claims above an empty block, and rig trims neither Anthropic
    /// `thinking` nor OpenAI `reasoning_content` on the way in.
    #[test]
    fn only_reasoning_worth_showing_is_recovered() {
        let recover = |parts: Vec<AssistantContent>| recover_non_text(&parts);

        assert_eq!(
            recover(vec![AssistantContent::reasoning("weighing it")]),
            Some("weighing it".to_string()),
        );
        assert_eq!(
            recover(vec![AssistantContent::reasoning("   \n  ")]),
            None,
            "whitespace reasoning is nothing worth showing, so the caller must \
             be free to say the turn produced no content at all",
        );
        assert_eq!(
            recover(vec![
                AssistantContent::reasoning("  "),
                AssistantContent::reasoning("but this is real"),
            ]),
            Some("but this is real".to_string()),
            "a blank block among real ones is dropped, not joined as an empty line",
        );
        assert_eq!(
            recover(vec![AssistantContent::text("spoken")]),
            None,
            "text is not what this salvages -- it is already the reply",
        );
    }

    /// The ceiling `anthropic_model` hands back is the one that will actually
    /// be in force, not just one the config named.
    ///
    /// It used to return `candidate.max_tokens` unchanged, so a request relying
    /// on rig's own substitution left the chain -- and the outer
    /// `CompletionRequest` -- carrying `None`. Rig filled the number in just
    /// before wire conversion, so the wire was correct and every layer above it
    /// was told no ceiling had been set. `report_textless_completion` reads
    /// exactly that field to tell the user whether a ceiling applied, so for
    /// the un-configured case it stated the opposite of the truth.
    #[test]
    fn the_anthropic_ceiling_handed_back_is_the_one_in_force() {
        const RECOGNIZED: &str = "claude-sonnet-4-6";
        const UNRECOGNIZED: &str = "claude-3-5-sonnet-20241022";

        let ceiling = |identifier: &str, configured: Option<u32>| {
            let mut c = candidate(identifier, remote(None));
            c.max_tokens = configured;
            let config = AnthropicConfig::new("test-key").with_base_url("http://127.0.0.1:1");
            let http = DynHttpClient::new(retry::RetryingHttpClient::default());
            anthropic_model(config, http, &c).1
        };

        assert_eq!(
            ceiling(RECOGNIZED, None),
            128_000,
            "nothing configured, but rig publishes a ceiling for this identifier \
             and substitutes it -- so that is the ceiling in force",
        );
        assert_eq!(
            ceiling(UNRECOGNIZED, None),
            ANTHROPIC_FALLBACK_MAX_TOKENS as u32,
            "nothing configured and nothing published, so outrig's own fallback \
             is what the request will be capped at",
        );
        assert_eq!(
            ceiling(RECOGNIZED, Some(8_192)),
            8_192,
            "a configured ceiling under the published one still wins",
        );
        assert_eq!(
            ceiling(RECOGNIZED, Some(999_999)),
            128_000,
            "and one over it is still lowered, not reported as asked for",
        );
    }

    #[test]
    fn model_display_shows_the_alias_hop() {
        let resolved = ResolvedAgent {
            alias_name: Some("opus".to_string()),
            ..test_resolved_for_display()
        };
        assert_eq!(resolved.model_display(), "opus -> opus-5");
    }

    /// No alias, no arrow -- so the banner, the launch trace and the transcript
    /// header all read exactly as they did before aliases existed.
    #[test]
    fn model_display_is_the_bare_name_for_a_direct_model() {
        assert_eq!(test_resolved_for_display().model_display(), "opus-5");
    }

    /// Tools `/sidecar add` gives the primary join the shared MCP list too,
    /// which is what a subagent launched afterwards is built from (#351).
    #[tokio::test]
    async fn extended_tools_join_the_shared_mcp_list() {
        let resolved = crate::subagent::fixtures::test_resolved(1);
        let built = build_agent(&resolved, Vec::new())
            .await
            .expect("openai agent builds without I/O");
        let mcp_tools = SharedTools::default();
        let agent = RebuildingAgent::new(built, Vec::new(), mcp_tools.clone(), resolved);

        // Stand-ins for a sidecar's MCP adapters, which need a live client.
        let added = crate::self_tool::self_tools();
        let names = |tools: &[SessionTool]| -> Vec<String> {
            tools.iter().map(|tool| tool.name().to_string()).collect()
        };
        let expected = names(&added);
        agent.extend_mcp_tools(added);

        assert_eq!(names(&mcp_tools.snapshot()), expected);
        assert_eq!(names(&agent.tools()), expected);
    }

    /// The conversation outlives a rebuilt agent, so the rebuilt chain still
    /// knows which row answered each reply in it: a Responses candidate is
    /// sent the reasoning of a reply it wrote, not as another's.
    #[tokio::test]
    async fn a_rebuilt_agent_still_knows_who_answered_the_replies_before_it() {
        let resolved = crate::subagent::fixtures::test_resolved(1);
        let built = build_agent(&resolved, Vec::new())
            .await
            .expect("an agent builds without I/O");
        built.built().chain.note_issuer("resp_1", "head");
        let agent = RebuildingAgent::new(built, Vec::new(), SharedTools::default(), resolved);

        agent.extend_mcp_tools(crate::self_tool::self_tools());
        agent.rebuild_if_stale().await.expect("it rebuilds");

        let rebuilt = agent.agent.borrow().clone();
        assert_eq!(
            rebuilt.built().chain.issuer_of("resp_1").as_deref(),
            Some("head")
        );
    }

    /// The display helper only reads the first candidate's name and
    /// `alias_name`, so this borrows the session fixture rather than spelling a
    /// fifth full `ResolvedAgent` literal.
    fn test_resolved_for_display() -> ResolvedAgent {
        let base = crate::subagent::fixtures::test_resolved(1);
        ResolvedAgent {
            candidates: vec![ResolvedCandidate {
                model_name: "opus-5".to_string(),
                ..base.primary().clone()
            }],
            ..base
        }
    }
}
