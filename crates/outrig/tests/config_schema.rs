//! Integration tests for the config schema: round-trip parsing, unknown keys
//! set aside with a warning, and MCP shape parity.

use std::collections::BTreeMap;
use std::path::Path;

use outrig::config::{
    CapabilityProfile, Config, ConfigWarningKind, EnvValue, LlmProvider, McpServerSpec,
    MountAccess, RepoInstructions, Selection,
};
use outrig::error::OutrigError;

const FIXTURE: &str = include_str!("fixtures/config-full.toml");

mod config_schema {
    use super::*;

    #[test]
    fn fixture_round_trips_through_serde() {
        let parsed = Config::load_from_str(FIXTURE).expect("fixture parses");
        let reserialized = toml::to_string(&parsed).expect("config serializes");
        let again = Config::load_from_str(&reserialized).expect("reserialized parses");
        assert_eq!(parsed, again);
    }

    /// The `(key, line)` of each warning, in order, for a compact assertion.
    fn warned(cfg: &Config) -> Vec<(&str, usize)> {
        cfg.warnings().iter().map(|w| (w.key(), w.line())).collect()
    }

    /// An unknown key is dropped with a warning naming it, and the rest of the
    /// file loads. The type itself still refuses it: only the loader is lenient.
    #[test]
    fn unknown_top_level_key_is_a_warning() {
        let bad = r#"
default-agent = "coding"
oops          = "this key is not in the schema"
"#;
        let cfg = Config::load_from_str(bad).expect("an unknown key does not fail the load");
        assert_eq!(cfg.default_agent.as_deref(), Some("coding"));
        assert_eq!(warned(&cfg), [("oops", 3)]);
        let warning = &cfg.warnings()[0];
        assert_eq!(*warning.kind(), ConfigWarningKind::UnknownKey);
        assert_eq!(warning.file(), None);
        assert_eq!(warning.to_string(), "line 3: unknown key `oops`, ignored");

        let err = toml::from_str::<Config>(bad).expect_err("the type is still strict");
        assert!(err.to_string().contains("oops"), "got: {err}");
    }

    /// Keys a newer outrig's config could carry, each in a different kind of
    /// table: a whole table at the root, a key on a derived table, and a key on
    /// the internally tagged `LlmProvider`, whose error lands on the provider's
    /// header rather than the key. A table is one warning, not one per key in
    /// it, and the warnings come in file order.
    #[test]
    fn a_newer_outrigs_keys_are_warnings() {
        let cfg = Config::load_from_str(
            r#"
[telemetry]
mode = "record"

[providers.p]
style        = "chat-completions"
base-url     = "https://example.com/v1"
api-key      = "${KEY}"
prompt-cache = "auto"

[models."opus-4.8"]
provider         = "p"
identifier       = "opus"
reasoning-effort = "high"
"#,
        )
        .expect("a newer outrig's config loads");
        assert_eq!(
            warned(&cfg),
            [
                ("telemetry", 2),
                ("providers.p.prompt-cache", 9),
                ("models.\"opus-4.8\".reasoning-effort", 14),
            ],
        );
        let LlmProvider::ChatCompletions { base_url, .. } = &cfg.providers["p"] else {
            panic!(
                "expected the ChatCompletions variant, got {:?}",
                cfg.providers["p"]
            );
        };
        assert_eq!(base_url, "https://example.com/v1");
        assert_eq!(cfg.models["opus-4.8"].identifier.as_deref(), Some("opus"));
    }

    /// Two unknown keys in one provider: the second error lands on the same
    /// header as the first, and is answered by name all the same.
    #[test]
    fn every_unknown_key_in_a_provider_is_warned() {
        let cfg = Config::load_from_str(
            r#"
[providers.p]
style    = "messages"
base-url = "https://api.anthropic.com"
api-key  = "${KEY}"
alpha    = 1
beta     = 2
"#,
        )
        .expect("loads");
        assert_eq!(
            warned(&cfg),
            [("providers.p.alpha", 6), ("providers.p.beta", 7)]
        );
    }

