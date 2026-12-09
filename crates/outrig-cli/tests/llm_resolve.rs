//! Integration tests for `resolve_agent`. Covers every failure mode listed in
//! the test plan of `plan/done/phase/0001-bootstrap/tasks/0001-12-llm-resolver.md`,
//! plus the two happy-path resolutions.

use outrig::config::Config;
use outrig_cli::error::CliError;
use outrig_cli::llm::{
    DEFAULT_TOOL_RESULT_MAX_BYTES, LlmResolveError, MAX_TOOL_CALLS, ResolvedProvider,
    resolve_agent, resolve_agent_with_overrides,
};

fn parse(s: &str) -> Config {
    Config::load_from_str(s).expect("config parses")
}

// SAFETY: edition 2024 marks env::set_var unsafe due to multi-thread races.
// Each test uses a unique env-var name so concurrent test execution can't
// race on the same key.
fn set_env(var: &str, val: &str) {
    unsafe { std::env::set_var(var, val) }
}

fn unset_env(var: &str) {
    unsafe { std::env::remove_var(var) }
}

/// Build a config string with a stock provider/model registry. `top` lands
/// above the table sections (where scalar keys like `default-model` must
/// live in TOML); `agents` lands at the bottom.
fn cfg_with_key_var(env_name: &str, top: &str, agents: &str) -> String {
    format!(
        r#"
{top}

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${{{env_name}}}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[models.smart]
provider   = "openai"
identifier = "gpt-4o"

{agents}
"#,
    )
}

#[test]
fn agent_inherits_default_model() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_INHERIT";
    set_env(var, "test-key");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.coding]
preamble    = "you are a careful coder"
temperature = 0.2
max-tokens  = 4096
"#,
    ));

    let r = resolve_agent(&cfg, Some("coding")).expect("resolves");
    assert_eq!(r.agent_name.as_deref(), Some("coding"));
    assert_eq!(r.model_name(), "fast");
    assert_eq!(r.model_identifier(), "gpt-4o-mini");
    assert_eq!(r.provider_name(), "openai");
    let ResolvedProvider::ChatCompletions {
        base_url, api_key, ..
    } = r.provider()
    else {
        panic!(
            "expected ChatCompletions resolved-provider, got {:?}",
            r.provider()
        );
    };
    assert_eq!(base_url, "https://api.openai.com/v1");
    assert_eq!(api_key, "test-key");
    assert_eq!(r.preamble.as_deref(), Some("you are a careful coder"));
    assert_eq!(r.temperature, Some(0.2));
    assert_eq!(r.max_tokens(), Some(4096));
    assert_eq!(r.tool_call_max, MAX_TOOL_CALLS);
    assert_eq!(r.tool_result_max_bytes, DEFAULT_TOOL_RESULT_MAX_BYTES);
    assert_eq!(
        r.subagent_width_max,
        outrig::config::DEFAULT_SUBAGENT_WIDTH_MAX
    );

    unset_env(var);
}

#[test]
fn agent_explicit_model_overrides_default() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_OVERRIDE";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.review]
model    = "smart"
preamble = "be meticulous"
"#,
    ));

    let r = resolve_agent(&cfg, Some("review")).expect("resolves");
    assert_eq!(r.model_name(), "smart");
    assert_eq!(r.model_identifier(), "gpt-4o");

    unset_env(var);
}

#[test]
fn model_override_replaces_agent_model() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_MODEL_OVERRIDE_AGENT";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.review]
model    = "fast"
preamble = "be meticulous"
"#,
    ));

    let r = resolve_agent_with_overrides(&cfg, Some("review"), Some("smart")).expect("resolves");
    assert_eq!(r.model_name(), "smart");
    assert_eq!(r.model_identifier(), "gpt-4o");
    assert_eq!(r.preamble.as_deref(), Some("be meticulous"));

    unset_env(var);
}

#[test]
fn model_override_replaces_default_model() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_MODEL_OVERRIDE_DEFAULT";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.coding]
preamble = "code"
"#,
    ));

    let r = resolve_agent_with_overrides(&cfg, Some("coding"), Some("smart")).expect("resolves");
    assert_eq!(r.model_name(), "smart");
    assert_eq!(r.model_identifier(), "gpt-4o");

    unset_env(var);
}

