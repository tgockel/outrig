//! Merge global + repo `Config` values. Repo entries replace global entries
//! with the same key (no per-key merging within an entry), except extra
//! workspace mounts and resources which concatenate in global-then-repo order.

use super::Config;

/// Merge `global` and `repo`, with `repo` winning on every collision.
///
/// - For each map (`providers`, `models`, `agents`, `images`, `sidecars`,
///   `bindings`, `plugins`):
///   repo entries replace global entries with the same key. Entries unique to
///   either side are preserved as-is. A repo image-config can therefore name a
///   sidecar the user declared globally. Which providers a repo file may
///   declare is not this function's question: [`Config::validate_as_repo`]
///   refuses a repo provider that carries an `api-key` before the file gets
///   here, and a repo value built by hand must be held to it the same way.
///   A repo override of a sidecar or image hosting a global MCP server is
///   remembered for validation to refuse before a server can start.
/// - For top-level scalars (`default-image`, `default-agent`,
///   `default-model`, `tool-call-max`, `tool-result-max`,
///   `subagent-depth-max`, `subagent-width-max`, `children-max`,
///   `model-concurrency-max`, `requests-max`, `token-budget`,
///   `retry-budget-secs`, `mcp-call-timeout-secs`, `mcp-connect-budget-secs`,
///   `service-result-max-bytes`):
///   repo's value wins if set, else global's.
/// - `session-root` is global-only: it is taken from `global` and never read
///   from `repo`, so a repo value cannot move where this machine writes,
///   whatever built it.
/// - `[resource-policy]` is global-only. It is never taken from the repo side,
///   even for a hand-built config; file loads reject it before merging.
/// - `[repo]` is global-only too, for the same reason: a repo value cannot
///   widen which host variables a repo config may reference, whatever built
///   it. [`Config::validate`] reads that list off the merged result.
/// - `[network].mode` follows repo precedence when the repo config declares
///   `mode`; a `[network]` table that declares no mode inherits the global
///   one. Policy keys (`default`, `allow`, `deny`) are global-only: this
///   function never reads them from the repo side, so a repo value carrying
///   its own policy cannot widen or inject one, whatever built it.
/// - `[events].mode` is the global config's when it declares one; a repo's
///   applies only when the global config is silent.
/// - `[host].grace-secs` follows repo precedence; `[host].python` is global-only and
///   is never read from `repo`, even for an unvalidated value.
/// - `[workspace]` primary fields merge per key, like the scalars above: a
///   repo declaration wins, otherwise a global one is inherited, otherwise the
///   key stays `None` and [`Workspace`](super::Workspace)'s accessors apply
///   the built-in default. Extra `workspace.mounts` are concatenated so
///   user-level resource mounts and repo-level resource mounts both
///   participate.
/// - [`warnings`](Config::warnings) are concatenated, global first, so
///   whatever either load set aside is still reported.
///
/// The result is a flattened snapshot, not a config file: provenance rides
/// along in memory but is `#[serde(skip)]`, so re-serializing a merged config
/// emits each inherited path as the text its source file used and loses the
/// base directory that text meant. `session-root` and `[host].python` are the exceptions:
/// resolved as they were read, they come out absolute. Nothing in outrig
/// writes a merged config back to disk.
pub fn merge(global: Config, repo: Config) -> Config {
    let mcp_dependency_override = global_mcp_dependency_override(&global, &repo);
    let mut providers = global.providers;
    providers.extend(repo.providers);

    let mut models = global.models;
    models.extend(repo.models);

    let mut agents = global.agents;
    agents.extend(repo.agents);

    let mut images = global.images;
    images.extend(repo.images);

    let mut sidecars = global.sidecars;
    sidecars.extend(repo.sidecars);

    // A repo binding replacing a global one keeps the repo's source, so it
    // still needs the operator's approval.
    let mut bindings = global.bindings;
    bindings.extend(repo.bindings);

    let mut plugins = global.plugins;
    plugins.extend(repo.plugins);

    let mut workspace = repo.workspace;
    workspace.inherit_missing_primary_fields(&global.workspace);
    let mut mounts = global.workspace.mounts;
    mounts.extend(workspace.mounts);
    workspace.mounts = mounts;
    let mut resources = global.workspace.resources;
    resources.extend(workspace.resources);
    workspace.resources = resources;

    let mut network = global.network;
    network.apply_repo_overrides(&repo.network);

    let mut events = global.events;
    events.inherit_from_repo(&repo.events);

    let mut host = repo.host;
    host.inherit_from_global(&global.host);

    let mut warnings = global.warnings;
    warnings.extend(repo.warnings);

    Config {
        resource_policy: global.resource_policy,
        continuation: super::ContinuationConfig {
            rounds: repo.continuation.rounds.or(global.continuation.rounds),
            minutes: repo.continuation.minutes.or(global.continuation.minutes),
        },
        default_image: repo.default_image.or(global.default_image),
        default_agent: repo.default_agent.or(global.default_agent),
        default_model: repo.default_model.or(global.default_model),
        session_root: global.session_root,
        tool_call_max: repo.tool_call_max.or(global.tool_call_max),
        tool_result_max: repo.tool_result_max.or(global.tool_result_max),
        subagent_depth_max: repo.subagent_depth_max.or(global.subagent_depth_max),
        subagent_width_max: repo.subagent_width_max.or(global.subagent_width_max),
        children_max: repo.children_max.or(global.children_max),
        model_concurrency_max: repo.model_concurrency_max.or(global.model_concurrency_max),
        requests_max: repo.requests_max.or(global.requests_max),
        token_budget: repo.token_budget.or(global.token_budget),
        model_request_limit: repo.model_request_limit.or(global.model_request_limit),
        model_request_warnings: repo
            .model_request_warnings
            .or(global.model_request_warnings),
        request_timeout_secs: repo.request_timeout_secs.or(global.request_timeout_secs),
        retry_budget_secs: repo.retry_budget_secs.or(global.retry_budget_secs),
        mcp_call_timeout_secs: repo.mcp_call_timeout_secs.or(global.mcp_call_timeout_secs),
        mcp_connect_budget_secs: repo
            .mcp_connect_budget_secs
            .or(global.mcp_connect_budget_secs),
        service_result_max_bytes: repo
            .service_result_max_bytes
            .or(global.service_result_max_bytes),
        network,
        events,
        host,
        repo: global.repo,
        providers,
        models,
        agents,
        workspace,
        images,
        sidecars,
        mcp: global.mcp,
        mcp_global_path: global.mcp_global_path,
        mcp_dependency_override,
        bindings,
        plugins,
        warnings,
    }
}

/// A global server may never run in a repository's replacement host. Check
/// before flattening, when the two definitions can still be distinguished.
fn global_mcp_dependency_override(global: &Config, repo: &Config) -> Option<String> {
    for spec in global.mcp.values() {
        if let Some(sc) = spec.sidecar()
            && repo.sidecars.contains_key(sc)
        {
            return Some(format!("sidecars.{sc}"));
        }
        let image = spec.image().or_else(|| {
            spec.sidecar()
                .and_then(|sc| global.sidecars.get(sc))
                .map(|host| host.image.as_str())
        });
        if let Some(image) = image
            && repo.images.contains_key(image)
        {
            return Some(format!("images.{image}"));
        }
    }
    None
}