    /// A provider written with dotted keys shares its span with its name, and
    /// its unknown key's error lands on that span. When the key is named like
    /// the provider, the error is still the provider's: only that key goes,
    /// and a provider beside it -- whose name is no provider field either --
    /// stays. Both spellings of dotted keys, in either file.
    #[test]
    fn a_dotted_provider_named_like_its_unknown_key_keeps_its_siblings() {
        let root_dotted = r#"
providers.extra.style    = "chat-completions"
providers.extra.base-url = "https://example.com/v1"
providers.extra.api-key  = "${KEY}"
providers.extra.extra    = 1
providers.keep.style     = "chat-completions"
providers.keep.base-url  = "https://example.com/v1"
providers.keep.api-key   = "${KEY}"
"#;
        let under_header = r#"
[providers]
extra.style    = "chat-completions"
extra.base-url = "https://example.com/v1"
extra.api-key  = "${KEY}"
extra.extra    = 1
keep.style     = "chat-completions"
keep.base-url  = "https://example.com/v1"
keep.api-key   = "${KEY}"
"#;
        let dir = tempfile::tempdir().unwrap();
        for (text, line) in [(root_dotted, 5), (under_header, 6)] {
            let global = dir.path().join("config.toml");
            std::fs::write(&global, text).unwrap();
            for cfg in [
                Config::load_from_str(text).expect("loads"),
                Config::load_global(&global).expect("loads"),
            ] {
                assert_eq!(warned(&cfg), [("providers.extra.extra", line)], "{text}");
                let names: Vec<_> = cfg.providers.keys().map(String::as_str).collect();
                assert_eq!(names, ["extra", "keep"], "{text}");
                let LlmProvider::ChatCompletions { base_url, .. } = &cfg.providers["extra"] else {
                    panic!(
                        "expected the ChatCompletions variant, got {:?}",
                        cfg.providers["extra"]
                    );
                };
                assert_eq!(base_url, "https://example.com/v1");
            }
        }
    }

    /// An unknown table holding a key of its own name is still one unknown key,
    /// however it is written.
    #[test]
    fn an_unknown_table_named_like_its_key_is_one_warning() {
        for text in ["\nextra.extra = 1\n", "\n[extra]\nextra = 1\n"] {
            let cfg = Config::load_from_str(text).expect("loads");
            assert_eq!(warned(&cfg), [("extra", 2)], "{text:?}");
        }
    }

    /// An element of an array of tables is named by its index, and only its
    /// own unknown key goes: the mount keeps its default access.
    #[test]
    fn an_unknown_key_in_an_array_of_tables_is_indexed() {
        let cfg = Config::load_from_str(
            r#"
[[workspace.mounts]]
host-path      = "/a"
container-path = "/a"

[[workspace.mounts]]
host-path      = "/b"
container-path = "/b"
acess          = "read-write"
"#,
        )
        .expect("loads");
        assert_eq!(warned(&cfg), [("workspace.mounts[1].acess", 9)]);
        assert_eq!(cfg.workspace.mounts.len(), 2);
        assert_eq!(cfg.workspace.mounts[1].access(), MountAccess::ReadOnly);
    }

    /// A section this build does not know, opened by a dotted header, is an
    /// unknown key like any other -- not a misquoted name, which needs a name
    /// before the dot.
    #[test]
    fn an_unknown_section_under_a_dotted_header_is_a_warning() {
        let cfg = Config::load_from_str(
            r#"
[telemetry.sinks]
file = "telemetry.jsonl"
"#,
        )
        .expect("loads");
        assert_eq!(warned(&cfg), [("telemetry", 2)]);
    }