#[test]
fn model_override_supplies_model_without_default() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_MODEL_OVERRIDE_NO_DEFAULT";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        "",
        r#"
[agents.coding]
preamble = "code"
"#,
    ));

    let r = resolve_agent_with_overrides(&cfg, Some("coding"), Some("fast")).expect("resolves");
    assert_eq!(r.model_name(), "fast");
    assert_eq!(r.model_identifier(), "gpt-4o-mini");

    unset_env(var);
}

#[test]
fn unknown_model_override_errors() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_MODEL_OVERRIDE_UNKNOWN";
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.coding]
preamble = "code"
"#,
    ));

    let err = resolve_agent_with_overrides(&cfg, Some("coding"), Some("ghost")).unwrap_err();
    assert!(
        matches!(
            &err,
            CliError::LlmResolve(LlmResolveError::UnknownModel { name }) if name == "ghost"
        ),
        "got: {err:?}",
    );
}

#[test]
fn tool_call_max_resolves_from_top_level_then_agent() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_TOOL_MAX";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"
default-model = "fast"
tool-call-max = 100
"#,
        r#"
[agents.coding]
preamble = "code"

[agents.review]
preamble = "review"
tool-call-max = 300
"#,
    ));

    let coding = resolve_agent(&cfg, Some("coding")).expect("coding resolves");
    assert_eq!(coding.tool_call_max, 100);

    let review = resolve_agent(&cfg, Some("review")).expect("review resolves");
    assert_eq!(review.tool_call_max, 300);

    unset_env(var);
}

#[test]
fn tool_result_max_resolves_from_top_level_then_agent() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_TOOL_RESULT_MAX";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"
default-model = "fast"
tool-result-max = 524288
"#,
        r#"
[agents.coding]
preamble = "code"

[agents.review]
preamble = "review"
tool-result-max = 1048576
"#,
    ));

    let coding = resolve_agent(&cfg, Some("coding")).expect("coding resolves");
    assert_eq!(coding.tool_result_max_bytes, 524288);

    let review = resolve_agent(&cfg, Some("review")).expect("review resolves");
    assert_eq!(review.tool_result_max_bytes, 1048576);

    unset_env(var);
}

#[test]
fn subagent_depth_max_resolves_from_default_then_top_level_then_agent() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_SUBAGENT_DEPTH";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"
default-model = "fast"
subagent-depth-max = 4
"#,
        r#"
[agents.coding]
preamble = "code"

[agents.review]
preamble = "review"
subagent-depth-max = 2
"#,
    ));

    // Agent unset -> top-level; agent set -> agent wins.
    let coding = resolve_agent(&cfg, Some("coding")).expect("coding resolves");
    assert_eq!(coding.subagent_depth_max, 4);
    let review = resolve_agent(&cfg, Some("review")).expect("review resolves");
    assert_eq!(review.subagent_depth_max, 2);

    unset_env(var);
}

#[test]
fn subagent_depth_max_absent_falls_back_to_default() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_SUBAGENT_DEPTH_DEFAULT";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"
default-model = "fast"
"#,
        r#"
[agents.coding]
preamble = "code"
"#,
    ));

    let coding = resolve_agent(&cfg, Some("coding")).expect("coding resolves");
    assert_eq!(
        coding.subagent_depth_max,
        outrig::config::DEFAULT_SUBAGENT_DEPTH_MAX
    );

    unset_env(var);
}

#[test]
fn subagent_width_max_resolves_from_default_then_top_level_then_agent() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_SUBAGENT_WIDTH";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"
default-model = "fast"
subagent-width-max = 6
"#,
        r#"
[agents.coding]
preamble = "code"

[agents.review]
preamble = "review"
subagent-width-max = 3
"#,
    ));

    let coding = resolve_agent(&cfg, Some("coding")).expect("coding resolves");
    assert_eq!(coding.subagent_width_max, 6);
    let review = resolve_agent(&cfg, Some("review")).expect("review resolves");
    assert_eq!(review.subagent_width_max, 3);

    unset_env(var);
}

#[test]
fn subagent_width_max_absent_falls_back_to_default() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_SUBAGENT_WIDTH_DEFAULT";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.coding]
preamble = "code"
"#,
    ));

    let coding = resolve_agent(&cfg, Some("coding")).expect("coding resolves");
    assert_eq!(
        coding.subagent_width_max,
        outrig::config::DEFAULT_SUBAGENT_WIDTH_MAX
    );

    unset_env(var);
}

/// An agent that declares no `preamble` sends no system prompt.
#[test]
fn missing_preamble_sends_none() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_PREAMBLE";
    set_env(var, "k");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.coding]
"#,
    ));

    let r = resolve_agent(&cfg, Some("coding")).expect("resolves");
    assert_eq!(r.preamble, None, "an unset preamble must stay unset");

    unset_env(var);
}

/// The agentless session `outrig run` starts when neither `--agent` nor
/// `default-agent` names one. It resolves against an empty agent: no
/// preamble, no image hint, no sampling overrides, and every limit from the
/// top-level config.
#[test]
fn no_agent_resolves_against_the_defaults() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_NO_AGENT";
    set_env(var, "test-key");
    let cfg = parse(&cfg_with_key_var(var, r#"default-model = "fast""#, ""));

    let r = resolve_agent(&cfg, None).expect("resolves without an agent");
    assert_eq!(r.agent_name, None);
    assert_eq!(r.preamble, None);
    assert_eq!(r.image, None);
    assert_eq!(r.temperature, None);
    assert_eq!(r.max_tokens(), None);
    assert_eq!(r.model_name(), "fast");
    assert_eq!(r.model_identifier(), "gpt-4o-mini");
    assert_eq!(r.tool_call_max, MAX_TOOL_CALLS);
    assert_eq!(r.tool_result_max_bytes, DEFAULT_TOOL_RESULT_MAX_BYTES);

    unset_env(var);
}

/// Declaring agents does not make one *apply*: an agentless session ignores
/// the `[agents]` table entirely rather than picking an arbitrary entry.
#[test]
fn no_agent_ignores_declared_agents() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_NO_AGENT_IGNORES";
    set_env(var, "test-key");
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.coding]
model    = "smart"
preamble = "you are a careful coder"
image    = "coding"
"#,
    ));

    let r = resolve_agent(&cfg, None).expect("resolves without an agent");
    assert_eq!(r.agent_name, None);
    assert_eq!(r.preamble, None);
    assert_eq!(r.image, None);
    assert_eq!(
        r.model_name(),
        "fast",
        "default-model, not the agent's model"
    );

    unset_env(var);
}

/// `--model` is the other way an agentless session names its model.
#[test]
fn no_agent_takes_the_model_override() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_NO_AGENT_MODEL";
    set_env(var, "test-key");
    let cfg = parse(&cfg_with_key_var(var, "", ""));

    let r =
        resolve_agent_with_overrides(&cfg, None, Some("smart")).expect("resolves without an agent");
    assert_eq!(r.model_name(), "smart");
    assert_eq!(r.model_identifier(), "gpt-4o");

    unset_env(var);
}

/// A model is the one thing an agentless session cannot do without, and the
/// error has no agent name to quote -- so it names the two knobs instead.
#[test]
fn no_agent_and_no_model_errors() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_NO_AGENT_NO_MODEL";
    set_env(var, "test-key");
    let cfg = parse(&cfg_with_key_var(var, "", ""));

    let err = resolve_agent(&cfg, None).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, CliError::LlmResolve(LlmResolveError::MissingModel)),
        "got: {err:?}",
    );
    assert!(
        msg.contains("--model"),
        "error should name --model; got: {msg}"
    );
    assert!(
        msg.contains("default-model"),
        "error should name default-model; got: {msg}",
    );

    unset_env(var);
}

#[test]
fn missing_agent_error_names_agent_flags() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_MISSING_AGENT";
    let cfg = parse(&cfg_with_key_var(
        var,
        r#"default-model = "fast""#,
        r#"
[agents.coding]
preamble = "hi"
"#,
    ));

    let err = resolve_agent(&cfg, Some("ghost")).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(
            err,
            CliError::LlmResolve(LlmResolveError::UnknownAgent { .. })
        ),
        "got: {err:?}",
    );
    assert!(
        msg.contains("--agent"),
        "error should name --agent; got: {msg}"
    );
    assert!(
        msg.contains("default-agent"),
        "error should name default-agent; got: {msg}",
    );
    assert!(
        msg.contains("ghost"),
        "error should quote the bad name; got: {msg}"
    );
}