    /// `[network]` and the `security` tables set nothing aside: what they leave
    /// out a container gets, so an unknown key there still fails the load.
    #[test]
    fn strict_tables_keep_failing_on_an_unknown_key() {
        for (key, toml) in [
            (
                "mod",
                r#"
[network]
mod = "filter"
"#,
            ),
            (
                "cap-dorp",
                r#"
[images.c]
dockerfile = "D"
context    = "ctx"

[images.c.security]
cap-dorp = ["ALL"]
"#,
            ),
            (
                "cap-dorp",
                r#"
[sidecars.s]
image = "mcp-tools"

[sidecars.s.security]
cap-dorp = ["ALL"]
"#,
            ),
        ] {
            let err = Config::load_from_str(toml).expect_err("a strict table refuses the key");
            let OutrigError::Config(toml_err) = &err else {
                panic!("expected OutrigError::Config, got: {err:?}");
            };
            assert!(
                toml_err
                    .to_string()
                    .contains(&format!("unknown field `{key}`")),
                "got: {toml_err}",
            );
        }
    }

    #[test]
    fn dotted_model_name_gets_quoting_hint() {
        let bad = r#"
[models.opus-4.7]
provider   = "anthropic"
identifier = "claude-opus-4-7"
"#;
        let err = Config::load_from_str(bad).unwrap_err();
        let OutrigError::ConfigDottedKey { source, .. } = &err else {
            panic!("expected OutrigError::ConfigDottedKey, got: {err:?}");
        };
        let inner = source.to_string();
        assert!(
            inner.contains("opus-4"),
            "inner toml error should still point at the offending header, got: {inner}",
        );
        let rendered = err.to_string();
        assert!(
            rendered.contains("help: key names containing `.` must be quoted"),
            "rendered error should carry the quoting hint, got: {rendered}",
        );
    }

    #[test]
    fn dotted_container_name_also_gets_quoting_hint() {
        // Same heuristic must fire for sections other than `[models]` --
        // here, an image whose name was meant to be `my.thing`.
        let bad = r#"
[images.my.thing]
dockerfile = "D"
context    = "ctx"
"#;
        let err = Config::load_from_str(bad).unwrap_err();
        assert!(
            matches!(err, OutrigError::ConfigDottedKey { .. }),
            "expected OutrigError::ConfigDottedKey, got: {err:?}",
        );
    }

    /// A header nesting an unknown key under a fixed table -- rather than
    /// splitting a chosen name -- is an ordinary unknown key: no quoting
    /// hint, no refused load. See issue #536.
    #[test]
    fn nested_unknown_table_under_fixed_table_is_just_a_warning() {
        let toml = r#"
session-root = "sessions"

[workspace.new-thing]
enabled = true
"#;
        let cfg = Config::load_from_str(toml).expect("a nested unknown table is not a dotted name");
        assert_eq!(warned(&cfg), [("workspace.new-thing", 4)]);
    }

    /// `[network]` stays strict -- an unknown key under it still fails the
    /// load -- but it is not a chosen name either, so no quoting hint is
    /// owed. See issue #536.
    #[test]
    fn nested_unknown_table_under_network_is_refused_without_hint() {
        let toml = r#"
[network.new-thing]
enabled = true
"#;
        let err = Config::load_from_str(toml).expect_err("network stays strict");
        let OutrigError::Config(toml_err) = &err else {
            panic!("expected OutrigError::Config, not the dotted-name hint, got: {err:?}");
        };
        assert!(
            toml_err.to_string().contains("unknown field `new-thing`"),
            "got: {toml_err}",
        );
    }

    #[test]
    fn mcp_short_and_full_normalize_equal() {
        let short_toml = r#"
[images.c]
dockerfile = "D"
context    = "ctx"

[images.c.mcp]
srv = ["bin", "arg1"]
"#;
        let full_toml = r#"
[images.c]
dockerfile = "D"
context    = "ctx"

[images.c.mcp]
srv = { command = ["bin", "arg1"] }
"#;

        let short = Config::load_from_str(short_toml).expect("short form parses");
        let full = Config::load_from_str(full_toml).expect("full form parses");

        let short_spec = short.images["c"].mcp()["srv"].clone();
        let full_spec = full.images["c"].mcp()["srv"].clone();

        assert!(
            matches!(short_spec, McpServerSpec::Short(_)),
            "array form should parse to Short, got: {short_spec:?}",
        );
        assert!(
            matches!(full_spec, McpServerSpec::Full { .. }),
            "table form should parse to Full, got: {full_spec:?}",
        );

        assert_eq!(short_spec.normalize(), full_spec.normalize());
        assert_eq!(
            short.images["c"].mcp()["srv"].normalize(),
            (vec!["bin".to_string(), "arg1".to_string()], BTreeMap::new()),
        );
    }