#[test]
fn missing_model_errors() {
    // Construct a Config that bypasses validation: agent points at a model
    // name that has no [models.<name>] entry. Config::load_from_str does no
    // cross-reference checking on its own.
    let cfg = parse(
        r#"
[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OUTRIG_TEST_UNUSED_MISSING_MODEL}"

[agents.coding]
model    = "ghost"
preamble = "hi"
"#,
    );

    let err = resolve_agent(&cfg, Some("coding")).unwrap_err();
    assert!(
        matches!(
            &err,
            CliError::LlmResolve(LlmResolveError::UnknownModel { name }) if name == "ghost"
        ),
        "got: {err:?}",
    );
}

#[test]
fn agent_without_model_or_default_errors() {
    let cfg = parse(
        r#"
[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OUTRIG_TEST_UNUSED_NO_MODEL}"

[agents.coding]
preamble = "hi"
"#,
    );

    let err = resolve_agent(&cfg, Some("coding")).unwrap_err();
    assert!(
        matches!(
            &err,
            CliError::LlmResolve(LlmResolveError::AgentMissingModel { agent }) if agent == "coding"
        ),
        "got: {err:?}",
    );
}

/// Build a config naming an `anthropic` provider. `model_extra` lands inside
/// `[models.sonnet]`, `agents` at the bottom.
fn anthropic_cfg(env_name: &str, model_extra: &str, agents: &str) -> Config {
    parse(&format!(
        r#"
default-model = "sonnet"

[providers.claude]
style                = "anthropic"
base-url             = "https://api.anthropic.com"
api-key              = "${{{env_name}}}"
request-timeout-secs = 45

[models.sonnet]
provider   = "claude"
identifier = "claude-sonnet-4-6"
{model_extra}

{agents}
"#,
    ))
}

#[test]
fn anthropic_provider_resolves_connection_details() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_ANTHROPIC";
    set_env(var, "sk-ant-test");
    let cfg = anthropic_cfg(
        var,
        "",
        r#"
[agents.coding]
preamble = "you are a careful coder"
"#,
    );

    let r = resolve_agent(&cfg, Some("coding")).expect("resolves");
    assert_eq!(r.model_identifier(), "claude-sonnet-4-6");
    assert_eq!(r.provider_name(), "claude");
    let ResolvedProvider::Messages {
        base_url,
        api_key,
        request_timeout_secs,
        retry_budget_secs,
    } = r.provider()
    else {
        panic!(
            "expected Anthropic resolved-provider, got {:?}",
            r.provider()
        );
    };
    assert_eq!(base_url, "https://api.anthropic.com");
    assert_eq!(api_key, "sk-ant-test");
    assert_eq!(*request_timeout_secs, Some(45));
    assert_eq!(
        *retry_budget_secs, None,
        "an unset budget resolves to None, and the client default applies",
    );
    unset_env(var);
}

/// The model's ceiling covers every agent pointed at it; an agent that sets
/// its own still wins.
#[test]
fn model_max_tokens_is_the_fallback_for_the_agent() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_ANTHROPIC_MAX_TOKENS";
    set_env(var, "k");

    let cfg = anthropic_cfg(
        var,
        "max-tokens = 16384",
        r#"
[agents.inherits]
preamble = "hi"

[agents.overrides]
preamble   = "hi"
max-tokens = 4096
"#,
    );
    assert_eq!(
        resolve_agent(&cfg, Some("inherits"))
            .expect("resolves")
            .max_tokens(),
        Some(16384),
    );
    assert_eq!(
        resolve_agent(&cfg, Some("overrides"))
            .expect("resolves")
            .max_tokens(),
        Some(4096),
    );

    // Neither set: nothing is imposed, and the provider decides (which for
    // an identifier rig does not recognize means the turn errors -- see
    // tests/anthropic_mock.rs).
    let cfg = anthropic_cfg(
        var,
        "",
        r#"
[agents.inherits]
preamble = "hi"
"#,
    );
    assert_eq!(
        resolve_agent(&cfg, Some("inherits"))
            .expect("resolves")
            .max_tokens(),
        None,
    );

    unset_env(var);
}

#[test]
fn anthropic_unset_api_key_errors() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_ANTHROPIC_UNSET";
    unset_env(var);
    let cfg = anthropic_cfg(
        var,
        "",
        r#"
[agents.coding]
preamble = "hi"
"#,
    );

    let err = resolve_agent(&cfg, Some("coding")).expect_err("unset key should fail");
    assert!(
        matches!(err, CliError::Outrig(outrig::error::OutrigError::ApiKey(_))),
        "got: {err:?}"
    );
    assert!(
        err.to_string().contains(var),
        "error should name the missing var; got: {err}"
    );
}

#[test]
fn unset_api_key_errors() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_UNSET_API_KEY";
    unset_env(var);
    let cfg = parse(&format!(
        r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${{{var}}}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[agents.coding]
preamble = "hi"
"#,
    ));

    let err = resolve_agent(&cfg, Some("coding")).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, CliError::Outrig(outrig::error::OutrigError::ApiKey(_))),
        "got: {err:?}"
    );
    assert!(
        msg.contains(var),
        "error should name the missing var; got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Model aliases (task 0002-33): one name for a model, or for an ordered set of
// provider-equivalent rows. The config-layer half -- flattening order and the
// five validation rules -- lives in `outrig/tests/config_model_alias.rs`.
// ---------------------------------------------------------------------------

/// Three provider-equivalent rows on three providers, each keyed by its own
/// env var, plus a `smart` alias listing them in preference order.
fn three_vendor_alias_cfg(vars: [&str; 3]) -> Config {
    let [a, b, c] = vars;
    parse(&format!(
        r#"
default-model = "smart"

[providers.bedrock]
style    = "chat-completions"
base-url = "https://bedrock.example.invalid/v1"
api-key  = "${{{a}}}"

[providers.anthropic]
style    = "anthropic"
base-url = "https://api.anthropic.com"
api-key  = "${{{b}}}"

[providers.azure]
style    = "chat-completions"
base-url = "https://azure.example.invalid/v1"
api-key  = "${{{c}}}"

[models.smart]
alias = ["opus-5-bedrock", "opus-5-anthropic", "opus-5-azure"]

[models.opus-5-bedrock]
provider   = "bedrock"
identifier = "anthropic.claude-opus-5-v1:0"

[models.opus-5-anthropic]
provider   = "anthropic"
identifier = "claude-opus-5"

[models.opus-5-azure]
provider   = "azure"
identifier = "claude-opus-5-azure"

[agents.coding]
preamble = "hi"
"#,
    ))
}

/// The headline case: one name for one model, reachable through every surface
/// that already takes a model name.
#[test]
fn single_target_alias_resolves_through_model_flag_default_and_agent() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_ALIAS_SINGLE";
    set_env(var, "sk-test");
    let alias = "\n[models.opus]\nalias = \"fast\"\n";

    // via --model
    let cfg = parse(&format!(
        "{}{alias}",
        cfg_with_key_var(var, "", "[agents.coding]\npreamble = \"hi\"")
    ));
    let r = resolve_agent_with_overrides(&cfg, Some("coding"), Some("opus")).unwrap();
    assert_eq!(r.model_name(), "fast", "the concrete row wins the name");
    assert_eq!(r.alias_name.as_deref(), Some("opus"));
    assert_eq!(r.model_identifier(), "gpt-4o-mini");

    // via default-model
    let cfg = parse(&format!(
        "{}{alias}",
        cfg_with_key_var(
            var,
            "default-model = \"opus\"",
            "[agents.coding]\npreamble = \"hi\""
        )
    ));
    let r = resolve_agent(&cfg, Some("coding")).unwrap();
    assert_eq!(r.model_name(), "fast");
    assert_eq!(r.alias_name.as_deref(), Some("opus"));

    // via [agents.<n>].model
    let cfg = parse(&format!(
        "{}{alias}",
        cfg_with_key_var(
            var,
            "",
            "[agents.coding]\npreamble = \"hi\"\nmodel = \"opus\""
        )
    ));
    let r = resolve_agent(&cfg, Some("coding")).unwrap();
    assert_eq!(r.model_name(), "fast");
    assert_eq!(r.alias_name.as_deref(), Some("opus"));
}