    #[test]
    fn fixture_spot_checks_match_documented_keys() {
        let cfg = Config::load_from_str(FIXTURE).expect("fixture parses");

        assert_eq!(cfg.default_image.as_deref(), Some("coding"));
        assert_eq!(cfg.default_agent.as_deref(), Some("coding"));
        assert_eq!(cfg.default_model.as_deref(), Some("fast"));
        assert_eq!(
            cfg.session_root.as_deref(),
            Some(std::path::Path::new("/var/lib/outrig/sessions")),
        );
        assert_eq!(cfg.tool_call_max, Some(100));
        assert_eq!(cfg.tool_result_max, Some(524288));
        assert_eq!(cfg.subagent_depth_max, Some(4));
        assert_eq!(cfg.subagent_width_max, Some(6));
        assert_eq!(cfg.children_max, Some(32));
        assert_eq!(cfg.model_concurrency_max, Some(4));
        assert_eq!(cfg.requests_max, Some(128));
        assert_eq!(cfg.token_budget, Some(20_000_000));
        assert_eq!(cfg.model_request_limit, Some(200));
        assert_eq!(cfg.model_request_warnings, Some(vec![20, 1]));
        assert_eq!(cfg.retry_budget_secs, Some(300));
        assert_eq!(cfg.mcp_call_timeout_secs, Some(900));

        let LlmProvider::ChatCompletions {
            base_url,
            api_key,
            request_timeout_secs,
            retry_budget_secs,
            ..
        } = &cfg.providers["openai"]
        else {
            panic!("expected ChatCompletions variant for [providers.openai]");
        };
        assert_eq!(base_url, "https://api.openai.com/v1");
        assert_eq!(api_key.var_name(), "OPENAI_API_KEY");
        assert_eq!(*request_timeout_secs, Some(90));
        assert_eq!(
            *retry_budget_secs,
            Some(120),
            "a provider's own budget overrides the top-level 300",
        );
        let LlmProvider::Messages {
            base_url: anthropic_base_url,
            api_key: anthropic_key,
            request_timeout_secs: anthropic_timeout,
            retry_budget_secs: anthropic_retry_budget,
            ..
        } = &cfg.providers["anthropic"]
        else {
            panic!("expected Anthropic variant for [providers.anthropic]");
        };
        // The bare official endpoint: the client appends `/v1/messages`.
        assert_eq!(anthropic_base_url, "https://api.anthropic.com");
        assert_eq!(anthropic_key.var_name(), "ANTHROPIC_API_KEY");
        assert_eq!(*anthropic_timeout, None);
        // Left unset on purpose, so the fixture covers the fall-through to the
        // top-level value as well as the override above.
        assert_eq!(*anthropic_retry_budget, None);

        assert_eq!(cfg.models["fast"].provider.as_deref(), Some("openai"));
        assert_eq!(
            cfg.models["fast"].identifier.as_deref(),
            Some("gpt-4o-mini")
        );
        assert_eq!(cfg.models["fast"].max_tokens, None);
        assert_eq!(cfg.models["fast"].context_window, None);

        let claude = &cfg.models["claude"];
        assert_eq!(claude.provider.as_deref(), Some("anthropic"));
        assert_eq!(claude.identifier.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(claude.max_tokens, Some(16384));
        assert_eq!(claude.context_window, Some(200_000));

        // A local model is an ordinary `openai` row pointed at a localhost
        // server; nothing about it is local to outrig.
        let LlmProvider::ChatCompletions {
            base_url: local_base_url,
            api_key: local_key,
            ..
        } = &cfg.providers["local"]
        else {
            panic!("expected ChatCompletions variant for [providers.local]");
        };
        assert_eq!(local_base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(local_key.var_name(), "OLLAMA_API_KEY");
        let local = &cfg.models["local-fast"];
        assert_eq!(local.provider.as_deref(), Some("local"));
        assert_eq!(local.identifier.as_deref(), Some("qwen3:4b"));

        // Alias rows carry no provider at all, and both spellings -- a bare
        // string and an array -- normalize to the same `Vec`.
        let opus = &cfg.models["opus"];
        assert_eq!(opus.provider, None);
        assert_eq!(opus.alias.as_deref(), Some(&["claude".to_string()][..]));
        assert_eq!(
            cfg.models["any-fast"].alias.as_deref(),
            Some(&["fast".to_string(), "local-fast".to_string()][..])
        );
        assert_eq!(cfg.models["any-fast"].selection, Some(Selection::Sticky));
        assert_eq!(cfg.models["any-fast"].strikes, Some(2));
        assert_eq!(opus.selection, None, "unset is head");
        assert_eq!(cfg.model_candidates("opus").expect("walks"), vec!["claude"]);

        let coding = &cfg.agents["coding"];
        assert_eq!(coding.model, None);
        assert_eq!(coding.image.as_deref(), Some("coding"));
        assert_eq!(coding.temperature, Some(0.2));
        assert_eq!(coding.max_tokens, Some(4096));
        assert_eq!(coding.tool_call_max, Some(300));
        assert_eq!(coding.tool_result_max, Some(1048576));
        assert_eq!(coding.subagent_depth_max, Some(2));
        assert_eq!(coding.subagent_width_max, Some(3));
        assert_eq!(coding.children_max, Some(16));
        assert_eq!(coding.model_concurrency_max, Some(2));
        assert_eq!(coding.requests_max, Some(64));
        assert_eq!(coding.token_budget, Some(5_000_000));
        assert_eq!(coding.model_request_limit, Some(50));
        assert_eq!(coding.model_request_warnings, Some(vec![5]));
        assert_eq!(cfg.agents["review"].model.as_deref(), Some("smart"));

        assert_eq!(cfg.workspace.host_path(), Path::new("."));
        assert_eq!(cfg.workspace.container_path(), Path::new("/workspace"));
        assert_eq!(cfg.workspace.mounts.len(), 2);
        assert_eq!(
            cfg.workspace.mounts[0].host_path(),
            Path::new(".agents/outrig/resources/docs"),
        );
        assert_eq!(
            cfg.workspace.mounts[0].declared_container_path(),
            Some(Path::new("/resources/docs")),
        );
        assert_eq!(cfg.workspace.mounts[0].access(), MountAccess::ReadOnly);
        assert_eq!(
            cfg.workspace.mounts[1].host_path(),
            Path::new(".agents/outrig/resources/cache"),
        );
        assert_eq!(
            cfg.workspace.mounts[1].declared_container_path(),
            Some(Path::new("/resources/cache")),
        );
        assert_eq!(cfg.workspace.mounts[1].access(), MountAccess::ReadWrite);

        let coding_ctr = &cfg.images["coding"];
        assert_eq!(
            coding_ctr.dockerfile(),
            Some(Path::new(".agents/outrig/images/coding/Dockerfile")),
        );
        assert_eq!(
            coding_ctr.context(),
            Some(Path::new(".agents/outrig/images/coding")),
        );
        // Inner map keys (build-args ARG names, mcp env-var names) keep user
        // casing -- they're not subject to the outer `rename_all = kebab-case`.
        assert_eq!(
            coding_ctr.build_args()["NODE_VERSION"],
            EnvValue::Literal("20".to_string()),
        );
        let coding_security = coding_ctr.security();
        assert_eq!(
            coding_security.capability_profile,
            CapabilityProfile::NoNetRaw
        );
        assert_eq!(coding_security.cap_drop, ["MKNOD", "SETFCAP"]);
        assert_eq!(coding_security.cap_add, ["NET_BIND_SERVICE"]);
        assert!(!coding_security.no_new_privileges);
        assert_eq!(coding_security.devices, ["/dev/fuse"]);
        assert_eq!(coding_security.unmask, ["/proc/*"]);
        // The sidecar block sets `devices` and `unmask` but leaves
        // `no-new-privileges` alone, so it keeps the safe default independently
        // of the primary.
        let tools_security = &cfg.sidecars["tools"].security;
        assert_eq!(tools_security.devices, ["/dev/fuse"]);
        assert_eq!(tools_security.unmask, ["/proc/*"]);
        assert!(tools_security.no_new_privileges);

        assert!(matches!(coding_ctr.mcp()["shell"], McpServerSpec::Short(_)));
        let (fs_cmd, fs_env) = coding_ctr.mcp()["fs"].normalize();
        assert_eq!(fs_cmd, vec!["mcp-server-filesystem", "/workspace"]);
        assert!(fs_env.is_empty());
        let (build_cmd, build_env) = coding_ctr.mcp()["build"].normalize();
        assert_eq!(build_cmd, vec!["cargo-mcp"]);
        assert_eq!(
            build_env["CARGO_HOME"],
            EnvValue::Literal("/workspace/.cargo".to_string()),
        );
        assert_eq!(coding_ctr.mcp()["build"].call_timeout_secs(), None);
        assert_eq!(coding_ctr.mcp()["tests"].call_timeout_secs(), Some(1800));
    }

    #[test]
    fn workspace_table_absent_yields_documented_defaults() {
        let cfg = Config::load_from_str("").expect("empty config parses");
        assert_eq!(cfg.workspace.host_path(), Path::new("."));
        assert_eq!(cfg.workspace.container_path(), Path::new("/workspace"));
        assert!(cfg.workspace.mounts.is_empty());
        // The defaults come from the accessors, not from the fields -- an
        // absent key stays absent so `merge` can fill it from the global file.
        assert_eq!(cfg.workspace.declared_host_path(), None);
        assert_eq!(cfg.workspace.declared_container_path(), None);
    }

    #[test]
    fn partial_workspace_round_trip_preserves_omitted_primary_key() {
        let cfg = Config::load_from_str(
            r#"
[workspace]
container-path = "/src"
"#,
        )
        .expect("config parses");
        let encoded = toml::to_string(&cfg).expect("config serializes");
        assert!(encoded.contains("container-path = \"/src\""));
        assert!(!encoded.contains("host-path"));

        // The omitted key must come back omitted, not defaulted -- a
        // round-tripped config that declares `host-path = "."` would stop
        // inheriting one from the global file. `merge` acting on that is
        // pinned in `config_merge.rs`; here the declaration state itself is
        // the assertion.
        let round_tripped = Config::load_from_str(&encoded).expect("serialized config parses");
        assert_eq!(round_tripped.workspace.declared_host_path(), None);
        assert_eq!(
            round_tripped.workspace.declared_container_path(),
            Some(Path::new("/src")),
        );
    }

    /// A config that declares no workspace at all must not grow one on the way
    /// out. Round-tripping such a config through a global that *does* declare
    /// one would otherwise stop inheriting.
    #[test]
    fn undeclared_workspace_serializes_no_table() {
        let cfg = Config::load_from_str("default-agent = \"coding\"\n").expect("config parses");
        let encoded = toml::to_string(&cfg).expect("config serializes");
        assert!(
            !encoded.contains("[workspace]"),
            "expected no workspace table, got: {encoded}",
        );
    }

    /// The key is absent from nearly every real config, so the default is what
    /// almost all agents get. It defaults to enabled, which is the opposite of
    /// `bool::default()` -- pin both the default and the opt-out round-trip.
    #[test]
    fn subagents_absent_defaults_to_enabled() {
        let cfg = Config::load_from_str(
            r#"
[agents.coding]
preamble = "you are a coding agent"
"#,
        )
        .expect("config parses");
        let agent = &cfg.agents["coding"];
        assert_eq!(agent.subagents, None);
        assert!(agent.subagents_enabled());
    }

    #[test]
    fn subagents_opt_out_round_trips() {
        let cfg = Config::load_from_str(
            r#"
[agents.coding]
subagents = false
"#,
        )
        .expect("config parses");
        assert!(!cfg.agents["coding"].subagents_enabled());

        let reserialized = toml::to_string(&cfg).expect("config serializes");
        let again = Config::load_from_str(&reserialized).expect("reserialized parses");
        assert!(!again.agents["coding"].subagents_enabled());
    }

    /// Absent from nearly every config, so what the default is called is what
    /// almost all agents get: the repository's instructions, loaded.
    #[test]
    fn repo_instructions_absent_means_the_default() {
        let cfg = Config::load_from_str(
            r#"
[agents.coding]
preamble = "you are a coding agent"
"#,
        )
        .expect("config parses");
        assert_eq!(cfg.agents["coding"].repo_instructions, None);
        assert_eq!(RepoInstructions::default(), RepoInstructions::AgentsMd);
    }

    #[test]
    fn repo_instructions_takes_both_values_and_round_trips() {
        for (value, expected) in [
            ("agents-md", RepoInstructions::AgentsMd),
            ("none", RepoInstructions::None),
        ] {
            let cfg = Config::load_from_str(&format!(
                "[agents.coding]\nrepo-instructions = \"{value}\"\n"
            ))
            .expect("config parses");
            assert_eq!(cfg.agents["coding"].repo_instructions, Some(expected));

            let reserialized = toml::to_string(&cfg).expect("config serializes");
            assert!(
                reserialized.contains(&format!("repo-instructions = \"{value}\"")),
                "{reserialized}"
            );
            let again = Config::load_from_str(&reserialized).expect("reserialized parses");
            assert_eq!(cfg, again);
        }
    }

    #[test]
    fn repo_instructions_refuses_another_value() {
        let err = Config::load_from_str("[agents.coding]\nrepo-instructions = \"claude-md\"\n")
            .expect_err("a value that is neither fails");
        let msg = err.to_string();
        assert!(
            msg.contains("claude-md") && (msg.contains("agents-md") || msg.contains("none")),
            "error should quote the value and name a legal one, got: {msg}"
        );
    }

    #[test]
    fn container_security_absent_yields_documented_defaults() {
        let cfg = Config::load_from_str(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"
"#,
        )
        .expect("config parses");
        let security = cfg.images["coding"].security();
        assert_eq!(security.capability_profile, CapabilityProfile::Default);
        assert!(security.cap_drop.is_empty());
        assert!(security.cap_add.is_empty());
        assert!(security.no_new_privileges);
        assert!(security.devices.is_empty());
        assert!(security.unmask.is_empty());
    }

    /// `no-new-privileges` defaults to `true`, which is the opposite of
    /// `bool::default()`. The container-level `#[serde(default)]` on
    /// `ContainerSecurity` is what fills the omitted key from the hand-written
    /// `Default` impl -- swapping that impl back to a derive would silently
    /// unhardened every container, so pin the whole round-trip: an empty
    /// `[security]` table parses to the safe value and serializes back to
    /// nothing at all.
    #[test]
    fn empty_security_table_round_trips_to_hardened_defaults() {
        let cfg = Config::load_from_str(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
"#,
        )
        .expect("config parses");
        let security = cfg.images["coding"].security();
        assert!(security.no_new_privileges);
        assert!(security.devices.is_empty());
        assert!(security.unmask.is_empty());

        let rendered = toml::to_string(&cfg).expect("config serializes");
        assert!(
            !rendered.contains("no-new-privileges")
                && !rendered.contains("devices")
                && !rendered.contains("unmask"),
            "an untouched security block should be elided, got:\n{rendered}",
        );
    }

    #[test]
    fn capability_profile_values_are_validated_by_schema() {
        let bad = r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
capability-profile = "wide-open"
"#;
        let err = Config::load_from_str(bad).unwrap_err();
        let OutrigError::Config(toml_err) = err else {
            panic!("expected OutrigError::Config, got: {err:?}");
        };
        let msg = toml_err.to_string();
        assert!(
            msg.contains("wide-open") || msg.contains("unknown variant"),
            "error should explain invalid capability profile, got: {msg}",
        );
    }

    #[test]
    fn workspace_mount_access_values_are_validated_by_schema() {
        let bad = r#"
[[workspace.mounts]]
host-path      = "docs"
container-path = "/resources/docs"
access         = "write-mostly"
"#;
        let err = Config::load_from_str(bad).unwrap_err();
        let OutrigError::Config(toml_err) = err else {
            panic!("expected OutrigError::Config, got: {err:?}");
        };
        let msg = toml_err.to_string();
        assert!(
            msg.contains("write-mostly") || msg.contains("unknown variant"),
            "error should explain invalid mount access, got: {msg}",
        );
    }

    #[test]
    fn network_action_values_are_validated_by_schema() {
        let bad = r#"
[network]
default = "ask"
"#;
        let err = Config::load_from_str(bad).unwrap_err();
        let OutrigError::Config(toml_err) = err else {
            panic!("expected OutrigError::Config, got: {err:?}");
        };
        let msg = toml_err.to_string();
        assert!(
            msg.contains("ask") || msg.contains("unknown variant"),
            "error should explain invalid network action, got: {msg}",
        );
    }

    /// One typo per table shape. Each used to parse without a word: the
    /// `enviroment` entry started with no env, and a `comand` beside `sidecar`
    /// or `image` turned an exec-stdio entry into entrypoint-stdio. The type
    /// refuses each by name, and a config file's load reports each by name.
    #[test]
    fn mcp_table_unknown_fields_are_named() {
        let cases = [
            (
                "enviroment",
                r#"build = { command = ["cargo-mcp"], enviroment = { GH_TOKEN = "${GITHUB_TOKEN}" } }"#,
            ),
            (
                "comand",
                r#"lint = { comand = ["mcp-lint"], sidecar = "tools" }"#,
            ),
            (
                "comand",
                r#"grep = { comand = ["mcp-grep"], image = "ghcr.io/example/grep:1" }"#,
            ),
            (
                "arg",
                r#"serve = { image = "ghcr.io/example/fs:1", arg = ["/workspace"] }"#,
            ),
        ];
        for (key, entry) in cases {
            let bad = format!(
                r#"
[images.c]
dockerfile = "D"
context    = "ctx"

[images.c.mcp]
{entry}
"#
            );
            let err = toml::from_str::<Config>(&bad).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("unknown field `{key}`")),
                "error should name `{key}` in {entry}, got: {msg}",
            );

            let cfg = Config::load_from_str(&bad).expect("a config file's load sets it aside");
            let server = entry.split_whitespace().next().expect("server name");
            assert_eq!(
                cfg.warnings()
                    .iter()
                    .map(|w| w.key().to_owned())
                    .collect::<Vec<_>>(),
                [format!("images.c.mcp.{server}.{key}")],
            );
        }
    }

    /// The schema `outrig mcp` hands an agent says the same thing the parser
    /// does: a table entry takes only its own keys.
    #[test]
    fn mcp_table_schema_denies_additional_properties() {
        let schema = serde_json::to_value(schemars::schema_for!(McpServerSpec)).unwrap();
        let table = schema["anyOf"]
            .as_array()
            .expect("an untagged enum schema is an anyOf")
            .iter()
            .find(|branch| branch["type"] == "object")
            .expect("one branch is the table form");
        assert_eq!(table["additionalProperties"], false, "{table}");
    }

    #[test]
    fn network_entry_unknown_fields_are_rejected() {
        let bad = r#"
[network]
allow = [{ host = "example.com", method = "GET" }]
"#;
        let err = Config::load_from_str(bad).unwrap_err();
        let OutrigError::Config(toml_err) = err else {
            panic!("expected OutrigError::Config, got: {err:?}");
        };
        let msg = toml_err.to_string();
        assert!(
            msg.contains("method")
                || msg.contains("unknown field")
                || msg.contains("did not match any variant"),
            "error should reject unknown network entry field, got: {msg}",
        );
    }
}