/// The point of the indirection: repointing one line moves every agent naming
/// it, with no other edit.
#[test]
fn repointing_an_alias_moves_every_agent_naming_it() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_ALIAS_REPOINT";
    set_env(var, "sk-test");
    let agents = "[agents.one]\npreamble = \"a\"\nmodel = \"opus\"\n\n\
                  [agents.two]\npreamble = \"b\"\nmodel = \"opus\"";
    let mut cfg = parse(&format!(
        "{}\n[models.opus]\nalias = \"fast\"\n",
        cfg_with_key_var(var, "", agents)
    ));

    for agent in ["one", "two"] {
        assert_eq!(
            resolve_agent(&cfg, Some(agent)).unwrap().model_name(),
            "fast"
        );
    }

    // The single edit.
    cfg.models
        .insert("opus".to_string(), outrig::config::Model::alias(["smart"]));

    for agent in ["one", "two"] {
        let r = resolve_agent(&cfg, Some(agent)).unwrap();
        assert_eq!(r.model_name(), "smart");
        assert_eq!(r.model_identifier(), "gpt-4o");
        assert_eq!(r.alias_name.as_deref(), Some("opus"));
    }
}

/// The credential case the static half exists for: one committed config, and
/// each machine picks the row it is actually credentialed for.
#[test]
fn alias_selects_the_first_candidate_whose_key_is_set() {
    let vars = [
        "OUTRIG_TEST_LLM_RESOLVE_ALIAS_SEL_A",
        "OUTRIG_TEST_LLM_RESOLVE_ALIAS_SEL_B",
        "OUTRIG_TEST_LLM_RESOLVE_ALIAS_SEL_C",
    ];
    let cfg = three_vendor_alias_cfg(vars);

    // Only the second vendor's key is set, so the second candidate wins even
    // though it is not first in the list.
    unset_env(vars[0]);
    set_env(vars[1], "sk-test");
    unset_env(vars[2]);

    let r = resolve_agent(&cfg, Some("coding")).unwrap();
    assert_eq!(r.model_name(), "opus-5-anthropic");
    assert_eq!(r.alias_name.as_deref(), Some("smart"));
    assert_eq!(r.model_identifier(), "claude-opus-5");
    assert!(matches!(r.provider(), ResolvedProvider::Messages { .. }));

    // With the first also set, preference order decides.
    set_env(vars[0], "sk-test");
    let r = resolve_agent(&cfg, Some("coding")).unwrap();
    assert_eq!(r.model_name(), "opus-5-bedrock");
}

/// An empty variable is not a set one: `std::env::var` returns `Ok("")` for
/// `FOO=`, which would otherwise be selected and then fail at the endpoint
/// with a provider-side auth error.
#[test]
fn an_empty_api_key_variable_does_not_select_a_candidate() {
    let vars = [
        "OUTRIG_TEST_LLM_RESOLVE_ALIAS_EMPTY_A",
        "OUTRIG_TEST_LLM_RESOLVE_ALIAS_EMPTY_B",
        "OUTRIG_TEST_LLM_RESOLVE_ALIAS_EMPTY_C",
    ];
    let cfg = three_vendor_alias_cfg(vars);
    set_env(vars[0], "");
    set_env(vars[1], "sk-test");
    unset_env(vars[2]);

    let r = resolve_agent(&cfg, Some("coding")).unwrap();
    assert_eq!(r.model_name(), "opus-5-anthropic");
}

/// A list of three failing for three different reasons is exactly the case a
/// single-line error wastes an afternoon on.
#[test]
fn alias_with_no_selectable_candidate_names_every_reason() {
    let unset = "OUTRIG_TEST_LLM_RESOLVE_ALIAS_NONE";
    let empty = "OUTRIG_TEST_LLM_RESOLVE_ALIAS_NONE_EMPTY";
    unset_env(unset);
    set_env(empty, "");
    // The middle candidate fails for a third reason: its provider is gone.
    let mut cfg =
        three_vendor_alias_cfg([unset, "OUTRIG_TEST_LLM_RESOLVE_ALIAS_NONE_UNUSED", empty]);
    cfg.providers.remove("anthropic");

    let err = resolve_agent(&cfg, Some("coding")).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(
            err,
            CliError::LlmResolve(LlmResolveError::NoUsableAliasCandidate { .. })
        ),
        "got: {err:?}"
    );
    assert!(msg.contains("no usable model for alias \"smart\""), "{msg}");
    // Every candidate, each with its own distinct reason. The reasons are the
    // resolver's own errors, not a second wording of them, so a candidate
    // reads the same here as it would if named directly.
    assert!(
        msg.contains("opus-5-bedrock")
            && msg.contains(&format!("api-key env var {unset} is not set")),
        "{msg}"
    );
    assert!(
        msg.contains("opus-5-anthropic")
            && msg.contains("provider \"anthropic\" is not defined under [providers.<name>]"),
        "{msg}"
    );
    assert!(
        msg.contains("opus-5-azure")
            && msg.contains(&format!("api-key env var {empty} is set but empty")),
        "{msg}"
    );

    unset_env(empty);
}

/// A single-target alias is renaming, not choosing, so it must not be filtered
/// by selectability -- an unset key has to keep naming the variable, which is
/// the actionable part, rather than collapsing into a list of one.
#[test]
fn a_single_target_alias_keeps_its_targets_own_error() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_ALIAS_ONE_ERR";
    unset_env(var);
    let cfg = parse(&format!(
        "{}\n[models.opus]\nalias = \"fast\"\n",
        cfg_with_key_var(var, "", "[agents.coding]\npreamble = \"hi\"")
    ));

    let err = resolve_agent_with_overrides(&cfg, Some("coding"), Some("opus")).unwrap_err();
    assert!(
        matches!(err, CliError::Outrig(outrig::error::OutrigError::ApiKey(_))),
        "expected the target's own api-key error, got: {err:?}"
    );
    assert!(err.to_string().contains(var), "got: {err}");
}

/// The walk must be total on a `Config` that never went through `validate` --
/// built by hand in a test, or by a library embedder -- rather than recursing
/// until the stack runs out.
#[test]
fn hand_built_cycle_fails_resolution_without_hanging() {
    let mut cfg = Config::default();
    cfg.default_model = Some("a".to_string());
    cfg.models
        .insert("a".to_string(), outrig::config::Model::alias(["b"]));
    cfg.models
        .insert("b".to_string(), outrig::config::Model::alias(["a"]));

    let err = resolve_agent(&cfg, None).unwrap_err();
    assert!(
        err.to_string().contains("model alias cycle: a -> b -> a"),
        "got: {err}"
    );
}

/// An alias naming a name that is not in the table is a config error, not a
/// silent empty candidate list.
#[test]
fn hand_built_dangling_alias_target_fails_resolution() {
    let mut cfg = Config::default();
    cfg.default_model = Some("a".to_string());
    cfg.models
        .insert("a".to_string(), outrig::config::Model::alias(["ghost"]));

    let err = resolve_agent(&cfg, None).unwrap_err();
    assert!(
        err.to_string().contains("alias target \"ghost\""),
        "got: {err}"
    );
}

/// `resolve_agent_with_overrides` promises a `Result` and documents that it does
/// not assume `cfg.validate()` ran, so a row that is neither shape has to come
/// back as an error. `Model::source()` panics on exactly that input, which is
/// why the resolver classifies from the raw fields instead of calling it.
#[test]
fn a_shapeless_model_fails_resolution_rather_than_panicking() {
    let mut cfg = Config::default();
    cfg.default_model = Some("broken".to_string());
    // Neither `provider` nor `alias`: unreachable through `Config::load`, which
    // validates, but reachable for a config built in code.
    let mut broken = outrig::config::Model::new("p");
    broken.provider = None;
    cfg.models.insert("broken".to_string(), broken);

    let err = resolve_agent(&cfg, None).unwrap_err();
    assert!(
        err.to_string()
            .contains("names neither a provider nor an alias"),
        "got: {err}"
    );
}

/// What a model on `https://gateway.example/v1`, keyed `test-key`, resolves
/// to when it is called in `style`.
fn on_the_gateway(style: &str, request_timeout_secs: Option<u64>) -> ResolvedProvider {
    let base_url = "https://gateway.example/v1".to_string();
    let api_key = "test-key".to_string();
    let retry_budget_secs = None;
    match style {
        "chat-completions" => ResolvedProvider::ChatCompletions {
            base_url,
            api_key,
            request_timeout_secs,
            retry_budget_secs,
        },
        "responses" => ResolvedProvider::Responses {
            base_url,
            api_key,
            request_timeout_secs,
            retry_budget_secs,
        },
        "anthropic" => ResolvedProvider::Messages {
            base_url,
            api_key,
            request_timeout_secs,
            retry_budget_secs,
        },
        other => panic!("no style {other:?}"),
    }
}

/// The timeout cascades from provider to top level, then to the HTTP client's
/// built-in default. All remote styles share the same resolution path.
#[test]
fn remote_request_timeout_cascade() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_TIMEOUT_CASCADE";
    set_env(var, "test-key");
    for style in ["chat-completions", "responses", "anthropic"] {
        for (top, provider, expected) in [
            ("", "", None),
            ("request-timeout-secs = 120", "", Some(120)),
            (
                "request-timeout-secs = 120",
                "request-timeout-secs = 45",
                Some(45),
            ),
        ] {
            let cfg = parse(&format!(
                r#"
default-model = "m"
{top}

[providers.gateway]
style = "{style}"
base-url = "https://gateway.example/v1"
api-key = "${{{var}}}"
{provider}

[models.m]
provider = "gateway"
"#,
            ));
            let r = resolve_agent(&cfg, None).expect("resolves");
            assert_eq!(r.provider(), &on_the_gateway(style, expected));
        }
    }
    unset_env(var);
}

/// A model is called with its own `style`, else its provider's: on a provider
/// of each style, a row that sets none resolves as it always did, and a row
/// that sets one resolves to that one, with the provider's `base-url`, key and
/// timeout.
#[test]
fn a_model_resolves_to_its_own_style_else_its_providers() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_MODEL_STYLE";
    set_env(var, "test-key");
    let styles = ["chat-completions", "responses", "anthropic"];
    for provider_style in styles {
        for own in std::iter::once(None).chain(styles.map(Some)) {
            let cfg = parse(&format!(
                r#"
default-model = "m"

[providers.gateway]
style                = "{provider_style}"
base-url             = "https://gateway.example/v1"
api-key              = "${{{var}}}"
request-timeout-secs = 45

[models.m]
provider   = "gateway"
identifier = "model-id"
{}
"#,
                own.map_or(String::new(), |style| format!("style = \"{style}\"")),
            ));
            let r = resolve_agent(&cfg, None).expect("resolves");
            assert_eq!(
                r.provider(),
                &on_the_gateway(own.unwrap_or(provider_style), Some(45)),
                "a {provider_style} provider's model setting {own:?}"
            );
        }
    }
    unset_env(var);
}

/// An alias over two models of one provider, called in different styles,
/// resolves to each in its own style, in order, both at the provider's
/// endpoint.
#[test]
fn an_alias_over_one_providers_models_keeps_each_ones_style() {
    let var = "OUTRIG_TEST_LLM_RESOLVE_ALIAS_STYLES";
    set_env(var, "test-key");
    let cfg = parse(&format!(
        r#"
default-model = "chain"

[providers.gateway]
style    = "chat-completions"
base-url = "https://gateway.example/v1"
api-key  = "${{{var}}}"

[models.sonnet]
provider   = "gateway"
identifier = "claude-sonnet-4-6"
style      = "anthropic"

[models.fast]
provider   = "gateway"
identifier = "gpt-4o-mini"

[models.chain]
alias = ["sonnet", "fast"]
"#
    ));
    let r = resolve_agent(&cfg, None).expect("resolves");
    unset_env(var);

    let candidates: Vec<_> = r
        .candidates
        .iter()
        .map(|c| (c.model_name.as_str(), c.provider.clone()))
        .collect();
    assert_eq!(
        candidates,
        [
            ("sonnet", on_the_gateway("anthropic", None)),
            ("fast", on_the_gateway("chat-completions", None)),
        ]
    );
}
