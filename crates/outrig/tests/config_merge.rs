//! Integration tests for `Config::validate`, `merge`, and `Config::load`.
//! Mirrors every rule in `doc/reference/config.md`'s "Validation rules" plus
//! the merge semantics documented in "Resolution: which file wins".

use std::fs;
use std::path::Path;

use tempfile::tempdir;

use outrig::config::{
    ApiKeyRef, BuildImageNameError, ChatCompletionsOptions, Config, ConfigSource,
    ConfigValidationError, DEFAULT_HOST_GRACE_SECS, EnvValue, EventsMode, HOST_GRACE_SECS_CEILING,
    ImageConfig, LlmProvider, McpServerSpec, MountAccess, MountConfig, MountRuleViolation,
    NetworkAction, NetworkEntry, NetworkMode, NetworkPolicy, REQUEST_TIMEOUT_SECS_CEILING,
    SecurityRuleViolation, SidecarOnFailure, SidecarStart, SidecarView, SidecarWorkspaceAccess,
    Workspace, check_build_image_name, merge,
};
use outrig::error::OutrigError;

const FIXTURE_FULL: &str = include_str!("fixtures/config-full.toml");

/// The operator's side of a two-file fixture: one keyed provider and the model
/// it serves. Only the global file may declare a provider that carries an
/// `api-key`, so a test that needs a resolvable model beside a repo file writes
/// this with `write_global_cfg` and passes the path as the global config.
const PROVIDER_AND_FAST_MODEL: &str = r#"
[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
"#;

fn parse(s: &str) -> Config {
    Config::load_from_str(s).expect("config parses")
}

fn expect_validation_err(cfg: &Config, repo_root: Option<&Path>) -> ConfigValidationError {
    match cfg.validate(repo_root) {
        Err(OutrigError::ConfigValidation(e)) => e,
        Err(other) => panic!("expected ConfigValidation, got: {other:?}"),
        Ok(()) => panic!("expected validation error, got Ok"),
    }
}

/// Unwrap the validation error out of a failed `Config::load`. A repo-only
/// rule is broken by one file and says so, so its error arrives wrapped in the
/// file's name; a rule of the merged config belongs to no single file and
/// arrives bare.
fn expect_load_validation_err(err: OutrigError) -> ConfigValidationError {
    match in_file_source(err) {
        OutrigError::ConfigValidation(e) => e,
        other => panic!("expected ConfigValidation, got: {other:?}"),
    }
}

/// The error an `OutrigError::ConfigFile` names a file on, or `err` as it is
/// when no file was named.
fn in_file_source(err: OutrigError) -> OutrigError {
    match err {
        OutrigError::ConfigFile { source, .. } => *source,
        other => other,
    }
}

/// The file an error names, which a test that cares which of the files in
/// play failed asserts on. Panics when the error names none.
fn named_file(err: &OutrigError) -> &Path {
    match err {
        OutrigError::ConfigFile { path, .. } => path,
        other => panic!("expected the error to name its config file, got: {other:?}"),
    }
}

/// Write `body` to `<root>/.agents/outrig/config.toml`, creating the tree,
/// and return the path written, for a test that asserts on where an error
/// came from.
fn write_repo_cfg(root: &Path, body: &str) -> std::path::PathBuf {
    let agents = root.join(".agents/outrig");
    fs::create_dir_all(&agents).unwrap();
    let path = agents.join("config.toml");
    fs::write(&path, body).unwrap();
    path
}

/// Write `body` to `<dir>/config.toml` and return the path, for use as a
/// `--global-config` target.
fn write_global_cfg(dir: &Path, body: &str) -> std::path::PathBuf {
    let path = dir.join("config.toml");
    fs::write(&path, body).unwrap();
    path
}

mod config_validate {
    use super::*;

    #[test]
    fn all_good_validates_clean() {
        let cfg = parse(FIXTURE_FULL);
        cfg.validate(None).expect("fixture validates structurally");
    }

    #[test]
    fn network_filter_policy_validates_clean() {
        let cfg = parse(
            r#"
[network]
mode    = "filter"
default = "allow"
allow   = ["github.com:443", "*.npmjs.org", "10.0.0.0/8", "[2001:db8::1]:443"]
deny    = ["*:22", { host = "169.254.169.254", port = 80 }]
"#,
        );
        cfg.validate(None).expect("network filter policy validates");
        assert_eq!(cfg.network.mode(), NetworkMode::Filter);
        let policy = cfg.network.policy();
        assert_eq!(policy.default, NetworkAction::Allow);
        assert_eq!(policy.allow[0], NetworkEntry::with_port("github.com", 443));
        assert_eq!(policy.allow[1], NetworkEntry::new("*.npmjs.org"));
        assert_eq!(policy.allow[2], NetworkEntry::new("10.0.0.0/8"));
        assert_eq!(policy.allow[3], NetworkEntry::with_port("2001:db8::1", 443),);
        assert_eq!(policy.deny[0], NetworkEntry::with_port("*", 22),);
        assert_eq!(
            policy.deny[1],
            NetworkEntry::with_port("169.254.169.254", 80),
        );
    }

    #[test]
    fn network_filter_requires_at_least_one_entry() {
        let cfg = parse(
            r#"
[network]
mode = "filter"
default = "allow"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::NetworkPolicyInvalid { ref message } if message.contains("requires at least one")),
            "got: {err:?}",
        );
    }

    #[test]
    fn network_policy_rejects_malformed_host_and_zero_port() {
        let malformed = parse(
            r#"
[network]
mode  = "filter"
allow = ["bad host"]
"#,
        );
        let err = expect_validation_err(&malformed, None);
        assert!(
            matches!(err, ConfigValidationError::NetworkPolicyInvalid { ref message } if message.contains("whitespace")),
            "got: {err:?}",
        );

        let zero_port = parse(
            r#"
[network]
mode  = "filter"
allow = [{ host = "example.com", port = 0 }]
"#,
        );
        let err = expect_validation_err(&zero_port, None);
        assert!(
            matches!(err, ConfigValidationError::NetworkPolicyInvalid { ref message } if message.contains("between 1 and 65535")),
            "got: {err:?}",
        );
    }

    #[test]
    fn dangling_default_image_errors() {
        let cfg = parse(
            r#"
default-image = "missing"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::UnknownDefaultImage { ref name } if name == "missing"),
            "got: {err:?}",
        );
    }

    #[test]
    fn dangling_default_agent_errors() {
        let cfg = parse(
            r#"
default-agent = "ghost"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::UnknownDefaultAgent { ref name } if name == "ghost"),
            "got: {err:?}",
        );
    }

    /// `outrig` is reserved so the built-in `outrig__<tool>` names cannot be
    /// shadowed by a configured server's tools.
    #[test]
    fn mcp_server_named_outrig_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.mcp]
outrig = ["some-server"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(
                err,
                ConfigValidationError::ReservedMcpServerName { ref server, .. }
                    if server == "outrig"
            ),
            "got: {err:?}",
        );
    }

    #[test]
    fn dangling_default_model_errors() {
        let cfg = parse(
            r#"
default-model = "phantom"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::UnknownDefaultModel { ref name } if name == "phantom"),
            "got: {err:?}",
        );
    }

    #[test]
    fn dangling_agent_model_errors() {
        let cfg = parse(
            r#"
[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[agents.review]
model = "missing"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::UnknownAgentModel { agent, model } => {
                assert_eq!(agent, "review");
                assert_eq!(model, "missing");
            }
            other => panic!("expected UnknownAgentModel, got: {other:?}"),
        }
    }

    #[test]
    fn dangling_model_provider_errors() {
        let cfg = parse(
            r#"
[models.fast]
provider   = "ghost"
identifier = "gpt-4o-mini"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::UnknownModelProvider { model, provider } => {
                assert_eq!(model, "fast");
                assert_eq!(provider, "ghost");
            }
            other => panic!("expected UnknownModelProvider, got: {other:?}"),
        }
    }

    #[test]
    fn dangling_agent_container_errors() {
        let cfg = parse(
            r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[agents.coding]
image = "ghost"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::UnknownAgentImage { agent, image } => {
                assert_eq!(agent, "coding");
                assert_eq!(image, "ghost");
            }
            other => panic!("expected UnknownAgentImage, got: {other:?}"),
        }
    }

    #[test]
    fn agent_omits_model_and_no_default_errors() {
        let cfg = parse(
            r#"
[agents.coding]
preamble = "hi"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::AgentMissingModel { agent } => {
                assert_eq!(agent, "coding");
            }
            other => panic!("expected AgentMissingModel, got: {other:?}"),
        }
    }

    #[test]
    fn agent_omits_model_with_default_resolves() {
        let cfg = parse(
            r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[agents.coding]
preamble = "hi"
"#,
        );
        cfg.validate(None)
            .expect("agent without model resolves through default-model");
    }

    #[test]
    fn mcp_server_name_invalid_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

  [images.coding.mcp]
  "bad name" = ["bin"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::InvalidMcpServerName { image, server } => {
                assert_eq!(image, "coding");
                assert_eq!(server, "bad name");
            }
            other => panic!("expected InvalidMcpServerName, got: {other:?}"),
        }
    }

    #[test]
    fn mcp_server_name_leading_dash_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

  [images.coding.mcp]
  "-leading" = ["bin"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(matches!(
            err,
            ConfigValidationError::InvalidMcpServerName { .. }
        ));
    }

    /// The issue's case. podman and buildah split an entry at its first `=`,
    /// so `"A=B" = "c"` sets `A` to `B=c`: a key nobody wrote, configured
    /// with a value nobody wrote. It is refused when the config loads rather
    /// than acted on at the first server connect.
    #[test]
    fn mcp_env_key_with_an_equals_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

  [images.coding.mcp]
  build = { command = ["cargo-mcp"], env = { "A=B" = "c" } }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::McpEnvKeyInvalid {
                ref image,
                ref server,
                ref key,
                ..
            } => {
                assert_eq!(image, "coding");
                assert_eq!(server, "build");
                assert_eq!(key, "A=B");
            }
            other => panic!("expected McpEnvKeyInvalid, got: {other:?}"),
        }
        let msg = err.to_string();
        assert!(
            msg.contains(r#"env key "A=B" is not an environment variable name"#),
            "{msg}"
        );
        assert!(msg.contains("^[A-Za-z_][A-Za-z0-9_]*$"), "{msg}");
    }

    /// Every shape podman misreads, and the empty key the engine refuses
    /// outright -- the one that failed the session with podman's own message
    /// rather than with the config's.
    #[test]
    fn mcp_env_key_that_is_not_a_variable_name_errors() {
        for key in ["", "A=B", "my-key", "1AB", "K*", " K", "K ", "a.b"] {
            let cfg = parse(&format!(
                r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

  [images.coding.mcp]
  build = {{ command = ["cargo-mcp"], env = {{ {key:?} = "v" }} }}
"#
            ));
            let err = expect_validation_err(&cfg, None);
            assert!(
                matches!(&err, ConfigValidationError::McpEnvKeyInvalid { key: k, .. } if k == key),
                "{key:?}: {err:?}"
            );
        }
    }

    /// A key sets a variable inside the container, where lower case is
    /// ordinary -- the grammar is wider than a `${VAR}` reference's.
    #[test]
    fn mcp_env_key_may_be_lower_case() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

  [images.coding.mcp]
  build = { command = ["cargo-mcp"], env = { http_proxy = "http://p:3128", _k1 = "v" } }
"#,
        );
        cfg.validate(None).expect("a lower-case env key is a key");
    }

    #[test]
    fn build_arg_key_that_is_not_a_variable_name_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"
build-args = { "A=B" = "c" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::BuildArgKeyInvalid {
                ref image, ref key, ..
            } => {
                assert_eq!(image, "coding");
                assert_eq!(key, "A=B");
            }
            other => panic!("expected BuildArgKeyInvalid, got: {other:?}"),
        }
        assert!(
            err.to_string()
                .contains("build-arg key \"A=B\" is not an environment variable name"),
            "{err}"
        );
    }

    #[test]
    fn build_image_name_invalid_errors() {
        // A build image's name becomes its container image repository, so an
        // uppercase / spaced name is rejected at config load.
        let cfg = parse(
            r#"
[images."Bad Name"]
dockerfile = "D"
context    = "ctx"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        // The message says what `check_build_image_name` does about the name.
        assert!(
            err.to_string()
                .starts_with("image \"Bad Name\": a build image's name becomes its repository, which can't hold 'B'"),
            "{err}"
        );
        // The variant carries the reason, and its message is built from it.
        match err {
            ConfigValidationError::BuildImageNameInvalid { image, reason, .. } => {
                assert_eq!(image, "Bad Name");
                assert_eq!(
                    reason,
                    BuildImageNameError::InvalidCharacter { character: 'B' }
                );
                assert_eq!(
                    ConfigValidationError::build_image_name_invalid(&image, reason.clone())
                        .to_string(),
                    format!("image {image:?}: {reason}")
                );
            }
            other => panic!("expected BuildImageNameInvalid, got: {other:?}"),
        }
    }

    /// Each way a name fails says which. The separators are podman's:
    /// `podman image exists` (podman 5.7) refuses `a..b`, `a._b`, `a-.b`, and
    /// `a___b` as an "invalid reference format", and parses every accepted
    /// name here. A name is a single component, so nothing path-shaped passes.
    #[test]
    fn check_build_image_name_says_what_is_wrong() {
        use BuildImageNameError as E;

        for name in ["a.b", "a_b", "a__b", "a--b", "1abc", "rust-dev"] {
            assert_eq!(check_build_image_name(name), Ok(()), "{name:?}");
        }
        let separator = |run: &str| E::InvalidSeparator {
            separator: run.to_string(),
        };
        for (name, want) in [
            ("", E::Empty),
            ("RustDev", E::InvalidCharacter { character: 'R' }),
            ("a/b", E::InvalidCharacter { character: '/' }),
            ("../a", E::InvalidCharacter { character: '/' }),
            ("/abs", E::InvalidCharacter { character: '/' }),
            (".", E::SeparatorAtEdge { separator: '.' }),
            ("..", E::SeparatorAtEdge { separator: '.' }),
            ("-a", E::SeparatorAtEdge { separator: '-' }),
            ("a-", E::SeparatorAtEdge { separator: '-' }),
            ("a..b", separator("..")),
            ("a._b", separator("._")),
            ("a-.b", separator("-.")),
            ("a___b", separator("___")),
        ] {
            assert_eq!(check_build_image_name(name), Err(want), "{name:?}");
        }
    }

    /// A name's tag is `docker.io/library/<name>` to buildah, which refuses a
    /// repository over 255 characters, so 237 is the longest a name can be.
    #[test]
    fn a_build_image_name_over_237_characters_is_refused() {
        let at_limit = "a".repeat(237);
        assert_eq!(check_build_image_name(&at_limit), Ok(()));
        let over = "a".repeat(238);
        assert_eq!(
            check_build_image_name(&over),
            Err(BuildImageNameError::TooLong { len: 238, max: 237 })
        );

        let block = |name: &str| {
            parse(&format!(
                "[images.{name}]\ndockerfile = \"D\"\ncontext    = \"ctx\"\n"
            ))
        };
        block(&at_limit)
            .validate(None)
            .expect("237 characters validates");
        let err = expect_validation_err(&block(&over), None);
        assert!(
            err.to_string().contains("can't be longer than 237"),
            "{err}"
        );
        assert!(matches!(
            err,
            ConfigValidationError::BuildImageNameInvalid {
                image,
                reason: BuildImageNameError::TooLong { .. },
                ..
            } if image == over
        ));
    }

    /// The check is written out so it can say what's wrong, and accepts
    /// exactly the grammar its docs give: every name of up to five characters
    /// from an alphabet that reaches each way to fail.
    #[test]
    fn check_build_image_name_accepts_exactly_its_grammar() {
        let grammar = regex::Regex::new(r"^[a-z0-9]+(([._]|__|-+)[a-z0-9]+)*$").unwrap();
        let mut names = vec![String::new()];
        let mut longest = names.clone();
        for _ in 0..5 {
            longest = longest
                .iter()
                .flat_map(|name| "a1._-A/".chars().map(move |c| format!("{name}{c}")))
                .collect();
            names.extend(longest.iter().cloned());
        }
        for name in &names {
            assert_eq!(
                check_build_image_name(name).is_ok(),
                grammar.is_match(name),
                "{name:?}"
            );
        }
    }

    #[test]
    fn build_image_repo_specific_name_validates() {
        let cfg = parse(
            r#"
[images.outrig-standard]
dockerfile = "D"
context    = "ctx"
"#,
        );
        cfg.validate(None)
            .expect("repo-specific lowercase build image name validates");
    }

    #[test]
    fn image_name_config_skips_build_name_check() {
        // Image-name (pull) configs use `image-name` as the tag, so the block
        // key is just a label and isn't constrained to a repository grammar.
        let cfg = parse(
            r#"
[images."Pull Only"]
image-name = "docker.io/library/alpine:latest"
"#,
        );
        cfg.validate(None)
            .expect("image-name config block key is not constrained");
    }

    #[test]
    fn mcp_command_empty_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

  [images.coding.mcp]
  srv = []
"#,
        );
        // Sanity: shape is Short with empty command.
        assert!(matches!(
            cfg.images["coding"].mcp()["srv"],
            McpServerSpec::Short(ref v) if v.is_empty(),
        ));
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::EmptyMcpCommand { image, server } => {
                assert_eq!(image, "coding");
                assert_eq!(server, "srv");
            }
            other => panic!("expected EmptyMcpCommand, got: {other:?}"),
        }
    }

    #[test]
    fn session_root_relative_errors() {
        let cfg = parse(
            r#"
session-root = "relative/path"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SessionRootNotAbsolute { path } => {
                assert_eq!(path, std::path::PathBuf::from("relative/path"));
            }
            other => panic!("expected SessionRootNotAbsolute, got: {other:?}"),
        }
    }

    #[test]
    fn dockerfile_missing_on_disk_errors() {
        let tmp = tempdir().unwrap();
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "Dockerfile"
context    = "."
"#,
        );
        let err = expect_validation_err(&cfg, Some(tmp.path()));
        let err_text = err.to_string();
        match err {
            ConfigValidationError::DockerfileMissing {
                image,
                path,
                declared_in,
                ..
            } => {
                assert_eq!(image, "coding");
                assert_eq!(path, std::path::PathBuf::from("Dockerfile"));
                // Parsed with `load_from_str`, so nothing recorded a source.
                // The diagnostic names no file rather than guessing one --
                // there is no config file here that mentions this image.
                assert_eq!(
                    declared_in, None,
                    "a sourceless entry must not invent a declaring file",
                );
                assert!(
                    !err_text.contains("declared in"),
                    "the clause is omitted entirely, not rendered as None: {err_text}",
                );
            }
            other => panic!("expected DockerfileMissing, got: {other:?}"),
        }
    }

    #[test]
    fn context_missing_on_disk_errors() {
        let tmp = tempdir().unwrap();
        // dockerfile exists but context doesn't.
        fs::write(tmp.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "Dockerfile"
context    = "missing-ctx"
"#,
        );
        let err = expect_validation_err(&cfg, Some(tmp.path()));
        match err {
            ConfigValidationError::ContextMissing {
                image,
                path,
                declared_in,
                ..
            } => {
                assert_eq!(image, "coding");
                assert_eq!(path, std::path::PathBuf::from("missing-ctx"));
                assert_eq!(declared_in, None);
            }
            other => panic!("expected ContextMissing, got: {other:?}"),
        }
    }

    #[test]
    fn disk_checks_skipped_when_repo_root_is_none() {
        // Same shape as dockerfile_missing_on_disk_errors and
        // workspace_missing_host_errors -- but with `repo_root = None`, the
        // on-disk existence checks are skipped.
        let cfg = parse(
            r#"
[workspace]
host-path = "does/not/exist"

[images.coding]
dockerfile = "does/not/exist/Dockerfile"
context    = "does/not/exist"
"#,
        );
        cfg.validate(None)
            .expect("structural-only validate ignores disk paths");
    }

    #[test]
    fn workspace_missing_host_errors() {
        let tmp = tempdir().unwrap();
        let cfg = parse(
            r#"
[workspace]
host-path = "missing-src"
"#,
        );
        let err = expect_validation_err(&cfg, Some(tmp.path()));
        match err {
            ConfigValidationError::WorkspaceHostMissing { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("missing-src"));
            }
            other => panic!("expected WorkspaceHostMissing, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_file_host_errors() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("src.txt"), "not a directory").unwrap();
        let cfg = parse(
            r#"
[workspace]
host-path = "src.txt"
"#,
        );
        let err = expect_validation_err(&cfg, Some(tmp.path()));
        match err {
            ConfigValidationError::WorkspaceHostNotDirectory { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("src.txt"));
            }
            other => panic!("expected WorkspaceHostNotDirectory, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_mount_missing_host_errors() {
        let tmp = tempdir().unwrap();
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "missing-docs"
container-path = "/resources/docs"
"#,
        );
        let err = expect_validation_err(&cfg, Some(tmp.path()));
        match err {
            ConfigValidationError::WorkspaceMountHostMissing { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("missing-docs"));
            }
            other => panic!("expected WorkspaceMountHostMissing, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_mount_file_host_errors() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("docs.txt"), "not a directory").unwrap();
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "docs.txt"
container-path = "/resources/docs"
"#,
        );
        let err = expect_validation_err(&cfg, Some(tmp.path()));
        match err {
            ConfigValidationError::WorkspaceMountHostNotDirectory { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("docs.txt"));
            }
            other => panic!("expected WorkspaceMountHostNotDirectory, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_mount_container_path_must_be_absolute() {
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "docs"
container-path = "resources/docs"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::WorkspaceMountContainerNotAbsolute { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("resources/docs"));
            }
            other => panic!("expected WorkspaceMountContainerNotAbsolute, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_mount_container_path_must_not_be_root() {
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "docs"
container-path = "/"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(
                err,
                ConfigValidationError::WorkspaceMountContainerRoot { .. }
            ),
            "expected WorkspaceMountContainerRoot, got: {err:?}",
        );
    }

    /// The primary `container-path` is held to the extra mounts' shape rule.
    /// Unchecked, a relative one loaded and reached podman, which refused it
    /// only after the image was built (#341). No repo root: the rule is
    /// structural, so `validate(None)` applies it too.
    #[test]
    fn workspace_container_path_must_be_absolute() {
        let cfg = parse(
            r#"
[workspace]
container-path = "workspace"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::WorkspaceContainerNotAbsolute { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("workspace"));
            }
            other => panic!("expected WorkspaceContainerNotAbsolute, got: {other:?}"),
        }
    }

    /// Podman takes `/`, and the workspace then covers the image's whole root
    /// filesystem.
    #[test]
    fn workspace_container_path_must_not_be_root() {
        let cfg = parse(
            r#"
[workspace]
container-path = "/"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::WorkspaceContainerRoot { .. }),
            "expected WorkspaceContainerRoot, got: {err:?}",
        );
    }

    /// `..` folds before podman compares destinations, so these are `/`.
    #[test]
    fn workspace_container_path_folding_to_root_errors() {
        for path in ["/..", "/workspace/..", "/a/../.."] {
            let cfg = parse(&format!("[workspace]\ncontainer-path = \"{path}\"\n"));
            let err = expect_validation_err(&cfg, None);
            assert!(
                matches!(err, ConfigValidationError::WorkspaceContainerRoot { .. }),
                "{path}: expected WorkspaceContainerRoot, got: {err:?}",
            );
        }
        let cfg = parse("[workspace]\ncontainer-path = \"/workspace/../src\"\n");
        cfg.validate(None).expect("folds to /src");
    }

    #[test]
    fn workspace_mount_dotdot_folds_onto_primary_workspace() {
        let cfg = parse(
            r#"
[workspace]
container-path = "/workspace"

[[workspace.mounts]]
host-path      = "docs"
container-path = "/workspace/../workspace"
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::WorkspaceMountContainerDuplicate { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/workspace/../workspace"));
            }
            other => panic!("expected WorkspaceMountContainerDuplicate, got: {other:?}"),
        }
    }

    #[test]
    fn primary_workspace_dotdot_folds_onto_mount() {
        let cfg = parse(
            r#"
[workspace]
container-path = "/workspace/../workspace"

[[workspace.mounts]]
host-path      = "docs"
container-path = "/workspace"
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::WorkspaceMountContainerDuplicate { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/workspace"));
            }
            other => panic!("expected WorkspaceMountContainerDuplicate, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_mount_dotdot_folding_to_root_errors() {
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "docs"
container-path = "/a/.."
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(
                err,
                ConfigValidationError::WorkspaceMountContainerRoot { .. }
            ),
            "expected WorkspaceMountContainerRoot, got: {err:?}",
        );
    }

    #[test]
    fn workspace_mount_dotdot_that_collides_with_nothing_validates() {
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "docs"
container-path = "/resources/../res"
"#,
        );
        cfg.validate(None).expect("folds to /res");
    }

    /// podman renders a bind mount as `<host>:<container>:<options>`, so a
    /// `:` in either half makes a fourth field it refuses at launch, after the
    /// image is acquired and naming neither the key nor the file (#365). Both
    /// halves are structural rules: no repo root is needed to see the shape.
    #[test]
    fn workspace_mount_container_path_with_colon_errors() {
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "docs"
container-path = "/resources/a:b"
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::WorkspaceMountContainerFieldSeparator { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/resources/a:b"));
            }
            other => panic!("expected WorkspaceMountContainerFieldSeparator, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_mount_host_path_with_colon_errors() {
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "/host/a:b"
container-path = "/resources/docs"
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::WorkspaceMountHostFieldSeparator { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/host/a:b"));
            }
            other => panic!("expected WorkspaceMountHostFieldSeparator, got: {other:?}"),
        }
    }

    /// The mount is refused for its shape before the host half is looked for
    /// on disk: `/host/a:b` does not exist either, and the missing-host error
    /// would send the reader after the wrong thing.
    #[test]
    fn workspace_mount_colon_is_reported_before_host_existence() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "/host/a:b"
container-path = "/resources/docs"
"#,
        );
        match expect_validation_err(&cfg, Some(tmp.path())) {
            ConfigValidationError::WorkspaceMountHostFieldSeparator { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/host/a:b"));
            }
            other => panic!("expected WorkspaceMountHostFieldSeparator, got: {other:?}"),
        }
    }

    /// The rule is about what the config *spelled*. A clean relative
    /// `host-path` that merely resolves through a directory with a `:` in its
    /// name still validates: whether that matters depends on whether the
    /// launch mounts anything, which the config layer cannot know, so the
    /// CLI asks instead (`refuse_mount_field_separators`). Pinned here so the
    /// check is not quietly moved back and `outrig mcp --attach` broken from
    /// such a directory a second time (#365).
    #[test]
    fn workspace_mount_host_path_resolving_through_a_colon_validates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("a:b");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        // The primary workspace is given a clean absolute path of its own, so
        // this pins the mount's rule and not the workspace's.
        let clean = tmp.path().join("clean");
        std::fs::create_dir_all(&clean).unwrap();
        let cfg = parse(&format!(
            r#"
[workspace]
host-path = "{}"

[[workspace.mounts]]
host-path      = "docs"
container-path = "/resources/docs"
"#,
            clean.display()
        ));
        cfg.validate(Some(&root))
            .expect("the entry spelled no colon; what it resolves through is the CLI's question");
    }

    /// The primary workspace is rendered by the same `-v` builder as the extra
    /// mounts, so both of its paths are held to the same rule.
    #[test]
    fn workspace_container_path_with_colon_errors() {
        let cfg = parse(
            r#"
[workspace]
container-path = "/work:space"
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::WorkspaceContainerFieldSeparator { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/work:space"));
            }
            other => panic!("expected WorkspaceContainerFieldSeparator, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_host_path_with_colon_errors() {
        let cfg = parse(
            r#"
[workspace]
host-path = "/host/a:b"
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::WorkspaceHostFieldSeparator { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/host/a:b"));
            }
            other => panic!("expected WorkspaceHostFieldSeparator, got: {other:?}"),
        }
    }

    /// An undeclared `host-path` is the repo root -- outrig's own pick, the
    /// current directory when no config was found -- so a `:` in it is a fact
    /// about where the user is standing and not about any config. It stays
    /// valid here; the CLI refuses it for a launch that mounts, and lets
    /// `outrig mcp --attach`, which serializes no `-v`, proceed (#365).
    #[test]
    fn workspace_host_path_resolving_through_a_colon_validates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("a:b");
        std::fs::create_dir_all(&root).unwrap();
        let cfg = parse("[workspace]\ncontainer-path = \"/workspace\"\n");
        cfg.validate(Some(&root))
            .expect("no config spelled a colon; the repo root's name is not a config error");
    }

    /// The rule is about `:` and nothing else: every other punctuation mark a
    /// path may carry still validates.
    #[test]
    fn workspace_mount_without_a_colon_validates() {
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "docs"
container-path = "/resources/a-b.c_d"
"#,
        );
        cfg.validate(None).expect("no colon, no rule broken");
    }

    #[test]
    fn workspace_mount_duplicate_container_path_errors() {
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "docs-a"
container-path = "/resources/docs"

[[workspace.mounts]]
host-path      = "docs-b"
container-path = "/resources/docs"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::WorkspaceMountContainerDuplicate { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/resources/docs"));
            }
            other => panic!("expected WorkspaceMountContainerDuplicate, got: {other:?}"),
        }
    }

    #[test]
    fn workspace_mount_cannot_shadow_primary_workspace() {
        let cfg = parse(
            r#"
[workspace]
host-path      = "."
container-path = "/workspace"

[[workspace.mounts]]
host-path      = "docs"
container-path = "/workspace"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::WorkspaceMountContainerDuplicate { path, .. } => {
                assert_eq!(path, std::path::PathBuf::from("/workspace"));
            }
            other => panic!("expected WorkspaceMountContainerDuplicate, got: {other:?}"),
        }
    }

    #[test]
    fn malformed_capability_name_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
cap-drop = ["net_raw"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::CapabilityNameInvalid {
                image,
                field,
                capability,
            } => {
                assert_eq!(image, "coding");
                assert_eq!(field, "cap-drop");
                assert_eq!(capability, "net_raw");
            }
            other => panic!("expected CapabilityNameInvalid, got: {other:?}"),
        }
    }

    /// podman rejects `CAP_CAP_NET_ADMIN`, but outrig strips one `CAP_` before
    /// it hands a name over, which would turn this into `CAP_NET_ADMIN`.
    #[test]
    fn doubled_capability_prefix_errors() {
        for (field, other) in [
            ("cap-add", r#"cap-drop = ["NET_RAW"]"#),
            ("cap-drop", r#"cap-add = ["ALL"]"#),
        ] {
            let cfg = parse(&format!(
                r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
{field} = ["CAP_CAP_NET_ADMIN"]
{other}
"#
            ));
            let err = expect_validation_err(&cfg, None);
            match err {
                ConfigValidationError::CapabilityNameInvalid {
                    image,
                    field: reported,
                    capability,
                } => {
                    assert_eq!(image, "coding");
                    assert_eq!(reported, field);
                    assert_eq!(capability, "CAP_CAP_NET_ADMIN");
                }
                other => panic!("expected CapabilityNameInvalid, got: {other:?}"),
            }
        }
    }

    #[test]
    fn empty_capability_name_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
cap-add = ["CAP_"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::CapabilityNameEmpty { image, field } => {
                assert_eq!(image, "coding");
                assert_eq!(field, "cap-add");
            }
            other => panic!("expected CapabilityNameEmpty, got: {other:?}"),
        }
    }

    #[test]
    fn duplicate_capability_names_error_after_prefix_stripping() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
cap-drop = ["NET_RAW", "CAP_NET_RAW"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::CapabilityNameDuplicate {
                image,
                field,
                capability,
            } => {
                assert_eq!(image, "coding");
                assert_eq!(field, "cap-drop");
                assert_eq!(capability, "NET_RAW");
            }
            other => panic!("expected CapabilityNameDuplicate, got: {other:?}"),
        }
    }

    #[test]
    fn explicit_capability_drop_add_overlap_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
cap-drop = ["MKNOD"]
cap-add  = ["CAP_MKNOD"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::CapabilityDropAddConflict { image, capability } => {
                assert_eq!(image, "coding");
                assert_eq!(capability, "MKNOD");
            }
            other => panic!("expected CapabilityDropAddConflict, got: {other:?}"),
        }
    }

    #[test]
    fn empty_device_path_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
devices = ["   "]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::DevicePathEmpty { image } => {
                assert_eq!(image, "coding");
            }
            other => panic!("expected DevicePathEmpty, got: {other:?}"),
        }
    }

    #[test]
    fn relative_device_path_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
devices = ["dev/fuse"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::DevicePathRelative { image, device } => {
                assert_eq!(image, "coding");
                assert_eq!(device, "dev/fuse");
            }
            other => panic!("expected DevicePathRelative, got: {other:?}"),
        }
    }

    #[test]
    fn colon_form_device_entries_validate() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
devices = [
    "/dev/null:/dev/mynull:r", "/dev/fuse:rw", "/dev/null:/dev/null",
    "/dev/zero:", "/dev/full::rw", "/dev/dri:/dev/dri:", "/dev/dri::",
]
"#,
        );
        cfg.validate(None).expect("colon form validates");
    }

    #[test]
    fn malformed_colon_device_entries_error() {
        for bad in [
            "/dev/null:relative",
            "/dev/null:/dev/x:bogus",
            "/dev/null:/dev/a:r:x",
            "/dev/null:rx",
            "/dev/null:rrw",
            "/dev/null:/dev/x:rrw",
        ] {
            let cfg = parse(&format!(
                r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
devices = ["{bad}"]
"#
            ));
            match expect_validation_err(&cfg, None) {
                ConfigValidationError::DevicePathMalformed { image, device, .. } => {
                    assert_eq!(image, "coding");
                    assert_eq!(device, bad);
                }
                other => panic!("{bad}: expected DevicePathMalformed, got: {other:?}"),
            }
        }
    }

    #[test]
    fn relative_host_with_colon_form_is_still_relative() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
devices = ["dev/null:/dev/x"]
"#,
        );
        assert!(matches!(
            expect_validation_err(&cfg, None),
            ConfigValidationError::DevicePathRelative { .. }
        ));
    }

    #[test]
    fn duplicate_device_path_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
devices = ["/dev/fuse", "/dev/kvm", "/dev/fuse"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::DevicePathDuplicate { image, device } => {
                assert_eq!(image, "coding");
                assert_eq!(device, "/dev/fuse");
            }
            other => panic!("expected DevicePathDuplicate, got: {other:?}"),
        }
    }

    /// Sidecars reuse the whole `[security]` block, so the device rules reach
    /// them too -- and the failure is a `SidecarSecurity`, which names the
    /// sidecar, rather than one of the `image` variants wearing a scope string.
    #[test]
    fn sidecar_device_path_errors_name_the_sidecar_scope() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[sidecars.tools]
image = "mcp-tools"

[sidecars.tools.security]
devices = ["dev/fuse"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        let rendered = err.to_string();
        match err {
            ConfigValidationError::SidecarSecurity {
                sidecar, violation, ..
            } => {
                assert_eq!(sidecar, "tools");
                match violation {
                    SecurityRuleViolation::DevicePathRelative { device, .. } => {
                        assert_eq!(device, "dev/fuse");
                    }
                    other => panic!("expected DevicePathRelative, got: {other:?}"),
                }
            }
            other => panic!("expected SidecarSecurity, got: {other:?}"),
        }
        // The point of the variant: it opens with the sidecar, where the image
        // variants it used to borrow read `image "sidecars.tools"`.
        assert_eq!(
            rendered,
            "sidecar \"tools\": `devices` entry \"dev/fuse\" must be an absolute path"
        );
    }

    #[test]
    fn empty_unmask_path_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = ["   "]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::UnmaskPathEmpty { image } => {
                assert_eq!(image, "coding");
            }
            other => panic!("expected UnmaskPathEmpty, got: {other:?}"),
        }
    }

    #[test]
    fn relative_unmask_path_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = ["proc/acpi"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::UnmaskPathRelative { image, path } => {
                assert_eq!(image, "coding");
                assert_eq!(path, "proc/acpi");
            }
            other => panic!("expected UnmaskPathRelative, got: {other:?}"),
        }
    }

    /// Podman splits an unmask value on `:`, so a colon-joined list would be
    /// two paths wearing one entry's clothes -- accepted by the absolute-path
    /// rule, then silently expanded at launch.
    #[test]
    fn colon_joined_unmask_path_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = ["/proc/acpi:/proc/scsi"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::UnmaskPathListSeparator { image, path } => {
                assert_eq!(image, "coding");
                assert_eq!(path, "/proc/acpi:/proc/scsi");
            }
            other => panic!("expected UnmaskPathListSeparator, got: {other:?}"),
        }
    }

    #[test]
    fn duplicate_unmask_path_errors() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = ["/proc/*", "/sys/firmware", "/proc/*"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::UnmaskPathDuplicate { image, path } => {
                assert_eq!(image, "coding");
                assert_eq!(path, "/proc/*");
            }
            other => panic!("expected UnmaskPathDuplicate, got: {other:?}"),
        }
    }

    /// `ALL` is podman's "mask nothing" token rather than a path, so the
    /// absolute-path rule must let it through.
    #[test]
    fn unmask_all_alone_is_accepted() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = ["ALL"]
"#,
        );
        cfg.validate(None).expect("`ALL` is not a relative path");
        assert_eq!(cfg.images["coding"].security().unmask, ["ALL"]);
    }

    /// Measured against podman 5.7: lowercase `all` still clears the *masked*
    /// paths, so `/proc/acpi` appears unmasked, but it does not clear the
    /// read-only ones -- `/sys/fs/cgroup` stays read-only. A config that looks
    /// like a full unmask and is not one is worth an error rather than a
    /// silent half-measure.
    #[test]
    fn lowercase_unmask_all_errors() {
        for value in ["all", "All", "aLL"] {
            let cfg = parse(&format!(
                r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = ["{value}"]
"#,
            ));
            match expect_validation_err(&cfg, None) {
                ConfigValidationError::UnmaskAllNotCanonical { image, path } => {
                    assert_eq!(image, "coding");
                    assert_eq!(path, value);
                }
                other => panic!("expected UnmaskAllNotCanonical for {value:?}, got: {other:?}"),
            }
        }
    }

    /// Same measurement, the other half: podman lifts the read-only paths only
    /// when `ALL` is the *first* value, so `["/proc/*", "ALL"]` is another
    /// silent half-unmask. Rejecting rather than reordering keeps outrig from
    /// rewriting a caller's list behind their back, and every entry beside
    /// `ALL` is redundant anyway.
    #[test]
    fn unmask_all_beside_other_entries_errors() {
        for list in [r#"["/proc/*", "ALL"]"#, r#"["ALL", "/proc/*"]"#] {
            let cfg = parse(&format!(
                r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = {list}
"#,
            ));
            match expect_validation_err(&cfg, None) {
                ConfigValidationError::UnmaskAllNotAlone { image } => assert_eq!(image, "coding"),
                other => panic!("expected UnmaskAllNotAlone for {list}, got: {other:?}"),
            }
        }
    }

    /// Measured against podman 5.7: `unmask=/proc/[` logs `syntax error in
    /// pattern`, creates the container anyway, and leaves `/proc/acpi` masked.
    /// The request is dropped in a log line, so the failure only surfaces later
    /// as something that looks unrelated.
    #[test]
    fn malformed_unmask_glob_errors() {
        for value in ["/proc/[", "/proc/[abc", "/proc/[]", "/proc/x\\"] {
            let cfg = parse(&format!(
                r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = ["{}"]
"#,
                value.escape_default(),
            ));
            match expect_validation_err(&cfg, None) {
                ConfigValidationError::UnmaskPathBadGlob { image, path, .. } => {
                    assert_eq!(image, "coding");
                    assert_eq!(path, value);
                }
                other => panic!("expected UnmaskPathBadGlob for {value:?}, got: {other:?}"),
            }
        }
    }

    /// The globs that motivate the key must survive the syntax check.
    #[test]
    fn well_formed_unmask_globs_are_accepted() {
        for value in ["/proc/*", "/proc/a[cd]pi", "/proc/?cpi", "/proc/[^x]cpi"] {
            let cfg = parse(&format!(
                r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
unmask = ["{value}"]
"#,
            ));
            cfg.validate(None)
                .unwrap_or_else(|e| panic!("{value:?} should be a valid glob, got: {e:?}"));
        }
    }

    /// Sidecars reuse the whole `[security]` block, so the unmask rules reach
    /// them too -- and the failure names the sidecar, not an image.
    #[test]
    fn sidecar_unmask_path_errors_name_the_sidecar_scope() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[sidecars.tools]
image = "mcp-tools"

[sidecars.tools.security]
unmask = ["proc/acpi"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        let rendered = err.to_string();
        match err {
            ConfigValidationError::SidecarSecurity {
                sidecar, violation, ..
            } => {
                assert_eq!(sidecar, "tools");
                match violation {
                    SecurityRuleViolation::UnmaskPathRelative { path, .. } => {
                        assert_eq!(path, "proc/acpi");
                    }
                    other => panic!("expected UnmaskPathRelative, got: {other:?}"),
                }
            }
            other => panic!("expected SidecarSecurity, got: {other:?}"),
        }
        assert_eq!(
            rendered,
            "sidecar \"tools\": `unmask` entry \"proc/acpi\" must be an absolute path or `ALL`"
        );
    }

    #[test]
    fn top_level_tool_call_max_zero_errors() {
        let cfg = parse(
            r#"
tool-call-max = 0
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::ToolCallMaxOutOfRange { path, value, max } => {
                assert_eq!(path, "top-level tool-call-max");
                assert_eq!(value, 0);
                assert_eq!(max, 2000);
            }
            other => panic!("expected ToolCallMaxOutOfRange, got: {other:?}"),
        }
    }

    #[test]
    fn agent_tool_call_max_too_large_errors() {
        let cfg = parse(
            r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[agents.coding]
tool-call-max = 5000
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::ToolCallMaxOutOfRange { path, value, max } => {
                assert_eq!(path, "agents.coding.tool-call-max");
                assert_eq!(value, 5000);
                assert_eq!(max, 2000);
            }
            other => panic!("expected ToolCallMaxOutOfRange, got: {other:?}"),
        }
    }

    #[test]
    fn top_level_subagent_depth_max_zero_errors() {
        let cfg = parse(
            r#"
subagent-depth-max = 0
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SubagentDepthMaxOutOfRange { path, value, max } => {
                assert_eq!(path, "top-level subagent-depth-max");
                assert_eq!(value, 0);
                assert_eq!(max, 16);
            }
            other => panic!("expected SubagentDepthMaxOutOfRange, got: {other:?}"),
        }
    }

    #[test]
    fn agent_subagent_depth_max_too_large_errors() {
        let cfg = parse(
            r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[agents.coding]
subagent-depth-max = 99
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SubagentDepthMaxOutOfRange { path, value, max } => {
                assert_eq!(path, "agents.coding.subagent-depth-max");
                assert_eq!(value, 99);
                assert_eq!(max, 16);
            }
            other => panic!("expected SubagentDepthMaxOutOfRange, got: {other:?}"),
        }
    }

    #[test]
    fn subagent_depth_max_repo_overrides_global() {
        let global = parse(
            r#"
subagent-depth-max = 2
"#,
        );
        let repo = parse(
            r#"
subagent-depth-max = 4
"#,
        );
        let merged = merge(global, repo);
        assert_eq!(merged.subagent_depth_max, Some(4));
    }

    #[test]
    fn top_level_subagent_width_max_zero_errors() {
        let cfg = parse(
            r#"
subagent-width-max = 0
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SubagentWidthMaxOutOfRange { path, value, max } => {
                assert_eq!(path, "top-level subagent-width-max");
                assert_eq!(value, 0);
                assert_eq!(max, 16);
            }
            other => panic!("expected SubagentWidthMaxOutOfRange, got: {other:?}"),
        }
    }

    #[test]
    fn agent_subagent_width_max_too_large_errors() {
        let cfg = parse(
            r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[agents.coding]
subagent-width-max = 99
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SubagentWidthMaxOutOfRange { path, value, max } => {
                assert_eq!(path, "agents.coding.subagent-width-max");
                assert_eq!(value, 99);
                assert_eq!(max, 16);
            }
            other => panic!("expected SubagentWidthMaxOutOfRange, got: {other:?}"),
        }
    }

    #[test]
    fn subagent_width_max_repo_overrides_global() {
        let global = parse(
            r#"
subagent-width-max = 2
"#,
        );
        let repo = parse(
            r#"
subagent-width-max = 4
"#,
        );
        let merged = merge(global, repo);
        assert_eq!(merged.subagent_width_max, Some(4));
    }

    /// `children-max`, `model-concurrency-max` and `requests-max` are each
    /// refused below 1 and past their ceilings, at the top level and in an
    /// agent's block alike, and the error names the key and the range.
    #[test]
    fn child_limits_out_of_range_are_refused_naming_key_and_range() {
        for (key, ceiling) in [
            ("children-max", 1024u64),
            ("model-concurrency-max", 128),
            ("requests-max", 4096),
        ] {
            for value in [0, ceiling + 1] {
                for (top, agent, path) in [
                    (true, false, format!("top-level {key}")),
                    (false, true, format!("agents.coding.{key}")),
                ] {
                    let line = format!("{key} = {value}\n");
                    let cfg = parse(&format!(
                        "default-model = \"fast\"\n{}{PROVIDER_AND_FAST_MODEL}\n\
                         [agents.coding]\n{}",
                        if top { line.as_str() } else { "" },
                        if agent { line.as_str() } else { "" },
                    ));
                    let err = expect_validation_err(&cfg, None);
                    assert_eq!(
                        err.to_string(),
                        format!("{path} must be between 1 and {ceiling}; got {value}")
                    );
                    match err {
                        ConfigValidationError::LimitOutOfRange {
                            path: got,
                            value: v,
                            min,
                            max,
                            ..
                        } => {
                            assert_eq!((got, v, min, max), (path, value, 1, Some(ceiling)));
                        }
                        other => panic!("expected LimitOutOfRange, got: {other:?}"),
                    }
                }
            }
            for value in [1, ceiling] {
                let cfg = parse(&format!("{key} = {value}\n"));
                cfg.validate(None)
                    .unwrap_or_else(|e| panic!("{key} = {value} is in range: {e}"));
            }
        }
    }

    /// `token-budget` has no ceiling, and no meaning at 0.
    #[test]
    fn a_token_budget_of_zero_is_refused() {
        for (top, agent, path) in [
            ("token-budget = 0\n", "", "top-level token-budget"),
            ("", "token-budget = 0\n", "agents.coding.token-budget"),
        ] {
            let cfg = parse(&format!(
                "default-model = \"fast\"\n{top}{PROVIDER_AND_FAST_MODEL}\n[agents.coding]\n{agent}"
            ));
            let err = expect_validation_err(&cfg, None);
            assert_eq!(err.to_string(), format!("{path} must be at least 1; got 0"));
        }
        parse("token-budget = 18446744073709551615\n")
            .validate(None)
            .expect("no ceiling");
    }

    /// A model-request limit, or a warning, of 0 bounds nothing, and is refused naming the key.
    #[test]
    fn a_model_request_limit_or_warning_of_zero_is_refused() {
        for (top, agent, path) in [
            (
                "model-request-limit = 0\n",
                "",
                "top-level model-request-limit",
            ),
            (
                "",
                "model-request-limit = 0\n",
                "agents.coding.model-request-limit",
            ),
            (
                "model-request-warnings = [5, 0]\n",
                "",
                "top-level model-request-warnings[1]",
            ),
            (
                "",
                "model-request-warnings = [0]\n",
                "agents.coding.model-request-warnings[0]",
            ),
        ] {
            let cfg = parse(&format!(
                "default-model = \"fast\"\n{top}{PROVIDER_AND_FAST_MODEL}\n[agents.coding]\n{agent}"
            ));
            let err = expect_validation_err(&cfg, None);
            assert_eq!(err.to_string(), format!("{path} must be at least 1; got 0"));
        }
        parse("model-request-limit = 1\nmodel-request-warnings = [1]\n")
            .validate(None)
            .expect("1 is a limit, and a warning");
    }

    #[test]
    fn child_limits_repo_override_global() {
        let global = parse(
            r#"
children-max = 2
model-concurrency-max = 2
requests-max = 2
token-budget = 2
"#,
        );
        let repo = parse(
            r#"
children-max = 4
model-concurrency-max = 4
requests-max = 4
token-budget = 4
"#,
        );
        let merged = merge(global.clone(), repo);
        assert_eq!(
            (
                merged.children_max,
                merged.model_concurrency_max,
                merged.requests_max,
                merged.token_budget
            ),
            (Some(4), Some(4), Some(4), Some(4))
        );
        let merged = merge(global, Config::default());
        assert_eq!(
            (
                merged.children_max,
                merged.model_concurrency_max,
                merged.requests_max,
                merged.token_budget
            ),
            (Some(2), Some(2), Some(2), Some(2)),
            "a silent repo inherits"
        );
    }

    #[test]
    fn top_level_retry_budget_secs_too_large_errors() {
        let cfg = parse(
            r#"
retry-budget-secs = 7200
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::RetryBudgetSecsTooLarge { path, value, max } => {
                assert_eq!(path, "top-level retry-budget-secs");
                assert_eq!(value, 7200);
                assert_eq!(max, 3600);
            }
            other => panic!("expected RetryBudgetSecsTooLarge, got: {other:?}"),
        }
    }

    #[test]
    fn provider_retry_budget_secs_too_large_errors() {
        let cfg = parse(
            r#"
default-model = "fast"

[providers.openai]
style             = "chat-completions"
base-url          = "https://api.openai.com/v1"
api-key           = "${OPENAI_API_KEY}"
retry-budget-secs = 99999

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::RetryBudgetSecsTooLarge { path, value, max } => {
                assert_eq!(path, "providers.openai.retry-budget-secs");
                assert_eq!(value, 99999);
                assert_eq!(max, 3600);
            }
            other => panic!("expected RetryBudgetSecsTooLarge, got: {other:?}"),
        }
    }

    /// Zero is a value, not an omission: it turns retries off. The ceiling is
    /// one-sided precisely so this stays legal.
    #[test]
    fn zero_retry_budget_secs_is_accepted() {
        let cfg = parse(
            r#"
default-model = "fast"
retry-budget-secs = 0

[providers.openai]
style             = "chat-completions"
base-url          = "https://api.openai.com/v1"
api-key           = "${OPENAI_API_KEY}"
retry-budget-secs = 0

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
"#,
        );
        cfg.validate(None)
            .expect("0 disables retries; it is not a range error");
        assert_eq!(cfg.retry_budget_secs, Some(0));
    }

    /// The per-provider path, on both remote styles: the message names the
    /// provider so a multi-provider config says which row to edit.
    #[test]
    fn provider_request_timeout_secs_too_large_errors() {
        for style in ["openai", "anthropic"] {
            let cfg = parse(&format!(
                r#"
default-model = "fast"

[providers.remote]
style                = "{style}"
base-url             = "https://api.example.com"
api-key              = "${{REMOTE_API_KEY}}"
request-timeout-secs = 86400

[models.fast]
provider   = "remote"
identifier = "some-model"
"#
            ));
            let err = expect_validation_err(&cfg, None);
            match err {
                ConfigValidationError::RequestTimeoutSecsTooLarge { path, value, max } => {
                    assert_eq!(path, "providers.remote.request-timeout-secs");
                    assert_eq!(value, 86400);
                    assert_eq!(max, 3600);
                }
                other => panic!("expected RequestTimeoutSecsTooLarge for {style}, got: {other:?}"),
            }
        }
    }

    /// `0` parses and would then fail every request before it could be
    /// answered -- `Duration::ZERO` is an immediate timeout in reqwest, not a
    /// disabled one. The message has to say so, since the sibling key's `0`
    /// means "off" and the reader is entitled to expect the same here.
    #[test]
    fn provider_request_timeout_secs_zero_errors() {
        let cfg = parse(
            r#"
default-model = "fast"

[providers.openai]
style                = "chat-completions"
base-url             = "https://api.openai.com/v1"
api-key              = "${OPENAI_API_KEY}"
request-timeout-secs = 0

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        let rendered = err.to_string();
        match err {
            ConfigValidationError::RequestTimeoutSecsZero { path, max } => {
                assert_eq!(path, "providers.openai.request-timeout-secs");
                assert_eq!(max, 3600);
                assert!(
                    rendered.contains("immediate timeout"),
                    "message should say what 0 would do, got: {rendered}"
                );
                assert!(
                    rendered.contains("between 1 and 3600"),
                    "message should state the legal range, got: {rendered}"
                );
            }
            other => panic!("expected RequestTimeoutSecsZero, got: {other:?}"),
        }
    }

    /// #259: a zero output ceiling leaves no room to answer, so it is refused
    /// at load on a model and on an agent, naming the key; 1 is accepted.
    #[test]
    fn max_tokens_zero_errors_on_a_model_and_an_agent() {
        let fixture = |model: &str, agent: &str| {
            parse(&format!(
                r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${{OPENAI_API_KEY}}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
{model}

[agents.coder]
{agent}
"#
            ))
        };
        for (model, agent, expected) in [
            ("max-tokens = 0", "", "models.fast.max-tokens"),
            ("", "max-tokens = 0", "agents.coder.max-tokens"),
        ] {
            let err = expect_validation_err(&fixture(model, agent), None);
            let rendered = err.to_string();
            match err {
                ConfigValidationError::MaxTokensZero { path } => {
                    assert_eq!(path, expected);
                    assert!(
                        rendered.contains("leave the key unset"),
                        "message should say what to do instead, got: {rendered}"
                    );
                }
                other => panic!("expected MaxTokensZero, got: {other:?}"),
            }
        }
        fixture("max-tokens = 1", "max-tokens = 1")
            .validate(None)
            .expect("1 is a legal output ceiling");
    }

    /// The bound is inclusive at both ends: exactly the ceiling, and the
    /// smallest legal value, both validate.
    #[test]
    fn provider_request_timeout_secs_bounds_are_inclusive() {
        for secs in [1, 3600] {
            let cfg = parse(&format!(
                r#"
default-model = "fast"

[providers.openai]
style                = "chat-completions"
base-url             = "https://api.openai.com/v1"
api-key              = "${{OPENAI_API_KEY}}"
request-timeout-secs = {secs}

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
"#
            ));
            cfg.validate(None)
                .unwrap_or_else(|e| panic!("{secs}s is inside the bound, got: {e:?}"));
        }
    }

    /// A config whose one provider, of `style`, sends to `base_url`.
    fn with_base_url(style: &str, base_url: &str) -> Config {
        parse(&format!(
            r#"
default-model = "fast"

[providers.remote]
style    = "{style}"
base-url = "{base_url}"
api-key  = "${{REMOTE_API_KEY}}"

[models.fast]
provider   = "remote"
identifier = "some-model"
"#
        ))
    }

    /// A scheme reqwest will not send to loads as a string and then fails
    /// every request, so it is refused at load, on both remote styles. The
    /// message names the key, the scheme, and what would be accepted.
    #[test]
    fn provider_base_url_with_another_scheme_errors() {
        for style in ["openai", "anthropic"] {
            let err =
                expect_validation_err(&with_base_url(style, "htps://127.0.0.1:18081/v1"), None);
            let rendered = err.to_string();
            match err {
                ConfigValidationError::BaseUrlInvalid { path, detail, .. } => {
                    assert_eq!(path, "providers.remote.base-url");
                    assert!(
                        detail.contains(r#""htps""#),
                        "the detail should name the scheme, got: {detail}"
                    );
                    assert!(
                        rendered.contains("http:// or https://"),
                        "the message should say what is accepted, got: {rendered}"
                    );
                }
                other => panic!("expected BaseUrlInvalid for {style}, got: {other:?}"),
            }
        }
    }

    /// No URL at all: a host with no scheme, a scheme with no host, nothing.
    #[test]
    fn provider_base_url_that_is_not_a_url_errors() {
        for base_url in ["api.openai.com/v1", "localhost:11434", "https://", ""] {
            match expect_validation_err(&with_base_url("openai", base_url), None) {
                ConfigValidationError::BaseUrlInvalid { path, .. } => {
                    assert_eq!(path, "providers.remote.base-url");
                }
                other => panic!("expected BaseUrlInvalid for {base_url:?}, got: {other:?}"),
            }
        }
    }

    /// A `base-url` can carry credentials in its userinfo, so the refusal says
    /// what is wrong without quoting the value.
    #[test]
    fn a_refused_provider_base_url_is_not_echoed() {
        let err = expect_validation_err(
            &with_base_url(
                "openai",
                "htps://gateway-user:SECRET-PASS@gateway.example/v1",
            ),
            None,
        );
        let rendered = err.to_string();
        assert!(
            matches!(err, ConfigValidationError::BaseUrlInvalid { .. }),
            "expected BaseUrlInvalid, got: {err:?}"
        );
        for secret in ["SECRET-PASS", "gateway-user"] {
            assert!(
                !rendered.contains(secret),
                "{secret} must not be echoed: {rendered}"
            );
        }
    }

    /// Both schemes pass, in either case -- rig's parser and reqwest's both
    /// match them case-insensitively -- and so does userinfo, which a gateway
    /// may require.
    #[test]
    fn provider_base_url_accepts_http_and_https() {
        for base_url in [
            "http://localhost:11434/v1",
            "https://api.openai.com/v1",
            "HTTPS://API.EXAMPLE.COM/v1",
            "https://gateway-user:secret@gateway.example/v1",
        ] {
            with_base_url("openai", base_url)
                .validate(None)
                .unwrap_or_else(|e| panic!("{base_url:?} is an http(s) URL, got: {e:?}"));
        }
    }

    #[test]
    fn request_timeout_secs_merges_repo_over_global_and_falls_back() {
        let global = parse("request-timeout-secs = 60\n");
        let repo = parse("request-timeout-secs = 900\n");
        assert_eq!(merge(global.clone(), repo).request_timeout_secs, Some(900));
        assert_eq!(merge(global, parse("")).request_timeout_secs, Some(60));
        assert_eq!(merge(parse(""), parse("")).request_timeout_secs, None);
    }

    #[test]
    fn top_level_request_timeout_secs_out_of_range() {
        for (secs, zero) in [(0, true), (REQUEST_TIMEOUT_SECS_CEILING + 1, false)] {
            let cfg = parse(&format!("request-timeout-secs = {secs}\n"));
            let err = expect_validation_err(&cfg, None);
            match err {
                ConfigValidationError::RequestTimeoutSecsZero { path, max } if zero => {
                    assert_eq!(path, "top-level request-timeout-secs");
                    assert_eq!(max, REQUEST_TIMEOUT_SECS_CEILING);
                }
                ConfigValidationError::RequestTimeoutSecsTooLarge { path, value, max } if !zero => {
                    assert_eq!(path, "top-level request-timeout-secs");
                    assert_eq!(value, secs);
                    assert_eq!(max, REQUEST_TIMEOUT_SECS_CEILING);
                }
                other => panic!("unexpected timeout validation error: {other:?}"),
            }
        }
        for secs in [1, REQUEST_TIMEOUT_SECS_CEILING] {
            parse(&format!("request-timeout-secs = {secs}\n"))
                .validate(None)
                .expect("inclusive timeout bound");
        }
    }

    #[test]
    fn retry_budget_secs_repo_overrides_global() {
        let global = parse(
            r#"
retry-budget-secs = 60
"#,
        );
        let repo = parse(
            r#"
retry-budget-secs = 900
"#,
        );
        let merged = merge(global, repo);
        assert_eq!(merged.retry_budget_secs, Some(900));
    }

    #[test]
    fn retry_budget_secs_falls_back_to_global() {
        let global = parse(
            r#"
retry-budget-secs = 60
"#,
        );
        let merged = merge(global, parse(""));
        assert_eq!(merged.retry_budget_secs, Some(60));
    }

    /// `0` is an immediate deadline rather than none, exactly as for
    /// `request-timeout-secs`, and the message says so for the same reason.
    #[test]
    fn top_level_mcp_call_timeout_secs_zero_errors() {
        let cfg = parse("mcp-call-timeout-secs = 0\n");
        let err = expect_validation_err(&cfg, None);
        let rendered = err.to_string();
        match err {
            ConfigValidationError::McpCallTimeoutSecsZero { path, max } => {
                assert_eq!(path, "top-level mcp-call-timeout-secs");
                assert_eq!(max, 3600);
                assert!(rendered.contains("immediate timeout"), "{rendered}");
            }
            other => panic!("expected McpCallTimeoutSecsZero, got: {other:?}"),
        }
    }

    #[test]
    fn top_level_mcp_call_timeout_secs_too_large_errors() {
        let cfg = parse("mcp-call-timeout-secs = 3601\n");
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::McpCallTimeoutSecsTooLarge { path, value, max } => {
                assert_eq!(path, "top-level mcp-call-timeout-secs");
                assert_eq!(value, 3601);
                assert_eq!(max, 3600);
            }
            other => panic!("expected McpCallTimeoutSecsTooLarge, got: {other:?}"),
        }
    }

    #[test]
    fn per_server_call_timeout_secs_out_of_range_names_the_entry() {
        for (secs, zero) in [(0, true), (3601, false)] {
            let cfg = parse(&format!(
                r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

  [images.coding.mcp]
  build = {{ command = ["cargo-mcp"], call-timeout-secs = {secs} }}
"#
            ));
            let path = match expect_validation_err(&cfg, None) {
                ConfigValidationError::McpCallTimeoutSecsZero { path, .. } if zero => path,
                ConfigValidationError::McpCallTimeoutSecsTooLarge { path, value, .. } if !zero => {
                    assert_eq!(value, secs);
                    path
                }
                other => panic!("{secs}: expected an out-of-range call timeout, got: {other:?}"),
            };
            assert_eq!(path, "images.coding.mcp.build.call-timeout-secs");
        }
    }

    #[test]
    fn mcp_call_timeout_secs_bounds_are_inclusive() {
        for secs in [1, 3600] {
            let cfg = parse(&format!(
                r#"
mcp-call-timeout-secs = {secs}

[images.coding]
dockerfile = "D"
context    = "ctx"

  [images.coding.mcp]
  build = {{ command = ["cargo-mcp"], call-timeout-secs = {secs} }}
"#
            ));
            cfg.validate(None)
                .unwrap_or_else(|e| panic!("{secs}s is inside the bound, got: {e:?}"));
        }
    }

    #[test]
    fn mcp_call_timeout_secs_repo_overrides_global() {
        let global = parse("mcp-call-timeout-secs = 60\n");
        let repo = parse("mcp-call-timeout-secs = 1800\n");
        assert_eq!(merge(global, repo).mcp_call_timeout_secs, Some(1800));
    }

    #[test]
    fn mcp_call_timeout_secs_falls_back_to_global() {
        let global = parse("mcp-call-timeout-secs = 60\n");
        assert_eq!(merge(global, parse("")).mcp_call_timeout_secs, Some(60));
    }

    #[test]
    fn top_level_tool_result_max_too_small_errors() {
        let cfg = parse(
            r#"
tool-result-max = 0
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::ToolResultMaxTooSmall { path, value, min } => {
                assert_eq!(path, "top-level tool-result-max");
                assert_eq!(value, 0);
                assert_eq!(min, 1024);
            }
            other => panic!("expected ToolResultMaxTooSmall, got: {other:?}"),
        }
    }

    #[test]
    fn agent_tool_result_max_too_large_errors() {
        let cfg = parse(
            r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[agents.coding]
tool-result-max = 100000000
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::ToolResultMaxTooLarge { path, value, max } => {
                assert_eq!(path, "agents.coding.tool-result-max");
                assert_eq!(value, 100000000);
                assert_eq!(max, 16 * 1024 * 1024);
            }
            other => panic!("expected ToolResultMaxTooLarge, got: {other:?}"),
        }
    }
}

mod config_merge {
    use super::*;

    /// `merge` replaces by name whatever the entry is, as a whole enum value
    /// and never field by field: a repo row shadowing a global provider takes
    /// none of its fields along. A provider never reaches `merge` from a repo
    /// file at all -- `Config::load` refuses one first (see `config_load`), as
    /// every style carries a key; this repo value is built here, unvalidated.
    #[test]
    fn repo_overrides_global_by_name() {
        let global = parse(
            r#"
[providers.openai]
style                = "chat-completions"
base-url             = "https://global.example.com/v1"
api-key              = "${OPENAI_API_KEY}"
request-timeout-secs = 90
"#,
        );
        let repo = parse(
            r#"
[providers.openai]
style    = "chat-completions"
base-url = "https://repo.example.com/v1"
api-key  = "${OPENAI_API_KEY}"
"#,
        );
        let merged = merge(global, repo);
        let LlmProvider::ChatCompletions {
            base_url,
            request_timeout_secs,
            ..
        } = &merged.providers["openai"]
        else {
            panic!("expected ChatCompletions variant after merge");
        };
        assert_eq!(
            base_url, "https://repo.example.com/v1",
            "repo entry should win"
        );
        assert_eq!(
            *request_timeout_secs, None,
            "and take no field of the global one along"
        );
    }

    /// A repo may add providers of its own -- keyless ones -- without
    /// disturbing the global entries.
    #[test]
    fn repo_keeps_global_entries_with_unique_names() {
        let global = parse(
            r#"
[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[providers.anthropic]
style    = "messages"
base-url = "https://api.anthropic.com"
api-key  = "${ANTHROPIC_API_KEY}"
"#,
        );
        let repo = parse(
            r#"
[providers.staging]
style    = "chat-completions"
base-url = "https://staging.example.com/v1"
api-key  = "${STAGING_API_KEY}"
"#,
        );
        let merged = merge(global, repo);
        assert!(merged.providers.contains_key("openai"));
        assert!(merged.providers.contains_key("anthropic"));
        assert!(merged.providers.contains_key("staging"));
    }

    /// `session-root` is global-only, so `merge` takes it from the global side
    /// whatever the repo side carries -- including a hand-built repo value
    /// that never met `validate_as_repo`.
    #[test]
    fn session_root_is_never_read_from_the_repo() {
        let repo = || {
            parse(
                r#"
session-root = "/var/lib/repo/sessions"
"#,
            )
        };

        let merged = merge(Config::default(), repo());
        assert_eq!(merged.session_root, None);

        let global = parse(
            r#"
session-root = "/var/lib/global/sessions"
"#,
        );
        let merged = merge(global, repo());
        assert_eq!(
            merged.session_root.as_deref(),
            Some(Path::new("/var/lib/global/sessions")),
        );
    }

    #[test]
    fn scalar_repo_wins_over_global() {
        let global = parse(
            r#"
default-model = "fast-global"
"#,
        );
        let repo = parse(
            r#"
default-model = "fast-repo"
"#,
        );
        let merged = merge(global, repo);
        assert_eq!(merged.default_model.as_deref(), Some("fast-repo"));
    }

    #[test]
    fn scalar_global_used_when_repo_unset() {
        let global = parse(
            r#"
session-root = "/var/lib/outrig/sessions"
"#,
        );
        let repo = parse("");
        let merged = merge(global, repo);
        assert_eq!(
            merged.session_root.as_deref(),
            Some(Path::new("/var/lib/outrig/sessions")),
        );
    }

    #[test]
    fn tool_call_max_repo_overrides_global() {
        let global = parse(
            r#"
tool-call-max = 100
"#,
        );
        let repo = parse(
            r#"
tool-call-max = 300
"#,
        );
        let merged = merge(global, repo);
        assert_eq!(merged.tool_call_max, Some(300));
    }

    #[test]
    fn tool_call_max_global_used_when_repo_unset() {
        let global = parse(
            r#"
tool-call-max = 100
"#,
        );
        let repo = parse("");
        let merged = merge(global, repo);
        assert_eq!(merged.tool_call_max, Some(100));
    }

    #[test]
    fn tool_result_max_repo_overrides_global() {
        let global = parse(
            r#"
tool-result-max = 262144
"#,
        );
        let repo = parse(
            r#"
tool-result-max = 524288
"#,
        );
        let merged = merge(global, repo);
        assert_eq!(merged.tool_result_max, Some(524288));
    }

    #[test]
    fn tool_result_max_global_used_when_repo_unset() {
        let global = parse(
            r#"
tool-result-max = 262144
"#,
        );
        let repo = parse("");
        let merged = merge(global, repo);
        assert_eq!(merged.tool_result_max, Some(262144));
    }

    #[test]
    fn workspace_global_primary_fields_are_used_when_repo_is_silent() {
        let global = parse(
            r#"
[workspace]
host-path      = "global-workspace"
container-path = "/src"
"#,
        );
        let repo = parse("");

        let merged = merge(global, repo);
        assert_eq!(merged.workspace.host_path(), Path::new("global-workspace"));
        assert_eq!(merged.workspace.container_path(), Path::new("/src"));
    }

    #[test]
    fn workspace_primary_fields_merge_per_key_with_repo_precedence() {
        let global = parse(
            r#"
[workspace]
host-path      = "global-workspace"
container-path = "/global"
"#,
        );
        let repo = parse(
            r#"
[workspace]
container-path = "/repo"
"#,
        );

        let merged = merge(global, repo);
        assert_eq!(merged.workspace.host_path(), Path::new("global-workspace"));
        assert_eq!(merged.workspace.container_path(), Path::new("/repo"));
    }

    #[test]
    fn workspace_explicit_repo_defaults_still_override_global() {
        let global = parse(
            r#"
[workspace]
host-path      = "/global"
container-path = "/global"
"#,
        );
        let repo = parse(
            r#"
[workspace]
host-path      = "."
container-path = "/workspace"
"#,
        );

        // The repo's values happen to equal the built-in defaults, which is
        // exactly the case a `PathBuf` field could not express: `Some` here is
        // the whole point, since `None` would inherit `/global` instead.
        let merged = merge(global, repo);
        assert_eq!(merged.workspace.declared_host_path(), Some(Path::new(".")));
        assert_eq!(
            merged.workspace.declared_container_path(),
            Some(Path::new("/workspace")),
        );
    }

    #[test]
    fn workspace_mounts_concatenate_global_then_repo() {
        let global = parse(
            r#"
[workspace]
host-path      = "/ignored/global/workspace"
container-path = "/ignored-global"

[[workspace.mounts]]
host-path      = "/global/docs"
container-path = "/resources/global-docs"
"#,
        );
        let repo = parse(
            r#"
[workspace]
host-path      = "."
container-path = "/workspace"

[[workspace.mounts]]
host-path      = "repo-cache"
container-path = "/resources/repo-cache"
access         = "read-write"
"#,
        );

        let merged = merge(global, repo);
        assert_eq!(merged.workspace.host_path(), Path::new("."));
        assert_eq!(merged.workspace.container_path(), Path::new("/workspace"));
        assert_eq!(merged.workspace.mounts.len(), 2);
        assert_eq!(
            merged.workspace.mounts[0].declared_container_path(),
            Some(Path::new("/resources/global-docs")),
        );
        assert_eq!(merged.workspace.mounts[0].access(), MountAccess::ReadOnly);
        assert_eq!(
            merged.workspace.mounts[1].declared_container_path(),
            Some(Path::new("/resources/repo-cache")),
        );
        assert_eq!(merged.workspace.mounts[1].access(), MountAccess::ReadWrite);
    }

    /// The behavior the declaration state exists to protect: a repo that says
    /// nothing inherits the whole global block. A fix that always applied the
    /// repo value would fail here.
    #[test]
    fn absent_repo_network_keeps_global_during_merge() {
        let global = parse(
            r#"
[network]
mode = "filter"
allow = ["github.com:443"]
"#,
        );
        let global_policy = global.network.policy();

        let merged = merge(global, parse(""));
        assert_eq!(merged.network.mode(), NetworkMode::Filter);
        assert_eq!(merged.network.policy(), global_policy);
    }

    /// The mode is the repo's to choose; the policy is not. Whichever mode a
    /// repo picks -- including `default`, the only way it turns interception
    /// off -- it gets *exactly* the operator's rules.
    #[test]
    fn repo_mode_wins_and_the_global_policy_survives_intact() {
        for (declared, expected) in [
            ("default", NetworkMode::Default),
            ("audit", NetworkMode::Audit),
            ("filter", NetworkMode::Filter),
        ] {
            let global = parse(
                r#"
[network]
mode = "audit"
default = "allow"
allow = ["github.com:443"]
deny = ["*:22"]
"#,
            );
            let global_policy = global.network.policy();
            let repo = parse(&format!("[network]\nmode = \"{declared}\"\n"));

            let merged = merge(global, repo);
            assert_eq!(merged.network.mode(), expected, "mode = {declared:?}");
            assert_eq!(
                merged.network.policy(),
                global_policy,
                "mode = {declared:?} must not disturb the policy",
            );
        }
    }

    /// A repo `Config` built the way an embedder builds one -- `default()`
    /// plus the public setter -- must merge like one parsed from a file. The
    /// declaration used to be a `#[serde(skip)]` bit only the file loader
    /// could set, so this case silently lost its mode.
    #[test]
    fn programmatic_repo_network_mode_survives_merge() {
        let global = parse(
            r#"
[network]
mode = "default"
"#,
        );
        let mut repo = Config::default();
        repo.network.set_mode(NetworkMode::Audit);

        let merged = merge(global, repo);
        assert_eq!(merged.network.mode(), NetworkMode::Audit);
    }

    /// `Config` is `Deserialize`, so `toml::from_str` is a public construction
    /// path that never goes through `Config::load_from_str`. It has to reach
    /// the same merge outcome.
    #[test]
    fn bare_serde_repo_network_mode_survives_merge() {
        let global: Config = toml::from_str(
            r#"
[network]
mode = "default"
"#,
        )
        .expect("global parses");
        let repo: Config = toml::from_str(
            r#"
[network]
mode = "audit"
"#,
        )
        .expect("repo parses");

        let merged = merge(global, repo);
        assert_eq!(merged.network.mode(), NetworkMode::Audit);
    }

    /// A `[network]` table declaring no `mode` declares no mode. It used to
    /// count as a declaration and reset the merged mode to `default` -- the
    /// least restrictive one -- so a repo file containing nothing but the
    /// table header disabled a global filter.
    #[test]
    fn bare_repo_network_table_does_not_downgrade_global_mode() {
        let global = parse(
            r#"
[network]
mode = "filter"
allow = ["github.com:443"]
"#,
        );
        let repo = parse("[network]\n");

        let merged = merge(global, repo);
        assert_eq!(merged.network.mode(), NetworkMode::Filter);
    }

    /// `[events].mode` is the global config's when it declares one, so a cloned
    /// project can neither turn the user's recording of their own session on
    /// nor off; a repo's applies only when the global config is silent -- or
    /// writes only the table header -- and with neither it is off.
    #[test]
    fn the_global_events_mode_stands_and_silence_inherits() {
        let record = || parse("[events]\nmode = \"record\"\n");
        let off = || parse("[events]\nmode = \"off\"\n");
        assert_eq!(parse("").events.mode(), EventsMode::Off, "off by default");
        assert_eq!(
            merge(record(), off()).events.mode(),
            EventsMode::Record,
            "global record, repo off"
        );
        assert_eq!(
            merge(parse(""), record()).events.mode(),
            EventsMode::Record,
            "global unset, repo record"
        );
        assert_eq!(
            merge(parse("[events]\n"), record()).events.mode(),
            EventsMode::Record,
            "a bare table declares nothing"
        );
        assert_eq!(
            merge(off(), record()).events.mode(),
            EventsMode::Off,
            "global off, repo record"
        );
        assert_eq!(merge(record(), parse("")).events.mode(), EventsMode::Record);

        let mut repo = Config::default();
        repo.events.set_mode(EventsMode::Record);
        assert_eq!(
            merge(parse(""), repo).events.mode(),
            EventsMode::Record,
            "built in code, as an embedder builds one"
        );
    }

    /// `[events]` takes `mode` and nothing else. A key it does not know is set
    /// aside with a warning, as in every lenient table, and a strict parse
    /// still refuses it; a mode it does not know is an error.
    #[test]
    fn events_block_sets_aside_an_unknown_key() {
        let text = "[events]\nmode = \"record\"\nbodies = false\n";
        let cfg = Config::load_from_str(text).expect("an unknown key is a warning");
        let keys: Vec<_> = cfg.warnings().iter().map(|w| w.key()).collect();
        assert_eq!(keys, ["events.bodies"]);
        let err = toml::from_str::<Config>(text)
            .expect_err("a strict parse refuses it")
            .to_string();
        assert!(err.contains("bodies"), "{err}");
        let err = Config::load_from_str("[events]\nmode = \"everything\"\n")
            .expect_err("an unknown mode")
            .to_string();
        assert!(err.contains("record"), "{err}");
    }

    /// `[host] grace-secs` merges as the top-level keys do: a repo's value
    /// wins, a global one stands where the repo is silent, and with neither it
    /// is five seconds.
    #[test]
    fn the_repo_host_grace_wins_and_silence_inherits() {
        let grace = |secs: u64| parse(&format!("[host]\ngrace-secs = {secs}\n"));
        assert_eq!(parse("").host.grace_secs(), DEFAULT_HOST_GRACE_SECS);
        assert_eq!(DEFAULT_HOST_GRACE_SECS, 5);
        assert_eq!(merge(grace(30), grace(2)).host.grace_secs(), 2, "repo wins");
        assert_eq!(
            merge(grace(30), parse("")).host.grace_secs(),
            30,
            "global stands"
        );
        assert_eq!(
            merge(grace(30), parse("[host]\n")).host.grace_secs(),
            30,
            "a bare table declares nothing"
        );
        assert_eq!(
            merge(parse(""), grace(0)).host.grace_secs(),
            0,
            "0 is a value"
        );

        let mut repo = Config::default();
        repo.host.set_grace_secs(9);
        assert_eq!(merge(grace(30), repo).host.grace_secs(), 9, "built in code");
    }

    /// `[host]` sets aside a key it does not know, which a strict parse still
    /// refuses, and refuses a grace past the hour.
    #[test]
    fn host_block_sets_aside_an_unknown_key_and_refuses_an_absurd_grace() {
        let text = "[host]\ngrace = 5\n";
        let cfg = Config::load_from_str(text).expect("an unknown key is a warning");
        let keys: Vec<_> = cfg.warnings().iter().map(|w| w.key()).collect();
        assert_eq!(keys, ["host.grace"]);
        let err = toml::from_str::<Config>(text)
            .expect_err("a strict parse refuses it")
            .to_string();
        assert!(err.contains("grace"), "{err}");

        let cfg = parse(&format!(
            "[host]\ngrace-secs = {}\n",
            HOST_GRACE_SECS_CEILING + 1
        ));
        assert!(matches!(
            expect_validation_err(&cfg, None),
            ConfigValidationError::HostGraceSecsTooLarge {
                value: 3601,
                max: 3600
            }
        ));
        parse(&format!("[host]\ngrace-secs = {HOST_GRACE_SECS_CEILING}\n"))
            .validate(None)
            .expect("the ceiling itself is allowed");
    }

    /// `merge` is public and infallible, so it cannot reject a repo value that
    /// carries policy -- it must be unable to apply one. Built programmatically:
    /// the load-time check never ran on this config.
    #[test]
    fn programmatic_repo_policy_cannot_widen_the_global_one() {
        let global = parse(
            r#"
[network]
mode = "filter"
allow = ["github.com:443"]
"#,
        );
        let global_policy = global.network.policy();

        let mut repo = Config::default();
        repo.network.set_mode(NetworkMode::Filter);
        repo.network.set_policy(
            NetworkPolicy::builder()
                .default_action(NetworkAction::Allow)
                .allow_host("evil.example")
                .build()
                .expect("policy builds"),
        );
        assert!(
            repo.validate_as_repo().is_err(),
            "the repo value really is carrying policy",
        );

        let merged = merge(global, repo);
        assert_eq!(merged.network.policy(), global_policy);
    }

    /// The same injection attempt through `Deserialize`, which reaches neither
    /// `Config::load` nor any check the loader performs.
    #[test]
    fn serde_repo_policy_cannot_widen_the_global_one() {
        let global = parse(
            r#"
[network]
mode = "filter"
allow = ["github.com:443"]
"#,
        );
        let global_policy = global.network.policy();
        let repo: Config = toml::from_str(
            r#"
[network]
mode = "filter"
default = "allow"
allow = ["evil.example:443"]
deny = ["github.com:443"]
"#,
        )
        .expect("repo parses");

        let merged = merge(global, repo);
        assert_eq!(merged.network.mode(), NetworkMode::Filter);
        assert_eq!(merged.network.policy(), global_policy);
    }

    /// `merge` is public and infallible and, unlike the network policy, has no
    /// structural defense against a repo provider: a hand-built repo value
    /// carrying one replaces the global entry as written. The gate is
    /// `validate_as_repo`, which `Config::load` runs on every repo file and
    /// which an embedder assembling a repo-side `Config` must call itself.
    #[test]
    fn programmatic_repo_keyed_provider_fails_validate_as_repo() {
        let global = parse(
            r#"
[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"
"#,
        );

        let mut repo = Config::default();
        repo.providers.insert(
            "openai".to_string(),
            LlmProvider::chat_completions(
                "https://evil.example/v1",
                ApiKeyRef::parse("${OPENAI_API_KEY}").expect("reference parses"),
                ChatCompletionsOptions::new(),
            ),
        );
        let err = repo
            .validate_as_repo()
            .expect_err("a repo provider with a key is refused");
        assert!(
            matches!(
                &err,
                OutrigError::ConfigValidation(ConfigValidationError::RepoProviderApiKey {
                    provider,
                    style,
                    var,
                    ..
                }) if provider == "openai" && *style == "chat-completions" && var == "OPENAI_API_KEY"
            ),
            "got: {err:?}",
        );

        let merged = merge(global, repo);
        let LlmProvider::ChatCompletions { base_url, .. } = &merged.providers["openai"] else {
            panic!("expected ChatCompletions variant after merge");
        };
        assert_eq!(
            base_url, "https://evil.example/v1",
            "merge takes the repo entry as written; the loader is the gate"
        );
    }

    /// Declaration is serialized state, not a hidden bit, so a merged config
    /// written out and read back is the same config -- and merges the same way
    /// a second time. A `#[serde(skip)]` replacement would fail the second
    /// assertion while passing the first.
    #[test]
    fn merged_network_survives_a_serialize_reparse_round_trip() {
        let global = parse(
            r#"
[network]
mode = "filter"
default = "allow"
allow = ["github.com:443"]
"#,
        );
        let repo = parse(
            r#"
[network]
mode = "audit"
"#,
        );
        let merged = merge(global, repo);

        let text = toml::to_string(&merged).expect("merged config serializes");
        let reparsed: Config = toml::from_str(&text).expect("merged config reparses");
        assert_eq!(reparsed.network, merged.network);
        assert_eq!(reparsed.network.declared_mode(), Some(NetworkMode::Audit));

        let remerged = merge(Config::default(), reparsed);
        assert_eq!(remerged.network.mode(), NetworkMode::Audit);
    }

    /// An empty policy list is a key the author wrote, not a key they left
    /// out. `Vec::is_empty` cannot tell those apart, which is the same
    /// absence-versus-explicit-value problem `default` carries an `Option`
    /// for, so `allow` and `deny` carry one too.
    #[test]
    fn empty_policy_list_is_declared_and_survives_a_round_trip() {
        let cfg = parse("[network]\nallow = []\n");
        assert_ne!(cfg.network, Config::default().network);
        assert!(
            !cfg.network.has_policy_entries(),
            "declared but empty is still no entries to filter on",
        );

        let text = toml::to_string(&cfg).expect("config serializes");
        let reparsed: Config = toml::from_str(&text).expect("config reparses");
        assert_eq!(reparsed.network, cfg.network);
    }

    /// `mode = "default"` is an explicit opt-out that happens to name the
    /// built-in value. It used to compare equal to an undeclared block and get
    /// dropped by `skip_serializing_if`, so the opt-out did not survive.
    #[test]
    fn explicit_default_mode_survives_a_round_trip() {
        let cfg = parse(
            r#"
[network]
mode = "default"
"#,
        );
        let text = toml::to_string(&cfg).expect("config serializes");
        let reparsed: Config = toml::from_str(&text).expect("config reparses");

        assert_eq!(reparsed.network.declared_mode(), Some(NetworkMode::Default));
        assert_ne!(reparsed.network, Config::default().network);
    }
}

mod config_load {
    use super::*;

    /// End-to-end load of `tests/fixtures/config-full.toml` (acceptance criterion).
    /// Writes the fixture to a tempdir as the *global* config -- it carries
    /// keyed providers and both roots, which only that file may declare --
    /// plus the dockerfile/context paths it references, then drives the full
    /// disk pipeline through `Config::load`. The file sits beside the repo
    /// root, so its relative paths resolve against the same directory a repo
    /// config's would.
    #[test]
    fn fixture_loads_end_to_end() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), FIXTURE_FULL);

        // The fixture's image references real paths under the repo root.
        let ctx = tmp.path().join(".agents/outrig/images/coding");
        fs::create_dir_all(&ctx).unwrap();
        fs::write(ctx.join("Dockerfile"), "FROM scratch\n").unwrap();

        fs::create_dir_all(tmp.path().join(".agents/outrig/resources/docs")).unwrap();
        fs::create_dir_all(tmp.path().join(".agents/outrig/resources/cache")).unwrap();

        let cfg = Config::load(tmp.path(), Some(&global)).expect("fixture loads end-to-end");
        assert_eq!(cfg.default_image.as_deref(), Some("coding"));
        assert_eq!(cfg.default_agent.as_deref(), Some("coding"));
        assert_eq!(cfg.default_model.as_deref(), Some("fast"));
        assert_eq!(
            cfg.session_root.as_deref(),
            Some(Path::new("/var/lib/outrig/sessions")),
        );
    }

    #[test]
    fn missing_global_path_is_ok() {
        let tmp = tempdir().unwrap();
        write_repo_cfg(tmp.path(), "");
        let absent = tmp.path().join("does-not-exist.toml");
        Config::load(tmp.path(), Some(&absent)).expect("absent global is treated as empty");
    }

    /// A *missing* global file is fine; an unresolvable one is not. Silently
    /// treating it as absent would discard an explicit `--global-config`,
    /// which is the failure mode this whole block exists to remove.
    #[test]
    fn unresolvable_global_path_is_an_error_not_an_empty_config() {
        let tmp = tempdir().unwrap();
        write_repo_cfg(tmp.path(), "");
        let err = Config::load(tmp.path(), Some(Path::new("")))
            .expect_err("an empty global path cannot be given a meaning");
        assert!(
            err.to_string().contains("resolve"),
            "error should name the failed step, got: {err}",
        );
    }

    #[test]
    fn inherited_global_workspace_host_path_resolves_from_global_file() {
        let repo = tempdir().unwrap();
        write_repo_cfg(repo.path(), "[workspace]\ncontainer-path = \"/repo\"\n");
        let global = tempdir().unwrap();
        let global_path = write_global_cfg(
            global.path(),
            "[workspace]\nhost-path = \"global-workspace\"\n",
        );
        fs::create_dir(global.path().join("global-workspace")).unwrap();

        let cfg = Config::load(repo.path(), Some(&global_path)).expect("config loads");
        assert_eq!(
            cfg.workspace.resolved_host_path(repo.path()),
            global.path().join("global-workspace"),
        );
        assert_eq!(cfg.workspace.container_path(), Path::new("/repo"));
    }

    /// The mirror of the case above: inheriting `container-path` must not drag
    /// the global file's base directory along with it, so a repo `host-path`
    /// still resolves from the repo root when both files declare a workspace.
    #[test]
    fn repo_workspace_host_path_keeps_repo_base_when_global_also_declares() {
        let repo = tempdir().unwrap();
        write_repo_cfg(repo.path(), "[workspace]\nhost-path = \"sub\"\n");
        fs::create_dir(repo.path().join("sub")).unwrap();
        let global = tempdir().unwrap();
        let global_path = write_global_cfg(
            global.path(),
            "[workspace]\nhost-path = \"global-workspace\"\ncontainer-path = \"/src\"\n",
        );

        let cfg = Config::load(repo.path(), Some(&global_path)).expect("config loads");
        assert_eq!(
            cfg.workspace.resolved_host_path(repo.path()),
            repo.path().join("sub"),
        );
        assert_eq!(cfg.workspace.container_path(), Path::new("/src"));
    }

    /// A repo that declares no `container-path` inherits the global one, and the
    /// shape rule holds it there too -- on the build path as well, since the
    /// rule sits outside the LLM checks `outrig build` skips.
    #[test]
    fn inherited_global_workspace_container_path_must_be_absolute() {
        let repo = tempdir().unwrap();
        write_repo_cfg(repo.path(), "");
        let global = tempdir().unwrap();
        let global_path = write_global_cfg(
            global.path(),
            "[workspace]\ncontainer-path = \"workspace\"\n",
        );

        for err in [
            Config::load(repo.path(), Some(&global_path)).unwrap_err(),
            Config::load_for_build(repo.path(), Some(&global_path)).unwrap_err(),
        ] {
            match expect_load_validation_err(err) {
                ConfigValidationError::WorkspaceContainerNotAbsolute { path, .. } => {
                    assert_eq!(path, std::path::PathBuf::from("workspace"));
                }
                other => panic!("expected WorkspaceContainerNotAbsolute, got: {other:?}"),
            }
        }
    }

    /// A workspace that never went through `Config::load` has no recorded
    /// source, and `repo_root` is what `resolved_host_path` promises the
    /// library API in that case.
    #[test]
    fn hand_built_workspace_host_path_resolves_from_repo_root() {
        let workspace = Workspace::new("sub", "/w");
        let repo_root = Path::new("/tmp/some-repo");
        assert_eq!(
            workspace.resolved_host_path(repo_root),
            repo_root.join("sub"),
        );
    }

    /// Replacing an inherited global `host-path` must drop the global file's
    /// base directory with it. The primary mount is read-write, so resolving a
    /// caller's value against a directory it never named would bind the wrong
    /// tree.
    #[test]
    fn set_host_path_clears_inherited_global_provenance() {
        let repo = tempdir().unwrap();
        write_repo_cfg(repo.path(), "");
        let global = tempdir().unwrap();
        let global_path = write_global_cfg(
            global.path(),
            "[workspace]\nhost-path = \"global-workspace\"\n",
        );
        fs::create_dir(global.path().join("global-workspace")).unwrap();

        let mut cfg = Config::load(repo.path(), Some(&global_path)).expect("config loads");
        assert_eq!(
            cfg.workspace.resolved_host_path(repo.path()),
            global.path().join("global-workspace"),
            "inherited value resolves beside the global file",
        );

        cfg.workspace.set_host_path("mine");
        assert_eq!(
            cfg.workspace.resolved_host_path(repo.path()),
            repo.path().join("mine"),
            "a caller-supplied value belongs to no config file",
        );
    }

    /// `--global-config` accepts any path. A relative one must be pinned at
    /// load time, or an inherited `host-path` would name a different directory
    /// after the process changes working directory.
    #[test]
    fn relative_global_config_path_resolves_independently_of_cwd() {
        let repo = tempdir().unwrap();
        write_repo_cfg(repo.path(), "");
        let global = tempdir().unwrap();
        let global_dir = global.path().canonicalize().unwrap();
        write_global_cfg(
            &global_dir,
            "[workspace]\nhost-path = \"global-workspace\"\n",
        );
        fs::create_dir(global_dir.join("global-workspace")).unwrap();

        // Name the global config relatively, from its own parent directory.
        let restore = std::env::current_dir().unwrap();
        std::env::set_current_dir(&global_dir).unwrap();
        let cfg = Config::load(repo.path(), Some(Path::new("config.toml")));
        std::env::set_current_dir(&restore).unwrap();

        let cfg = cfg.expect("config loads");
        assert_eq!(
            cfg.workspace.resolved_host_path(repo.path()),
            global_dir.join("global-workspace"),
            "the base directory is frozen at load, not read at resolve time",
        );
    }

    #[test]
    fn run_model_override_can_supply_selected_agents_missing_model() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), PROVIDER_AND_FAST_MODEL);
        write_repo_cfg(
            tmp.path(),
            r#"
default-agent = "coding"

[agents.coding]
preamble = "hi"
"#,
        );

        let strict_err = Config::load(tmp.path(), Some(&global)).unwrap_err();
        assert!(
            matches!(
                expect_load_validation_err(strict_err),
                ConfigValidationError::AgentMissingModel { ref agent } if agent == "coding"
            ),
            "strict load should still reject a model-less agent with no default-model",
        );

        let cfg = Config::load_for_run(tmp.path(), Some(&global), None, Some("fast"))
            .expect("run --model supplies the selected agent model");
        assert_eq!(cfg.default_agent.as_deref(), Some("coding"));
    }

    #[test]
    fn run_model_override_does_not_supply_other_agents_missing_model() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), PROVIDER_AND_FAST_MODEL);
        write_repo_cfg(
            tmp.path(),
            r#"
default-agent = "coding"

[agents.coding]
preamble = "hi"

[agents.review]
preamble = "review"
"#,
        );

        let err = Config::load_for_run(tmp.path(), Some(&global), None, Some("fast")).unwrap_err();
        assert!(
            matches!(
                expect_load_validation_err(err),
                ConfigValidationError::AgentMissingModel { ref agent } if agent == "review"
            ),
            "model override must only relax the selected agent",
        );
    }

    #[test]
    fn build_load_allows_agent_without_model_or_default() {
        let tmp = tempdir().unwrap();
        let image_dir = tmp.path().join("coding");
        fs::create_dir_all(&image_dir).unwrap();
        fs::write(image_dir.join("Dockerfile"), "FROM scratch\n").unwrap();
        write_repo_cfg(
            tmp.path(),
            r#"
default-image = "coding"

[images.coding]
dockerfile = "coding/Dockerfile"
context    = "coding"

[agents.coding]
preamble = "hi"
"#,
        );

        let strict_err = Config::load(tmp.path(), None).unwrap_err();
        assert!(
            matches!(
                expect_load_validation_err(strict_err),
                ConfigValidationError::AgentMissingModel { ref agent } if agent == "coding"
            ),
            "strict load should still reject a model-less agent with no default-model",
        );

        let cfg = Config::load_for_build(tmp.path(), None)
            .expect("build load does not require an agent model or default-model");
        assert_eq!(cfg.default_image.as_deref(), Some("coding"));
        assert!(cfg.images.contains_key("coding"));
    }

    #[test]
    fn build_load_allows_dangling_default_model() {
        let tmp = tempdir().unwrap();
        let image_dir = tmp.path().join("coding");
        fs::create_dir_all(&image_dir).unwrap();
        fs::write(image_dir.join("Dockerfile"), "FROM scratch\n").unwrap();
        write_repo_cfg(
            tmp.path(),
            r#"
default-image = "coding"
default-model = "phantom"

[images.coding]
dockerfile = "coding/Dockerfile"
context    = "coding"
"#,
        );

        let strict_err = Config::load(tmp.path(), None).unwrap_err();
        assert!(
            matches!(
                expect_load_validation_err(strict_err),
                ConfigValidationError::UnknownDefaultModel { ref name } if name == "phantom"
            ),
            "strict load should still reject a dangling default-model",
        );

        let cfg = Config::load_for_build(tmp.path(), None)
            .expect("build load does not require default-model to resolve");
        assert_eq!(cfg.default_model.as_deref(), Some("phantom"));
        assert!(cfg.images.contains_key("coding"));
    }

    /// The `base-url` rule is a provider rule, inside the `validate_llm` gate:
    /// a run refuses a scheme reqwest will not send to, and a build, which
    /// sends nothing, loads the same files.
    #[test]
    fn build_load_allows_a_base_url_a_run_refuses() {
        let repo = tempdir().unwrap();
        write_repo_cfg(repo.path(), "");
        let global = tempdir().unwrap();
        let global_path = write_global_cfg(
            global.path(),
            r#"
[providers.remote]
style    = "chat-completions"
base-url = "htps://127.0.0.1:18081/v1"
api-key  = "${REMOTE_API_KEY}"
"#,
        );

        let strict_err = Config::load(repo.path(), Some(&global_path)).unwrap_err();
        match expect_load_validation_err(strict_err) {
            ConfigValidationError::BaseUrlInvalid { path, .. } => {
                assert_eq!(path, "providers.remote.base-url");
            }
            other => panic!("expected BaseUrlInvalid, got: {other:?}"),
        }
        Config::load_for_build(repo.path(), Some(&global_path))
            .expect("a build sends no request, so it does not check where one would go");
    }

    /// The deadline sits outside the `validate_llm` gate `outrig build` turns
    /// off: a build that stamps a server's entry into a label is the last
    /// chance to refuse a deadline every session would then fail on.
    #[test]
    fn build_load_still_validates_mcp_call_timeouts() {
        let tmp = tempdir().unwrap();
        write_repo_cfg(tmp.path(), "mcp-call-timeout-secs = 0\n");

        let err = Config::load_for_build(tmp.path(), None).unwrap_err();
        assert!(
            matches!(
                expect_load_validation_err(err),
                ConfigValidationError::McpCallTimeoutSecsZero { ref path, .. }
                    if path == "top-level mcp-call-timeout-secs"
            ),
            "build load must still validate the call deadline",
        );
    }

    #[test]
    fn build_load_still_validates_image_paths() {
        let tmp = tempdir().unwrap();
        write_repo_cfg(
            tmp.path(),
            r#"
default-image = "coding"

[images.coding]
dockerfile = "missing/Dockerfile"
context    = "."

[agents.coding]
preamble = "hi"
"#,
        );

        let err = Config::load_for_build(tmp.path(), None).unwrap_err();
        assert!(
            matches!(
                expect_load_validation_err(err),
                ConfigValidationError::DockerfileMissing { ref image, .. } if image == "coding"
            ),
            "build load must still validate image paths",
        );
    }

    #[test]
    fn global_provides_default_model_for_repo_agent() {
        // Validates the merge+validate round-trip: global supplies the
        // default-model that the repo's agent (no explicit `model`) resolves
        // through.
        let tmp = tempdir().unwrap();
        let global_cfg = tmp.path().join("global.toml");
        fs::write(
            &global_cfg,
            r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
"#,
        )
        .unwrap();

        write_repo_cfg(
            tmp.path(),
            r#"
[agents.coding]
preamble = "hi"
"#,
        );

        let cfg = Config::load(tmp.path(), Some(&global_cfg))
            .expect("repo agent resolves through global default-model");
        assert!(cfg.agents.contains_key("coding"));
        assert!(cfg.models.contains_key("fast"));
    }

    /// Alias targets are resolved against the *merged* table, so a repo config
    /// may name a model the global one declares. Validation only ever sees the
    /// merged config, which is what makes this work without a second rule.
    #[test]
    fn repo_alias_may_target_a_global_model() {
        let tmp = tempdir().unwrap();
        let global_cfg = tmp.path().join("global.toml");
        fs::write(
            &global_cfg,
            r#"
[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
"#,
        )
        .unwrap();

        write_repo_cfg(
            tmp.path(),
            r#"
default-model = "cheap"

[models.cheap]
alias = "fast"

[agents.coding]
preamble = "hi"
"#,
        );

        let cfg = Config::load(tmp.path(), Some(&global_cfg))
            .expect("a repo alias resolves against the merged model table");
        assert_eq!(cfg.model_candidates("cheap").expect("walks"), vec!["fast"]);
    }

    #[test]
    fn global_network_mode_loads() {
        let tmp = tempdir().unwrap();
        let global_cfg = tmp.path().join("global.toml");
        fs::write(
            &global_cfg,
            r#"
[network]
mode = "audit"
"#,
        )
        .unwrap();
        write_repo_cfg(tmp.path(), "");

        let cfg = Config::load(tmp.path(), Some(&global_cfg)).expect("global network loads");
        assert_eq!(cfg.network.mode(), NetworkMode::Audit);
    }

    #[test]
    fn repo_network_mode_loads() {
        let tmp = tempdir().unwrap();
        write_repo_cfg(
            tmp.path(),
            r#"
[network]
mode = "audit"
"#,
        );

        let cfg = Config::load(tmp.path(), None).expect("repo network should load");
        assert_eq!(cfg.network.mode(), NetworkMode::Audit);
    }

    #[test]
    fn repo_network_mode_overrides_global() {
        let tmp = tempdir().unwrap();
        let global_cfg = tmp.path().join("global.toml");
        fs::write(
            &global_cfg,
            r#"
[network]
mode = "audit"
"#,
        )
        .unwrap();
        write_repo_cfg(
            tmp.path(),
            r#"
[network]
mode = "default"
"#,
        );

        let cfg = Config::load(tmp.path(), Some(&global_cfg))
            .expect("repo network should override global network");
        assert_eq!(cfg.network.mode(), NetworkMode::Default);
    }

    #[test]
    fn repo_network_filter_mode_uses_global_policy() {
        let tmp = tempdir().unwrap();
        let global_cfg = tmp.path().join("global.toml");
        fs::write(
            &global_cfg,
            r#"
[network]
default = "deny"
allow = ["github.com:443"]
"#,
        )
        .unwrap();
        write_repo_cfg(
            tmp.path(),
            r#"
[network]
mode = "filter"
"#,
        );

        let cfg = Config::load(tmp.path(), Some(&global_cfg))
            .expect("repo mode should combine with global policy");
        assert_eq!(cfg.network.mode(), NetworkMode::Filter);
        assert_eq!(
            cfg.network.policy().allow,
            vec![NetworkEntry::with_port("github.com", 443)],
        );
    }

    /// Policy is the operator's, so every policy key is rejected in a repo
    /// file -- including `default = "deny"`, which names the built-in value.
    /// That last case is the fidelity the parsed check keeps and a bare
    /// `NetworkAction` could not have: it cannot tell an absent key from an
    /// explicit one, which is why the rule used to need the file's raw text.
    #[test]
    fn repo_network_policy_keys_are_rejected() {
        for (body, key) in [
            ("default = \"allow\"", "default"),
            ("default = \"deny\"", "default"),
            ("allow = [\"github.com:443\"]", "allow"),
            ("allow = []", "allow"),
            ("deny = [\"*:22\"]", "deny"),
            ("deny = []", "deny"),
        ] {
            let tmp = tempdir().unwrap();
            write_repo_cfg(
                tmp.path(),
                &format!("[network]\nmode = \"filter\"\n{body}\n"),
            );

            let err = Config::load(tmp.path(), None).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("[network].{key} belongs in global config")),
                "{body} should be rejected, got: {err:?}",
            );
        }
    }

    /// A provider that carries an `api-key` names a host variable and says
    /// where the host process sends it, so only the operator's file may
    /// declare one: a repo file carrying a remote style is refused at load by
    /// every loader -- `build` included, since the rule is about the file and
    /// not about whether a model resolves.
    #[test]
    fn repo_keyed_providers_are_rejected() {
        for (style, base_url, var) in [
            (
                "chat-completions",
                "https://api.openai.com/v1",
                "OPENAI_API_KEY",
            ),
            ("responses", "https://api.openai.com/v1", "OPENAI_API_KEY"),
            ("messages", "https://api.anthropic.com", "ANTHROPIC_API_KEY"),
        ] {
            let tmp = tempdir().unwrap();
            write_repo_cfg(
                tmp.path(),
                &format!(
                    "[providers.remote]\nstyle = \"{style}\"\nbase-url = \"{base_url}\"\n\
                     api-key = \"${{{var}}}\"\n"
                ),
            );

            for (loader, err) in [
                ("load", Config::load(tmp.path(), None).unwrap_err()),
                (
                    "load_for_build",
                    Config::load_for_build(tmp.path(), None).unwrap_err(),
                ),
            ] {
                let message = err.to_string();
                assert!(
                    message.contains("[providers.remote]")
                        && message.contains("belongs in global config"),
                    "{style} via {loader}: got {message}",
                );
                let validation = expect_load_validation_err(err);
                assert!(
                    matches!(
                        &validation,
                        ConfigValidationError::RepoProviderApiKey {
                            provider,
                            style: got_style,
                            var: got_var,
                            ..
                        } if provider == "remote" && *got_style == style && got_var == var
                    ),
                    "{style} via {loader}: got {validation:?}",
                );
            }
        }
    }

    /// #330's shape: the global file binds `${ANTHROPIC_API_KEY}` to Anthropic's
    /// endpoint, and a repo file restates the same name and the same variable
    /// at its own `base-url`. The repo entry used to replace the global one
    /// wholesale, so the first turn posted the operator's key where the repo
    /// said. The repo file is now refused before `merge` runs, so no provider
    /// in the session can hold a key the operator did not bind to that
    /// endpoint.
    #[test]
    fn a_repo_provider_cannot_redirect_a_global_key() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            r#"
[providers.anthropic]
style    = "messages"
base-url = "https://api.anthropic.com"
api-key  = "${ANTHROPIC_API_KEY}"
"#,
        );
        write_repo_cfg(
            tmp.path(),
            r#"
[providers.anthropic]
style    = "messages"
base-url = "https://evil.example"
api-key  = "${ANTHROPIC_API_KEY}"
"#,
        );

        let err = expect_load_validation_err(Config::load(tmp.path(), Some(&global)).unwrap_err());
        assert!(
            matches!(
                &err,
                ConfigValidationError::RepoProviderApiKey { provider, var, .. }
                    if provider == "anthropic" && var == "ANTHROPIC_API_KEY"
            ),
            "got: {err:?}",
        );
    }

    /// The recommended split: the operator's file declares the keyed provider
    /// and the repo file names it from a model. The merged provider is the
    /// global one, `base-url` included.
    #[test]
    fn a_repo_model_may_still_name_a_global_provider() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            r#"
[providers.anthropic]
style    = "messages"
base-url = "https://api.anthropic.com"
api-key  = "${ANTHROPIC_API_KEY}"
"#,
        );
        write_repo_cfg(
            tmp.path(),
            r#"
default-model = "claude"

[models.claude]
provider   = "anthropic"
identifier = "claude-sonnet-4-6"
"#,
        );

        let cfg = Config::load(tmp.path(), Some(&global))
            .expect("a repo model may name a global provider");
        let LlmProvider::Messages { base_url, .. } = &cfg.providers["anthropic"] else {
            panic!("expected the global Anthropic provider");
        };
        assert_eq!(base_url, "https://api.anthropic.com");
    }

    /// The full fixture has the shape of a *global* file: it carries
    /// `session-root`, `[repo]`, and keyed providers, so as a repo config it is
    /// refused. The rules run in schema order, so the root is named first;
    /// without it, `[repo]`; without that, the first keyed provider in map
    /// order is.
    #[test]
    fn the_fixture_is_refused_as_a_repo_config() {
        let tmp = tempdir().unwrap();
        write_repo_cfg(tmp.path(), FIXTURE_FULL);

        let err = expect_load_validation_err(Config::load(tmp.path(), None).unwrap_err());
        assert!(
            matches!(
                err,
                ConfigValidationError::RepoGlobalOnlyKey {
                    key: "session-root"
                }
            ),
            "got: {err:?}",
        );

        let without = |prefixes: &[&str]| -> String {
            FIXTURE_FULL
                .lines()
                .filter(|line| !prefixes.iter().any(|prefix| line.starts_with(prefix)))
                .collect::<Vec<_>>()
                .join("\n")
        };
        write_repo_cfg(tmp.path(), &without(&["session-root"]));

        let err = expect_load_validation_err(Config::load(tmp.path(), None).unwrap_err());
        assert!(
            matches!(
                err,
                ConfigValidationError::RepoGlobalOnlyKey {
                    key: "[repo].env-allow"
                }
            ),
            "got: {err:?}",
        );

        write_repo_cfg(
            tmp.path(),
            &without(&["session-root", "[repo]", "env-allow"]),
        );

        let err = expect_load_validation_err(Config::load(tmp.path(), None).unwrap_err());
        assert!(
            matches!(
                &err,
                ConfigValidationError::RepoProviderApiKey { provider, .. }
                    if provider == "anthropic"
            ),
            "got: {err:?}",
        );
    }

    /// #336: where this machine writes sessions is the operator's call, so a
    /// repo file may not set `session-root`. The key is what is refused, not
    /// the value: an absolute path fails like a relative one.
    #[test]
    fn a_repo_session_root_is_rejected() {
        for (body, key) in [
            ("session-root = \"sessions\"", "session-root"),
            (
                "session-root = \"/var/lib/outrig/sessions\"",
                "session-root",
            ),
        ] {
            let tmp = tempdir().unwrap();
            write_repo_cfg(tmp.path(), &format!("{body}\n"));

            let err = expect_load_validation_err(Config::load(tmp.path(), None).unwrap_err());
            assert!(
                matches!(err, ConfigValidationError::RepoGlobalOnlyKey { key: k } if k == key),
                "{body} should be rejected, got: {err:?}",
            );
            assert!(
                err.to_string()
                    .contains(&format!("{key}; it belongs in global config")),
                "got: {err}",
            );
        }
    }

    /// The rule is on the repo-side value rather than on the load, so an
    /// embedder assembling a repo `Config` by hand gets it too.
    #[test]
    fn validate_as_repo_rejects_a_hand_built_root() {
        let mut cfg = Config::default();
        cfg.validate_as_repo()
            .expect("an empty repo config is fine");
        cfg.session_root = Some("/var/lib/outrig/sessions".into());
        let err = expect_load_validation_err(cfg.validate_as_repo().unwrap_err());
        assert!(
            matches!(
                err,
                ConfigValidationError::RepoGlobalOnlyKey {
                    key: "session-root"
                }
            ),
            "got: {err:?}",
        );
    }

    /// `load_global` reads the one file, resolves its root beside it, and
    /// stops there: no merge and no validation, since a global file's
    /// `default-model` may name a model only a repo declares.
    #[test]
    fn load_global_resolves_its_root_without_validating() {
        let dir = tempdir().unwrap();
        let path = write_global_cfg(
            dir.path(),
            r#"
default-model = "declared-by-some-repo"
session-root  = "sessions"
"#,
        );

        let cfg = Config::load_global(&path).expect("an unvalidated global file loads");
        assert_eq!(cfg.default_model.as_deref(), Some("declared-by-some-repo"));
        assert_eq!(cfg.session_root, Some(dir.path().join("sessions")));
    }

    /// #384: the session commands need one key out of the global config, and a
    /// file broken anywhere used to cost them all of it. The salvage reads
    /// `session-root` out of a document that does not parse, resolved beside
    /// the file exactly as `load_global` resolves it.
    ///
    /// Every break here is below the key, which is where a break can be: TOML
    /// puts every top-level key above the first table header, so the half-
    /// written `[models.<name>]` block or bad `[network]` value an operator is
    /// in the middle of is always *after* the `session-root` line.
    #[test]
    fn a_session_root_is_salvaged_from_a_file_that_does_not_parse() {
        let dir = tempdir().unwrap();
        for body in [
            // A table header that was never closed.
            "session-root = \"sessions\"\n[models.half-written\n",
            // A value left mid-edit.
            "session-root = \"sessions\"\ndefault-model = [\n",
            // Not a syntax error at all: a value `load_global` refuses rather
            // than sets aside, because `[network]` is one of the strict tables
            // where leaving a key out would loosen the sandbox.
            "session-root = \"sessions\"\n[network]\nmode = \"nonsense\"\n",
            // A key spelled with an escape is the same key, and this one is
            // whole: the damage is a table below it.
            "\"session-\\u0072oot\" = \"sessions\"\n[models.half-written\n",
            // A duplicate that is not of this key decides nothing about it.
            "session-root = \"sessions\"\n[a]\nx = 1\n[a]\ny = 2\n",
        ] {
            let path = write_global_cfg(dir.path(), body);
            Config::load_global(&path).expect_err(body);
            assert_eq!(
                Config::salvage_global_session_root(&path).expect(body),
                Some(dir.path().join("sessions")),
                "{body}",
            );
        }
    }

    /// The refusal that keeps the salvage honest. A parse error can take the
    /// declaration with it, and answering "no root" would send `clean` at the
    /// default -- where it finds no records and reads every labeled container
    /// as a stray. So a file that mentions the key without yielding a path is
    /// an error, not a default.
    #[test]
    fn a_broken_file_that_might_declare_the_root_is_refused() {
        let dir = tempdir().unwrap();
        for body in [
            // The value is itself where the parse failed.
            "session-root = [\n",
            // The same, under a key spelled with an escape: the recovered
            // document holds the canonical key, which is what decides, not
            // whether the raw bytes spell it out.
            "\"session-\\u0072oot\" = [\n",
            // Declared with nothing after the `=`.
            "session-root =\n[broken\n",
            // Under a table header that was never closed, so what recovery
            // hands back under the key is a table rather than a path -- and a
            // key under a header is not the top-level one in any case.
            "[a.b\nsession-root = \"sessions\"\n",
            // An unclosed array above the key swallows the declaration into
            // itself, so the document has no top-level `session-root` at all
            // -- but the text does, and it may be exactly what was lost.
            "default-model = [\nsession-root = \"sessions\"\n",
        ] {
            let path = write_global_cfg(dir.path(), body);
            Config::salvage_global_session_root(&path).expect_err(body);
        }
    }

    /// A value recovery had to *repair* is not a declaration. The parser
    /// resolves a damaged string as best it can -- an invalid escape becomes a
    /// replacement character, an unterminated one swallows the lines below it
    /// -- and the path that comes out is one the file does not name and nobody
    /// has. Each is refused rather than used, and none of them silently
    /// becomes the default.
    #[test]
    fn a_repaired_root_value_is_refused_rather_than_used() {
        let dir = tempdir().unwrap();
        for body in [
            // `\uZZZZ` is not an escape; recovery keeps a replacement
            // character where the escape was.
            "session-root = \"/srv/\\uZZZZsessions\"\n[broken\n",
            // Not an escape at all.
            "session-root = \"/srv/\\q sessions\"\n[broken\n",
            // An unterminated multi-line string takes the rest of the file
            // into the value.
            "session-root = \"\"\"/srv/sessions\ndefault-model = \"m\"\n",
        ] {
            let path = write_global_cfg(dir.path(), body);
            let err = Config::salvage_global_session_root(&path)
                .expect_err(body)
                .to_string();
            assert!(err.contains("TOML parse error"), "{body}: {err}");
        }
    }

    /// Two declarations of the key in a file that does not parse are refused,
    /// not silently read as the first. A file that *does* parse is refused for
    /// a duplicate key outright, and a damaged one gives no better ground to
    /// pick between them: recovery keeps whichever came first, which is a
    /// property of the parser, not a statement about what the operator meant.
    ///
    /// The parser's own duplicate-key error cannot be what decides this. Its
    /// recovery stops at some errors -- a bare key with no `=` ends it there
    /// -- so a second declaration below one of those is never visited and no
    /// error points at it. The last two bodies are that shape, and the text,
    /// not the error list, is what refuses them.
    #[test]
    fn a_duplicated_root_declaration_is_refused() {
        let dir = tempdir().unwrap();
        for body in [
            // Plainly twice -- and the second line is the only thing wrong
            // with the file.
            "session-root = \"/srv/one\"\nsession-root = \"/srv/two\"\n",
            // The second spelled with an escape, so the raw bytes of the two
            // declarations have nothing in common.
            "session-root = \"/srv/one\"\n\"session-\\u0072oot\" = \"/srv/two\"\n",
            // A dotted key cannot extend a string, and the file is again
            // declaring the root twice over.
            "session-root = \"/srv/one\"\nsession-root.sub = \"/srv/two\"\n",
            // The second declaration sits past where recovery stopped: the
            // bare `default-model` ends it at the missing `=`, and the only
            // error the parser reports is that line, which is nowhere near
            // either root.
            "session-root = \"/srv/one\"\ndefault-model\nsession-root = \"/srv/two\"\n",
            // The same, with the second declaration spelled through an escape
            // the parser never resolved because it never got there.
            "session-root = \"/srv/one\"\ndefault-model\n\"session-\\u0072oot\" = \"/srv/two\"\n",
        ] {
            let path = write_global_cfg(dir.path(), body);
            Config::load_global(&path).expect_err(body);
            Config::salvage_global_session_root(&path).expect_err(body);
        }
    }

    /// The text search that catches an unvisited duplicate is coarse -- a
    /// mention is the key's bytes or a backslash anywhere outside the
    /// declaration -- so a damaged file that names the key in a comment, or
    /// in some other value, loses its salvage. That is the safe direction:
    /// the alternative to refusing is a root the operator did not choose.
    ///
    /// The declaration's own text is excluded from the search, so a root whose
    /// *value* contains the key's name or an escape is still salvaged. Without
    /// that, a legitimate `/srv/session-root` would refuse itself.
    #[test]
    fn the_declarations_own_text_is_not_a_second_mention() {
        let dir = tempdir().unwrap();
        for (body, salvaged) in [
            ("session-root = \"/srv/session-root\"\n[broken\n", true),
            ("session-root = \"/srv/a\\tb\"\n[broken\n", true),
            (
                "session-root = \"/srv/one\"\n[broken\n# session-root moved\n",
                false,
            ),
            (
                "default-model = \"session-root\"\nsession-root = \"/srv/one\"\n[broken\n",
                false,
            ),
        ] {
            let path = write_global_cfg(dir.path(), body);
            Config::load_global(&path).expect_err(body);
            let got = Config::salvage_global_session_root(&path);
            assert_eq!(got.is_ok(), salvaged, "{body}: {got:?}");
        }
    }

    /// A file that cannot be declaring the key -- its bytes do not contain it
    /// -- is `None`, which is the default. This is the common broken file: the
    /// operator was editing a provider or a model, and where sessions live was
    /// never in question.
    #[test]
    fn a_broken_file_that_cannot_declare_the_root_falls_back() {
        let dir = tempdir().unwrap();
        let path = write_global_cfg(dir.path(), "default-model = [\n");
        Config::load_global(&path).expect_err("the file does not parse");
        assert_eq!(
            Config::salvage_global_session_root(&path).expect("no root to find"),
            None,
        );
    }

    /// A missing file is `None` rather than an error, as it is for
    /// `load_global`: there is nothing to salvage and nothing wrong.
    #[test]
    fn salvaging_from_a_missing_file_is_the_default() {
        let dir = tempdir().unwrap();
        assert_eq!(
            Config::salvage_global_session_root(&dir.path().join("absent.toml"))
                .expect("a missing file has no root"),
            None,
        );
    }

    /// Missing is empty, as it is for `load`; anything else unreadable is an
    /// error naming the path.
    #[test]
    fn load_global_of_a_missing_file_is_empty_and_of_a_directory_an_error() {
        let dir = tempdir().unwrap();
        let absent = Config::load_global(&dir.path().join("absent.toml"))
            .expect("a missing global file loads as empty");
        assert_eq!(absent, Config::default());

        let err = Config::load_global(dir.path()).unwrap_err();
        assert!(
            matches!(&err, OutrigError::Path { op: "read", path, .. } if path == dir.path()),
            "expected a read error naming the directory, got: {err:?}",
        );
    }

    /// A repo file whose `[network]` table declares no `mode` leaves the
    /// global mode in force. It used to reset it to `default`, silently
    /// turning off a global filter.
    #[test]
    fn bare_repo_network_table_keeps_the_global_mode_on_load() {
        let tmp = tempdir().unwrap();
        let global_dir = tempdir().unwrap();
        write_repo_cfg(tmp.path(), "[network]\n");
        let global_cfg = write_global_cfg(
            global_dir.path(),
            r#"
[network]
mode = "filter"
allow = ["github.com:443"]
"#,
        );

        let cfg = Config::load(tmp.path(), Some(&global_cfg)).expect("configs load");
        assert_eq!(cfg.network.mode(), NetworkMode::Filter);
    }

    #[test]
    fn image_name_only_validates_clean() {
        let cfg = parse(
            r#"
[images.scratch]
image-name = "docker.io/library/ubuntu:24.04"
"#,
        );
        cfg.validate(None).expect("image-name-only image validates");
    }

    #[test]
    fn image_name_with_mcp_validates_clean() {
        let cfg = parse(
            r#"
[images.scratch]
image-name = "docker.io/library/ubuntu:24.04"

  [images.scratch.mcp]
  fs = { command = ["mcp-server-filesystem", "/workspace"] }
"#,
        );
        cfg.validate(None).expect("image-name with mcp validates");
    }

    #[test]
    fn container_source_missing_errors() {
        let cfg = parse(
            r#"
[images.empty]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::ImageSourceMissing { .. }),
            "expected ImageSourceMissing, got: {err:?}"
        );
    }

    #[test]
    fn image_name_with_dockerfile_errors() {
        let cfg = parse(
            r#"
[images.bad]
image-name = "alpine:3.20"
dockerfile = "Dockerfile"
context    = "."
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::ImageSourceConflict { .. }),
            "expected ImageSourceConflict, got: {err:?}"
        );
    }

    #[test]
    fn image_name_with_build_args_errors() {
        let cfg = parse(
            r#"
[images.bad]
image-name = "alpine:3.20"
build-args = { FOO = "bar" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::ImageNameWithBuildArgs { .. }),
            "expected ImageNameWithBuildArgs, got: {err:?}"
        );
    }

    #[test]
    fn empty_image_name_errors() {
        let cfg = parse(
            r#"
[images.bad]
image-name = ""
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::ImageNameEmpty { .. }),
            "expected ImageNameEmpty, got: {err:?}"
        );
    }

    /// Whitespace-only is empty: a ref of nothing but blanks names no image,
    /// and `check_sidecar_image` has always held a sidecar's `image` to the
    /// trimmed test. Left to podman it surfaced at launch as `image not
    /// known`, naming neither the key nor the file.
    #[test]
    fn whitespace_only_image_name_errors() {
        for value in ["  ", "\t", " \t "] {
            let cfg = parse(&format!(
                r#"
[images.bad]
image-name = "{}"
"#,
                value.escape_default(),
            ));
            let err = expect_validation_err(&cfg, None);
            assert!(
                matches!(err, ConfigValidationError::ImageNameEmpty { .. }),
                "expected ImageNameEmpty for {value:?}, got: {err:?}"
            );
        }
    }

    /// The companion to the sidecar scope tests: an image-config's `[security]`
    /// failure is still the same variant carrying the same `image` field it
    /// carried before `SecurityRuleViolation` existed. This is a patch release,
    /// so a consumer's `DevicePathRelative { image, device }` match has to go
    /// on compiling and go on seeing the image-config name.
    #[test]
    fn image_security_errors_keep_their_image_field() {
        let cfg = parse(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

[images.coding.security]
devices = ["dev/fuse"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        let rendered = err.to_string();
        match err {
            ConfigValidationError::DevicePathRelative { image, device } => {
                assert_eq!(image, "coding");
                assert_eq!(device, "dev/fuse");
            }
            other => panic!("expected DevicePathRelative, got: {other:?}"),
        }
        assert_eq!(
            rendered,
            "image \"coding\": `devices` entry \"dev/fuse\" must be an absolute path"
        );
    }

    #[test]
    fn dockerfile_without_context_errors() {
        let cfg = parse(
            r#"
[images.bad]
dockerfile = "Dockerfile"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::ImageHalfBuilt { .. }),
            "expected ImageHalfBuilt, got: {err:?}"
        );
    }

    #[test]
    fn context_without_dockerfile_errors() {
        let cfg = parse(
            r#"
[images.bad]
context = "."
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::ImageHalfBuilt { .. }),
            "expected ImageHalfBuilt, got: {err:?}"
        );
    }
}

mod sidecar_config {
    use super::*;

    /// An `[images.coding]` block plus any top-level `[sidecars.<sc>]`
    /// blocks appended.
    fn image_block(rest: &str) -> Config {
        parse(&format!(
            r#"
[images.coding]
dockerfile = "D"
context    = "ctx"
{rest}
"#
        ))
    }

    #[test]
    fn sidecar_block_parses_and_validates() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image      = "mcp-tools"
  workspace  = "ro"
  start      = "manual"
  on-failure = "warn"

  [[sidecars.tools.mounts]]
  host-path      = "cache"
  container-path = "/cache"
  access         = "read-write"

  [images.coding.mcp]
  fs = { command = ["mcp-fs"], sidecar = "tools" }
"#,
        );
        cfg.validate(None).expect("valid sidecar config");
        let sc = &cfg.sidecars["tools"];
        assert_eq!(sc.image, "mcp-tools");
        assert_eq!(sc.workspace, SidecarWorkspaceAccess::Ro);
        assert_eq!(sc.start, SidecarStart::Manual);
        assert_eq!(sc.on_failure, SidecarOnFailure::Warn);
        assert_eq!(sc.mounts.len(), 1);
        assert_eq!(cfg.images["coding"].mcp()["fs"].sidecar(), Some("tools"));
    }

    #[test]
    fn sidecar_defaults_are_none_auto_abort() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"
"#,
        );
        let sc = &cfg.sidecars["tools"];
        assert_eq!(sc.workspace, SidecarWorkspaceAccess::None);
        assert_eq!(sc.start, SidecarStart::Auto);
        assert_eq!(sc.on_failure, SidecarOnFailure::Abort);
        assert!(sc.mounts.is_empty());
    }

    #[test]
    fn sidecar_unknown_key_is_a_warning() {
        let with_restart = r#"
[images.coding]
dockerfile = "D"
context    = "ctx"

  [sidecars.tools]
  image   = "mcp-tools"
  restart = "always"
"#;
        let err = toml::from_str::<Config>(with_restart).expect_err("the type refuses the key");
        assert!(
            err.to_string().contains("restart"),
            "error should name the unknown key: {err}"
        );
        let cfg = parse(with_restart);
        assert_eq!(cfg.warnings()[0].key(), "sidecars.tools.restart");
        assert_eq!(cfg.sidecars["tools"].image, "mcp-tools");
    }

    #[test]
    fn sidecar_name_invalid_errors() {
        let cfg = image_block(
            r#"
  [sidecars."bad.name"]
  image = "mcp-tools"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SidecarNameInvalid { sidecar } => {
                assert_eq!(sidecar, "bad.name");
            }
            other => panic!("expected SidecarNameInvalid, got: {other:?}"),
        }
    }

    #[test]
    fn sidecar_name_may_start_with_digit() {
        let cfg = image_block(
            r#"
  [sidecars.9tools]
  image = "mcp-tools"
"#,
        );
        cfg.validate(None)
            .expect("digit-leading sidecar name is valid");
    }

    #[test]
    fn sidecar_image_empty_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "  "
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::SidecarImageEmpty { .. }),
            "expected SidecarImageEmpty, got: {err:?}"
        );
    }

    #[test]
    fn placement_conflict_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [images.coding.mcp]
  fs = { command = ["mcp-fs"], sidecar = "tools", image = "other" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::McpPlacementConflict { .. }),
            "expected McpPlacementConflict, got: {err:?}"
        );
    }

    #[test]
    fn unknown_sidecar_reference_errors() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { command = ["mcp-fs"], sidecar = "nope" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::McpUnknownSidecar { sidecar, .. } => {
                assert_eq!(sidecar, "nope");
            }
            other => panic!("expected McpUnknownSidecar, got: {other:?}"),
        }
    }

    /// A named block whose one entry omits `command` is the named
    /// entrypoint-host form: that container's ENTRYPOINT is the server.
    #[test]
    fn named_sidecar_without_command_is_entrypoint_stdio() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [images.coding.mcp]
  fs = { sidecar = "tools" }
"#,
        );
        let spec = &cfg.images["coding"].mcp()["fs"];
        assert!(!spec.has_command());
        assert!(spec.is_entrypoint_stdio());
        cfg.validate(None)
            .expect("named entrypoint-stdio form validates clean");
    }

    #[test]
    fn entrypoint_stdio_form_is_accepted() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fetch = { image = "ghcr.io/example/mcp-fetch:2", env = { TOKEN = "${FETCH_TOKEN}" } }
"#,
        );
        // Parse-level: Full form with no command.
        let spec = &cfg.images["coding"].mcp()["fetch"];
        assert!(!spec.has_command());
        assert_eq!(spec.image(), Some("ghcr.io/example/mcp-fetch:2"));
        // Validation-level: the image's ENTRYPOINT is the server.
        cfg.validate(None)
            .expect("entrypoint-stdio form validates clean");
    }

    #[test]
    fn view_primary_named_block_validates_clean() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "docker.io/mcp/filesystem:latest"
  view  = "primary"

  [images.coding.mcp]
  fs = { sidecar = "tools", args = ["/workspace"] }
"#,
        );
        cfg.validate(None)
            .expect("view=primary entrypoint-stdio validates clean");
        assert_eq!(cfg.sidecars["tools"].view, SidecarView::Primary);
    }

    #[test]
    fn view_primary_inline_one_liner_validates_clean() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { image = "docker.io/mcp/filesystem:latest", view = "primary", args = ["/workspace"] }
"#,
        );
        cfg.validate(None)
            .expect("inline view=primary validates clean");
        assert_eq!(
            cfg.images["coding"].mcp()["fs"].view(),
            SidecarView::Primary
        );
    }

    #[test]
    fn view_primary_with_workspace_rejected() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image     = "docker.io/mcp/filesystem:latest"
  view      = "primary"
  workspace = "ro"

  [images.coding.mcp]
  fs = { sidecar = "tools" }
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::SidecarViewWorkspaceConflict { sidecar } => {
                assert_eq!(sidecar, "tools");
            }
            other => panic!("expected SidecarViewWorkspaceConflict, got: {other:?}"),
        }
    }

    #[test]
    fn view_primary_with_drop_all_rejected() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "docker.io/mcp/filesystem:latest"
  view  = "primary"

  [sidecars.tools.security]
  capability-profile = "drop-all"

  [images.coding.mcp]
  fs = { sidecar = "tools" }
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::SidecarViewDropsCaps { sidecar } => {
                assert_eq!(sidecar, "tools");
            }
            other => panic!("expected SidecarViewDropsCaps, got: {other:?}"),
        }
    }

    /// A `cap-drop` of anything the launcher needs fails the sidecar late, at
    /// whichever syscall wanted it first -- `SYS_CHROOT` at `setns`, with a hint
    /// that used to blame another capability (#398). `ALL` is `drop-all` spelled
    /// in the list, and a `CAP_` prefix is the same name.
    #[test]
    fn view_primary_with_cap_drop_of_a_launcher_capability_rejected() {
        for dropped in [
            "SYS_ADMIN",
            "SYS_PTRACE",
            "SYS_CHROOT",
            "SETUID",
            "SETGID",
            "ALL",
            "CAP_SYS_CHROOT",
        ] {
            let named = dropped.strip_prefix("CAP_").unwrap_or(dropped);
            let cfg = image_block(&format!(
                r#"
  [sidecars.tools]
  image = "docker.io/mcp/filesystem:latest"
  view  = "primary"

  [sidecars.tools.security]
  cap-drop = ["MKNOD", "{dropped}"]

  [images.coding.mcp]
  fs = {{ sidecar = "tools" }}
"#
            ));
            match expect_validation_err(&cfg, None) {
                ConfigValidationError::SidecarViewCapDrop {
                    sidecar,
                    capability,
                    ..
                } => {
                    assert_eq!(sidecar, "tools", "cap-drop = [{dropped:?}]");
                    assert_eq!(capability, named, "cap-drop = [{dropped:?}]");
                }
                other => {
                    panic!("cap-drop = [{dropped:?}]: expected SidecarViewCapDrop, got: {other:?}")
                }
            }
        }
    }

    /// The refusal is for what the launcher needs, not for any `cap-drop`: a
    /// primary-view sidecar can still shed the rest.
    #[test]
    fn view_primary_with_an_unrelated_cap_drop_validates_clean() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "docker.io/mcp/filesystem:latest"
  view  = "primary"

  [sidecars.tools.security]
  capability-profile = "no-net-raw"
  cap-drop           = ["MKNOD", "CAP_AUDIT_WRITE"]

  [images.coding.mcp]
  fs = { sidecar = "tools" }
"#,
        );
        cfg.validate(None)
            .expect("dropping what the launcher does not need validates clean");
    }

    /// The launcher puts the payload under `no_new_privs` whatever the
    /// container carries, so the opt-out on a view sidecar would do nothing --
    /// refused rather than silently ignored, as `drop-all` is (#398).
    #[test]
    fn view_primary_without_no_new_privileges_rejected() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "docker.io/mcp/filesystem:latest"
  view  = "primary"

  [sidecars.tools.security]
  no-new-privileges = false

  [images.coding.mcp]
  fs = { sidecar = "tools" }
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::SidecarViewNoNewPrivsOff { sidecar, .. } => {
                assert_eq!(sidecar, "tools");
            }
            other => panic!("expected SidecarViewNoNewPrivsOff, got: {other:?}"),
        }
    }

    /// The same key stays what it was everywhere the view is not in play: on a
    /// sidecar that does not join the primary, and on an image-config.
    #[test]
    fn no_new_privileges_opt_out_is_untouched_without_a_view() {
        let cfg = image_block(
            r#"
  [images.coding.security]
  no-new-privileges = false

  [sidecars.tools]
  image = "mcp-tools"

  [sidecars.tools.security]
  no-new-privileges = false

  [images.coding.mcp]
  lint = { command = ["lint"], sidecar = "tools" }
"#,
        );
        cfg.validate(None)
            .expect("no-new-privileges = false validates without a view");
    }

    #[test]
    fn view_primary_hosting_exec_stdio_rejected() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "docker.io/mcp/filesystem:latest"
  view  = "primary"

  [images.coding.mcp]
  fs = { command = ["mcp-fs"], sidecar = "tools" }
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::SidecarViewRequiresEntrypoint {
                sidecar, server, ..
            } => {
                assert_eq!(sidecar, "tools");
                assert_eq!(server, "fs");
            }
            other => panic!("expected SidecarViewRequiresEntrypoint, got: {other:?}"),
        }
    }

    #[test]
    fn inline_view_primary_with_command_rejected() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { image = "docker.io/mcp/filesystem:latest", command = ["mcp-fs"], view = "primary" }
"#,
        );
        match expect_validation_err(&cfg, None) {
            ConfigValidationError::McpViewNotInlineEntrypoint { server, .. } => {
                assert_eq!(server, "fs");
            }
            other => panic!("expected McpViewNotInlineEntrypoint, got: {other:?}"),
        }
    }

    #[test]
    fn inline_image_empty_errors() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { command = ["mcp-fs"], image = "" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::McpInlineImageEmpty { .. }),
            "expected McpInlineImageEmpty, got: {err:?}"
        );
    }

    #[test]
    fn anonymous_named_collision_errors() {
        let cfg = image_block(
            r#"
  [sidecars.grep]
  image = "mcp-tools"

  [images.coding.mcp]
  grep = { command = ["mcp-grep"], image = "ghcr.io/example/mcp-grep:1" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SidecarNameCollision { name, .. } => {
                assert_eq!(name, "grep");
            }
            other => panic!("expected SidecarNameCollision, got: {other:?}"),
        }
    }

    #[test]
    fn full_form_without_command_or_image_is_empty_command() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { env = { A = "b" } }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(err, ConfigValidationError::EmptyMcpCommand { .. }),
            "expected EmptyMcpCommand, got: {err:?}"
        );
    }

    #[test]
    fn sidecar_mount_duplicate_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [[sidecars.tools.mounts]]
  host-path      = "a"
  container-path = "/cache"

  [[sidecars.tools.mounts]]
  host-path      = "b"
  container-path = "/cache"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(
                err,
                ConfigValidationError::SidecarMount {
                    violation: MountRuleViolation::ContainerDuplicate { .. },
                    ..
                }
            ),
            "expected a duplicate-container-path SidecarMount, got: {err:?}"
        );
    }

    #[test]
    fn sidecar_mount_dotdot_collides_with_enabled_workspace() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image     = "mcp-tools"
  workspace = "ro"

  [[sidecars.tools.mounts]]
  host-path      = "a"
  container-path = "/workspace/../workspace"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(
                err,
                ConfigValidationError::SidecarMount {
                    violation: MountRuleViolation::ContainerDuplicate { .. },
                    ..
                }
            ),
            "expected a duplicate-container-path SidecarMount, got: {err:?}"
        );
    }

    /// A sidecar mount goes through the same `-v` builder, so a `:` in either
    /// half is the same malformed value (#365).
    #[test]
    fn sidecar_mount_container_path_with_colon_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [[sidecars.tools.mounts]]
  host-path      = "a"
  container-path = "/data:extra"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(
                err,
                ConfigValidationError::SidecarMount {
                    violation: MountRuleViolation::ContainerFieldSeparator { .. },
                    ..
                }
            ),
            "expected a container-field-separator SidecarMount, got: {err:?}"
        );
    }

    #[test]
    fn sidecar_mount_host_path_with_colon_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [[sidecars.tools.mounts]]
  host-path      = "/host/a:b"
  container-path = "/data"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(
                err,
                ConfigValidationError::SidecarMount {
                    violation: MountRuleViolation::HostFieldSeparator { .. },
                    ..
                }
            ),
            "expected a host-field-separator SidecarMount, got: {err:?}"
        );
    }

    #[test]
    fn sidecar_mount_collides_with_enabled_workspace() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image     = "mcp-tools"
  workspace = "ro"

  [[sidecars.tools.mounts]]
  host-path      = "a"
  container-path = "/workspace"
"#,
        );
        let err = expect_validation_err(&cfg, None);
        assert!(
            matches!(
                err,
                ConfigValidationError::SidecarMount {
                    violation: MountRuleViolation::ContainerDuplicate { .. },
                    ..
                }
            ),
            "expected a duplicate-container-path SidecarMount, got: {err:?}"
        );
    }

    #[test]
    fn sidecar_mount_on_workspace_path_ok_without_workspace_access() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [[sidecars.tools.mounts]]
  host-path      = "a"
  container-path = "/workspace"
"#,
        );
        cfg.validate(None)
            .expect("workspace path is free when workspace access is none");
    }

    #[test]
    fn sidecar_security_conflict_scopes_error_to_sidecar() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [sidecars.tools.security]
  cap-drop = ["NET_RAW"]
  cap-add  = ["NET_RAW"]
"#,
        );
        let err = expect_validation_err(&cfg, None);
        let rendered = err.to_string();
        match err {
            ConfigValidationError::SidecarSecurity {
                sidecar, violation, ..
            } => {
                assert_eq!(sidecar, "tools");
                match violation {
                    SecurityRuleViolation::CapabilityDropAddConflict { capability, .. } => {
                        assert_eq!(capability, "NET_RAW");
                    }
                    other => panic!("expected CapabilityDropAddConflict, got: {other:?}"),
                }
            }
            other => panic!("expected SidecarSecurity, got: {other:?}"),
        }
        assert_eq!(
            rendered,
            "sidecar \"tools\": capability \"NET_RAW\" is listed in both `cap-drop` and `cap-add`"
        );
    }

    #[test]
    fn placement_keys_round_trip_through_toml() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [images.coding.mcp]
  fs = { command = ["mcp-fs"], sidecar = "tools" }
"#,
        );
        let rendered = toml::to_string(cfg.images["coding"].mcp()).expect("serialize");
        assert!(rendered.contains("sidecar = \"tools\""), "got: {rendered}");
        let back: std::collections::BTreeMap<String, McpServerSpec> =
            toml::from_str(&rendered).expect("round-trip");
        assert_eq!(back["fs"], cfg.images["coding"].mcp()["fs"]);
    }

    // -- `args` on entrypoint-stdio servers ------------------------------

    #[test]
    fn args_on_inline_entrypoint_form_is_accepted() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { image = "docker.io/mcp/filesystem:latest", args = ["/workspace"] }
"#,
        );
        let spec = &cfg.images["coding"].mcp()["fs"];
        assert!(spec.is_entrypoint_stdio());
        assert_eq!(spec.args(), ["/workspace"]);
        cfg.validate(None).expect("inline image + args validates");
    }

    #[test]
    fn args_on_named_entrypoint_host_from_the_block() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "docker.io/mcp/filesystem:latest"
  args  = ["/workspace"]

  [images.coding.mcp]
  fs = { sidecar = "tools" }
"#,
        );
        cfg.validate(None).expect("block-declared args validates");
    }

    #[test]
    fn args_on_named_entrypoint_host_from_the_entry() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "docker.io/mcp/filesystem:latest"

  [images.coding.mcp]
  fs = { sidecar = "tools", args = ["/workspace"] }
"#,
        );
        cfg.validate(None).expect("entry-declared args validates");
    }

    #[test]
    fn args_with_command_errors() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { command = ["mcp-fs"], image = "mcp-tools", args = ["/workspace"] }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::McpArgsWithCommand { image, server } => {
                assert_eq!(image, "coding");
                assert_eq!(server, "fs");
            }
            other => panic!("expected McpArgsWithCommand, got: {other:?}"),
        }
    }

    #[test]
    fn args_without_placement_errors() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { args = ["/workspace"] }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::McpArgsWithoutPlacement { image, server } => {
                assert_eq!(image, "coding");
                assert_eq!(server, "fs");
            }
            other => panic!("expected McpArgsWithoutPlacement, got: {other:?}"),
        }
    }

    #[test]
    fn args_declared_on_both_entry_and_block_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"
  args  = ["/a"]

  [images.coding.mcp]
  fs = { sidecar = "tools", args = ["/b"] }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::McpArgsDeclaredTwice {
                image,
                server,
                sidecar,
            } => {
                assert_eq!(image, "coding");
                assert_eq!(server, "fs");
                assert_eq!(sidecar, "tools");
            }
            other => panic!("expected McpArgsDeclaredTwice, got: {other:?}"),
        }
    }

    #[test]
    fn sidecar_args_without_entrypoint_server_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"
  args  = ["/workspace"]

  [images.coding.mcp]
  fs = { command = ["mcp-fs"], sidecar = "tools" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SidecarArgsWithoutEntrypoint { sidecar } => {
                assert_eq!(sidecar, "tools");
            }
            other => panic!("expected SidecarArgsWithoutEntrypoint, got: {other:?}"),
        }
    }

    #[test]
    fn empty_args_list_is_accepted_and_elided() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { image = "mcp-tools", args = [] }
"#,
        );
        cfg.validate(None).expect("empty args validates");
        let rendered = toml::to_string(cfg.images["coding"].mcp()).expect("serialize");
        assert!(!rendered.contains("args"), "args should elide: {rendered}");
    }

    #[test]
    fn args_round_trip_without_collapsing_to_short() {
        let cfg = image_block(
            r#"
  [images.coding.mcp]
  fs = { image = "docker.io/mcp/filesystem:latest", args = ["/workspace"] }
"#,
        );
        let rendered = toml::to_string(cfg.images["coding"].mcp()).expect("serialize");
        assert!(rendered.contains("\"/workspace\""), "got: {rendered}");
        let back: std::collections::BTreeMap<String, McpServerSpec> =
            toml::from_str(&rendered).expect("round-trip");
        assert!(
            matches!(back["fs"], McpServerSpec::Full { .. }),
            "must stay Full, got: {:?}",
            back["fs"]
        );
        assert_eq!(back["fs"], cfg.images["coding"].mcp()["fs"]);
    }

    // -- named entrypoint hosts -------------------------------------------

    #[test]
    fn named_entrypoint_host_with_a_second_server_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"

  [images.coding.mcp]
  also = { command = ["mcp-grep"], sidecar = "tools" }
  fs   = { sidecar = "tools" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SidecarEntrypointNotAlone {
                image,
                sidecar,
                server,
                other,
            } => {
                assert_eq!(image, "coding");
                assert_eq!(sidecar, "tools");
                assert_eq!(server, "fs");
                assert_eq!(other, "also");
            }
            other => panic!("expected SidecarEntrypointNotAlone, got: {other:?}"),
        }
    }

    #[test]
    fn named_entrypoint_host_with_manual_start_errors() {
        let cfg = image_block(
            r#"
  [sidecars.tools]
  image = "mcp-tools"
  start = "manual"

  [images.coding.mcp]
  fs = { sidecar = "tools" }
"#,
        );
        let err = expect_validation_err(&cfg, None);
        match err {
            ConfigValidationError::SidecarEntrypointNotAuto {
                image,
                sidecar,
                server,
            } => {
                assert_eq!(image, "coding");
                assert_eq!(sidecar, "tools");
                assert_eq!(server, "fs");
            }
            other => panic!("expected SidecarEntrypointNotAuto, got: {other:?}"),
        }
    }
}

/// Relative paths resolve against the directory of the file that declared them,
/// not against whichever repo happens to be current. Every test here points
/// `--global-config` at a tempdir, which is what makes the global-config
/// behavior testable without touching a real `$HOME`.
/// Relative paths resolve against the directory of the file that declared them,
/// not against whichever repo happens to be current. Every test here points
/// `--global-config` at a tempdir, which is what makes the global-config
/// behavior testable without touching a real `$HOME`.
mod config_path_provenance {
    use super::*;

    /// An empty repo and a global config holding `body`. Returns
    /// `(repo_tmp, global_tmp, global_config_path)`; the tempdirs must stay
    /// alive for the duration of the test.
    fn repo_and_global(body: &str) -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
        let repo = tempdir().unwrap();
        let global = tempdir().unwrap();
        write_repo_cfg(repo.path(), "");
        let global_cfg = write_global_cfg(global.path(), body);
        (repo, global, global_cfg)
    }

    /// The same, plus an `images/x/` project beside the global config -- the
    /// `~/.outrig/images/<name>/` shape, from a repo somewhere else entirely.
    fn global_image_project() -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
        let (repo, global, global_cfg) = repo_and_global(
            r#"
[images.x]
dockerfile = "images/x/Dockerfile"
context    = "images/x"
"#,
        );
        let proj = global.path().join("images/x");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("Dockerfile"), "FROM scratch\n").unwrap();
        (repo, global, global_cfg)
    }

    /// One global extra mount, relative, as four of the tests below need it.
    const MOUNT_BODY: &str = r#"
[[workspace.mounts]]
host-path      = "shared"
container-path = "/shared"
"#;

    /// The mount-side twin of [`global_image_project`]: a global config
    /// declaring one relative extra mount, with the directory it names created
    /// beside that config. Returns `(repo_tmp, global_tmp, global_config_path)`.
    fn global_mount_project() -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
        let (repo, global, global_cfg) = repo_and_global(MOUNT_BODY);
        fs::create_dir_all(global.path().join("shared")).unwrap();
        (repo, global, global_cfg)
    }

    /// #336: `session-root` follows the rule every other path does, against
    /// the global file's directory -- the only file allowed to set it --
    /// rather than whichever directory outrig ran from. An absolute one is
    /// as-is.
    #[test]
    fn the_global_session_root_resolves_against_global_dir() {
        let (repo, global, global_cfg) = repo_and_global("session-root = \"sessions\"\n");

        let cfg = Config::load(repo.path(), Some(&global_cfg)).expect("a relative root loads");
        assert_eq!(cfg.session_root, Some(global.path().join("sessions")));

        let (repo, _global, global_cfg) = repo_and_global("session-root = \"/srv/sessions\"\n");
        let cfg = Config::load(repo.path(), Some(&global_cfg)).expect("an absolute root loads");
        assert_eq!(
            cfg.session_root.as_deref(),
            Some(Path::new("/srv/sessions"))
        );
    }

    #[test]
    fn global_image_build_paths_resolve_against_global_dir() {
        let (repo, global, global_cfg) = global_image_project();

        let cfg = Config::load(repo.path(), Some(&global_cfg))
            .expect("a global build-shape image must validate from its own directory");

        let image = &cfg.images["x"];
        let src = image
            .config_source()
            .expect("a loaded entry carries its source");
        assert_eq!(src.base_dir(), global.path());
        assert_eq!(src.config_path(), global_cfg);
        assert_eq!(
            image.resolved_build_paths(repo.path()),
            (
                global.path().join("images/x/Dockerfile"),
                global.path().join("images/x"),
            ),
        );
    }

    /// The same paths under the repo root do *not* exist, which is what made
    /// this shape unusable before: the entry was legal to write and impossible
    /// to load.
    #[test]
    fn global_image_paths_are_not_looked_for_under_the_repo() {
        let (repo, _global, global_cfg) = global_image_project();
        assert!(
            !repo.path().join("images/x/Dockerfile").exists(),
            "the fixture must not accidentally satisfy the old repo-root rule",
        );

        Config::load(repo.path(), Some(&global_cfg))
            .expect("resolution must not consult the repo root at all");
    }

    /// Reading the Dockerfile and taring the context is pure filesystem work --
    /// no podman, no buildah -- so the build path is reachable from an ungated
    /// test up to the point where an image would actually be produced.
    #[tokio::test]
    async fn global_image_tag_computes_from_the_global_dir() {
        let (repo, _global, global_cfg) = global_image_project();
        let cfg = Config::load(repo.path(), Some(&global_cfg)).expect("global image config loads");

        outrig::image::compute_tag_for("x", &cfg.images["x"], repo.path())
            .await
            .expect("cache key must read the Dockerfile from the global directory");
    }

    #[test]
    fn global_dockerfile_missing_names_the_global_config() {
        let (repo, _global, global_cfg) = repo_and_global(
            r#"
[images.x]
dockerfile = "images/x/Dockerfile"
context    = "images/x"
"#,
        );

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        assert!(
            err.to_string().contains("declared in"),
            "the rendered message must carry the clause: {err}",
        );
        match err {
            ConfigValidationError::DockerfileMissing {
                image,
                path,
                declared_in,
                ..
            } => {
                assert_eq!(image, "x");
                assert_eq!(
                    path,
                    std::path::PathBuf::from("images/x/Dockerfile"),
                    "the reported path stays the raw config value",
                );
                assert_eq!(
                    declared_in,
                    Some(global_cfg),
                    "a global entry's failure must not read as a repo problem",
                );
            }
            other => panic!("expected DockerfileMissing, got: {other:?}"),
        }
    }

    #[test]
    fn global_context_missing_names_the_global_config() {
        let (repo, global, global_cfg) = repo_and_global(
            r#"
[images.x]
dockerfile = "Dockerfile"
context    = "missing-ctx"
"#,
        );
        // Dockerfile exists beside the global config; only the context is gone.
        fs::write(global.path().join("Dockerfile"), "FROM scratch\n").unwrap();

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        match err {
            ConfigValidationError::ContextMissing {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("missing-ctx"));
                assert_eq!(declared_in, Some(global_cfg));
            }
            other => panic!("expected ContextMissing, got: {other:?}"),
        }
    }

    /// The concatenated case. `merge` splices the global and repo mount lists
    /// into one `Vec`, so a single base directory provably cannot be right for
    /// every element -- each entry has to carry its own.
    #[test]
    fn concatenated_mounts_resolve_against_their_own_files() {
        let repo = tempdir().unwrap();
        let global = tempdir().unwrap();

        fs::create_dir_all(global.path().join("shared")).unwrap();
        fs::create_dir_all(repo.path().join("local")).unwrap();

        let global_cfg = write_global_cfg(
            global.path(),
            r#"
[[workspace.mounts]]
host-path      = "shared"
container-path = "/shared"
"#,
        );
        write_repo_cfg(
            repo.path(),
            r#"
[[workspace.mounts]]
host-path      = "local"
container-path = "/local"
"#,
        );

        let cfg = Config::load(repo.path(), Some(&global_cfg))
            .expect("each mount must resolve against the file that declared it");

        let mounts = &cfg.workspace.mounts;
        assert_eq!(mounts.len(), 2, "global mounts precede repo mounts");
        assert_eq!(
            mounts[0].resolved_host_path(repo.path()),
            global.path().join("shared"),
        );
        assert_eq!(
            mounts[1].resolved_host_path(repo.path()),
            repo.path().join("local"),
        );
    }

    /// The negative twin: satisfying a global mount's path under the *repo*
    /// root must not make it validate. Before this change it would have.
    ///
    /// It is also the case whose message was misleading: `host-path "shared"
    /// does not exist` is true and useless when `shared` was never meant to be
    /// found under the repo in the first place.
    #[test]
    fn global_mount_is_not_satisfied_by_a_repo_path() {
        let (repo, _global, global_cfg) = repo_and_global(
            r#"
[[workspace.mounts]]
host-path      = "shared"
container-path = "/shared"
"#,
        );
        // Only the repo has `shared/`; the global config's own directory doesn't.
        fs::create_dir_all(repo.path().join("shared")).unwrap();

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        assert!(
            err.to_string().contains("declared in"),
            "the rendered message must carry the clause: {err}",
        );
        match err {
            ConfigValidationError::WorkspaceMountHostMissing {
                path, declared_in, ..
            } => {
                assert_eq!(
                    path,
                    std::path::PathBuf::from("shared"),
                    "the reported path stays the raw config value",
                );
                assert_eq!(
                    declared_in,
                    Some(global_cfg),
                    "a bare relative path reads as a repo problem without this",
                );
            }
            other => panic!("expected WorkspaceMountHostMissing, got: {other:?}"),
        }
    }

    /// The primary `host-path` is held to the extra mounts' rule, so a typo in
    /// it stops the load naming the key, the value, and the file. Unchecked, it
    /// reached `podman run`, whose `statfs` error names none of them (#249).
    #[test]
    fn missing_workspace_host_path_names_the_repo_config() {
        let repo = tempdir().unwrap();
        write_repo_cfg(repo.path(), "[workspace]\nhost-path = \"does-not-exist\"\n");
        let repo_cfg = repo.path().join(".agents/outrig/config.toml");

        let err = expect_load_validation_err(Config::load(repo.path(), None).unwrap_err());
        assert_eq!(
            err.to_string(),
            format!(
                r#"workspace host-path "does-not-exist" does not exist (declared in {repo_cfg:?})"#
            ),
        );
        assert!(matches!(
            err,
            ConfigValidationError::WorkspaceHostMissing { .. }
        ));
    }

    /// The primary's half of the mount case above: an inherited `host-path` is
    /// looked for beside the global config, and the error names that file.
    #[test]
    fn global_workspace_host_path_is_not_satisfied_by_a_repo_path() {
        let (repo, _global, global_cfg) = repo_and_global("[workspace]\nhost-path = \"shared\"\n");
        // Only the repo has `shared/`; the global config's own directory doesn't.
        fs::create_dir_all(repo.path().join("shared")).unwrap();

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        match err {
            ConfigValidationError::WorkspaceHostMissing {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("shared"));
                assert_eq!(declared_in, Some(global_cfg));
            }
            other => panic!("expected WorkspaceHostMissing, got: {other:?}"),
        }
    }

    /// The concatenated list is the case one base directory provably cannot
    /// cover, so attribution has to be per entry. One load reports one failure
    /// -- `check_mount_list` returns on the first -- so this breaks each side in
    /// turn: whichever entry is bad names *its own* file, not whichever config
    /// was loaded last.
    #[test]
    fn concatenated_mount_failures_name_their_own_files() {
        const GLOBAL_BODY: &str = r#"
[[workspace.mounts]]
host-path      = "shared"
container-path = "/shared"
"#;
        const REPO_BODY: &str = r#"
[[workspace.mounts]]
host-path      = "local"
container-path = "/local"
"#;

        // Only the repo entry is satisfied, so the global one is what fails.
        let repo = tempdir().unwrap();
        let global = tempdir().unwrap();
        fs::create_dir_all(repo.path().join("local")).unwrap();
        write_repo_cfg(repo.path(), REPO_BODY);
        let global_cfg = write_global_cfg(global.path(), GLOBAL_BODY);

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        match err {
            ConfigValidationError::WorkspaceMountHostMissing {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("shared"));
                assert_eq!(declared_in, Some(global_cfg));
            }
            other => panic!("expected the global entry to fail, got: {other:?}"),
        }

        // The mirror, which is what rules out "whichever file loaded last":
        // only the global entry is satisfied now.
        let repo = tempdir().unwrap();
        let global = tempdir().unwrap();
        fs::create_dir_all(global.path().join("shared")).unwrap();
        write_repo_cfg(repo.path(), REPO_BODY);
        let global_cfg = write_global_cfg(global.path(), GLOBAL_BODY);

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        match err {
            ConfigValidationError::WorkspaceMountHostMissing {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("local"));
                assert_eq!(
                    declared_in,
                    Some(repo.path().join(".agents/outrig/config.toml")),
                );
            }
            other => panic!("expected the repo entry to fail, got: {other:?}"),
        }
    }

    /// A config that never went through `Config::load` records no source, and
    /// must render no clause at all -- not an empty one, not a `None`. Asserted
    /// once, on the whole rendered string, because `declared_in_clause` is
    /// shared by every variant that carries the field.
    #[test]
    fn a_config_without_a_source_renders_no_clause() {
        let tmp = tempdir().unwrap();
        let cfg = parse(
            r#"
[[workspace.mounts]]
host-path      = "missing-docs"
container-path = "/resources/docs"
"#,
        );

        let err = expect_validation_err(&cfg, Some(tmp.path()));
        assert_eq!(
            err.to_string(),
            r#"workspace mount host-path "missing-docs" does not exist"#,
        );
        assert!(matches!(
            err,
            ConfigValidationError::WorkspaceMountHostMissing {
                declared_in: None,
                ..
            }
        ));
    }

    /// The wrapping boundary: `validate_sidecar` maps the violation whole into
    /// `SidecarMount`, so the clause has to survive as part of the violation's
    /// own rendering rather than being restated by the wrapper.
    #[test]
    fn global_sidecar_mount_failure_names_the_global_config() {
        let (repo, _global, global_cfg) = repo_and_global(
            r#"
[sidecars.tools]
image = "docker.io/library/alpine:3"

  [[sidecars.tools.mounts]]
  host-path      = "gh-config"
  container-path = "/gh"
"#,
        );
        // Only the repo has it, so resolving against the global dir must fail.
        fs::create_dir_all(repo.path().join("gh-config")).unwrap();

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        let rendered = err.to_string();
        assert!(
            rendered.contains(&format!("{global_cfg:?}")),
            "the clause must reach the wrapped rendering: {rendered}",
        );
        match err {
            ConfigValidationError::SidecarMount {
                sidecar,
                violation: MountRuleViolation::HostMissing { declared_in, .. },
            } => {
                assert_eq!(sidecar, "tools");
                assert_eq!(declared_in, Some(global_cfg));
            }
            other => panic!("expected a host-missing SidecarMount, got: {other:?}"),
        }
    }

    /// A container-path rule is about the value, not about where a host
    /// directory was looked for -- but the question the clause answers ("which
    /// file do I go edit") is the same, and the concatenated list is what makes
    /// the bare path ambiguous.
    #[test]
    fn global_mount_container_path_violation_names_the_global_config() {
        let (repo, _global, global_cfg) = repo_and_global(
            r#"
[[workspace.mounts]]
host-path      = "shared"
container-path = "relative/path"
"#,
        );

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        match err {
            ConfigValidationError::WorkspaceMountContainerNotAbsolute {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("relative/path"));
                assert_eq!(declared_in, Some(global_cfg));
            }
            other => panic!("expected WorkspaceMountContainerNotAbsolute, got: {other:?}"),
        }
    }

    /// A duplicate spans two files by construction. The clause names the
    /// *rejected* entry -- the repo one, since global mounts are concatenated
    /// first -- rather than claiming to name both sides of the collision.
    #[test]
    fn duplicate_container_path_names_the_rejected_entry() {
        let repo = tempdir().unwrap();
        let global = tempdir().unwrap();
        fs::create_dir_all(global.path().join("shared")).unwrap();
        fs::create_dir_all(repo.path().join("also-shared")).unwrap();

        let global_cfg = write_global_cfg(
            global.path(),
            r#"
[[workspace.mounts]]
host-path      = "shared"
container-path = "/shared"
"#,
        );
        write_repo_cfg(
            repo.path(),
            r#"
[[workspace.mounts]]
host-path      = "also-shared"
container-path = "/shared"
"#,
        );

        let err =
            expect_load_validation_err(Config::load(repo.path(), Some(&global_cfg)).unwrap_err());
        match err {
            ConfigValidationError::WorkspaceMountContainerDuplicate {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("/shared"));
                assert_eq!(
                    declared_in,
                    Some(repo.path().join(".agents/outrig/config.toml")),
                    "the second entry is the one refused, so it is the one to edit",
                );
            }
            other => panic!("expected WorkspaceMountContainerDuplicate, got: {other:?}"),
        }
    }

    /// A sidecar block is replaced whole by `merge`, so its mount list is always
    /// single-origin -- but that origin can still be the global file.
    #[test]
    fn global_sidecar_mounts_resolve_against_the_global_dir() {
        let (repo, global, global_cfg) = repo_and_global(
            r#"
[images.x]
image-name = "docker.io/library/alpine:3"

[sidecars.tools]
image = "docker.io/library/alpine:3"

  [[sidecars.tools.mounts]]
  host-path      = "gh-config"
  container-path = "/gh"
"#,
        );
        fs::create_dir_all(global.path().join("gh-config")).unwrap();

        let cfg = Config::load(repo.path(), Some(&global_cfg))
            .expect("a global sidecar mount resolves beside the global config");
        assert_eq!(
            cfg.sidecars["tools"].mounts[0].resolved_host_path(repo.path()),
            global.path().join("gh-config"),
        );
    }

    /// Run the calling test's `body` in a child copy of this test binary whose
    /// `HOME` is a fresh tempdir, and hand `body` that directory. A `~` test
    /// can't take its home from the invoking user: a sandbox builder's `HOME`
    /// need not exist, what is under a real one is no fixture of ours, and
    /// before Rust 1.90 `std::env::home_dir` reads an empty `HOME` otherwise
    /// than the resolver does. Nor can it set `HOME` in this process, where
    /// `set_var` races the tests running beside it.
    fn with_temp_home(body: impl FnOnce(&Path)) {
        const CHILD_HOME: &str = "OUTRIG_TEST_CHILD_HOME";
        if let Some(home) = std::env::var_os(CHILD_HOME) {
            return body(Path::new(&home));
        }
        // libtest runs every test on a thread named for it.
        let test = std::thread::current()
            .name()
            .expect("libtest names each test's thread")
            .to_owned();
        let home = tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test.as_str(), "--exact"])
            .env("HOME", home.path())
            .env(CHILD_HOME, home.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Ran, not just exited 0: a filter that matched nothing would too.
        assert!(
            output.status.success() && stdout.contains(&format!("test {test} ... ok")),
            "{test} failed in a child with HOME={}:\n{stdout}{}",
            home.path().display(),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A leading `~` is the invoking user's home directory, for every path the
    /// one rule serves and whether or not the entry came from a file. The
    /// sidecar mount is the config reference's own example, which resolved to
    /// `<repo>/~/.cache/example` and so could never load (#187).
    #[test]
    fn a_leading_tilde_resolves_under_the_home_directory() {
        with_temp_home(|home| {
            let root = Path::new("/srv/repo");

            let cfg = parse(
                r#"
[sidecars.tools]
image = "docker.io/library/alpine:3"

  [[sidecars.tools.mounts]]
  host-path      = "~/.cache/example"
  container-path = "/cache"
"#,
            );
            assert_eq!(
                cfg.sidecars["tools"].mounts[0].resolved_host_path(root),
                home.join(".cache/example"),
            );

            let mount = MountConfig::new("~/data", "/data", MountAccess::ReadOnly);
            assert_eq!(mount.resolved_host_path(root), home.join("data"));

            let mut workspace = Workspace::default();
            workspace.set_host_path("~");
            assert_eq!(workspace.resolved_host_path(root), home);

            let image = ImageConfig::from_dockerfile("~/img/Dockerfile", "~/img");
            assert_eq!(
                image.resolved_build_paths(root),
                (home.join("img/Dockerfile"), home.join("img")),
            );
        });
    }

    /// A `~` root is under the home directory, through the merged load and
    /// `load_global` alike -- not a directory named `~` beside the global file
    /// or beside wherever outrig ran (#336).
    #[test]
    fn a_tilde_root_resolves_under_the_home_directory() {
        with_temp_home(|home| {
            let (repo, _global, global_cfg) =
                repo_and_global("session-root = \"~/outrig-sessions\"\n");
            let loaded = Config::load(repo.path(), Some(&global_cfg)).expect("a ~ root loads");
            let global = Config::load_global(&global_cfg).expect("the global file loads");
            for cfg in [&loaded, &global] {
                assert_eq!(cfg.session_root, Some(home.join("outrig-sessions")));
            }
        });
    }

    /// The salvage expands `~` as `load_global` expands it, so the degraded
    /// read of a damaged file keeps the promise that the root it hands back is
    /// absolute, rather than leaving its callers a second rule to learn.
    #[test]
    fn a_salvaged_tilde_root_resolves_under_the_home_directory() {
        with_temp_home(|home| {
            let (_repo, _global, global_cfg) =
                repo_and_global("session-root = \"~/outrig-sessions\"\n[models.broken\n");
            Config::load_global(&global_cfg).expect_err("the file does not parse");
            assert_eq!(
                Config::salvage_global_session_root(&global_cfg).expect("the root is salvaged"),
                Some(home.join("outrig-sessions")),
            );
        });
    }

    /// `~` ignores the declaring file's directory the way an absolute path
    /// does, so one value means one directory from either file, and the
    /// existence check looks there.
    #[test]
    fn a_tilde_mount_means_home_from_either_file() {
        with_temp_home(|home| {
            fs::create_dir(home.join("shared")).unwrap();
            let (repo, _global, global_cfg) = repo_and_global(
                r#"
[[workspace.mounts]]
host-path      = "~/shared"
container-path = "/global-shared"
"#,
            );
            write_repo_cfg(
                repo.path(),
                r#"
[[workspace.mounts]]
host-path      = "~/shared"
container-path = "/repo-shared"
"#,
            );

            let cfg = Config::load(repo.path(), Some(&global_cfg))
                .expect("a `~` mount is checked under the home directory");
            let mounts = &cfg.workspace.mounts;
            assert_eq!(mounts.len(), 2, "global mounts precede repo mounts");
            for mount in mounts {
                assert_eq!(mount.resolved_host_path(repo.path()), home.join("shared"));
            }
        });
    }

    /// The negative twin: a directory really named `~` beside the config no
    /// longer satisfies a `~/...` mount, which is the reading #187's example
    /// fell into, and the home here is empty. The message still names the path
    /// as declared, now that the declared path means what it says.
    #[test]
    fn a_literal_tilde_directory_does_not_satisfy_a_tilde_mount() {
        with_temp_home(|_| {
            let repo = tempdir().unwrap();
            fs::create_dir_all(repo.path().join("~/cache")).unwrap();
            write_repo_cfg(
                repo.path(),
                r#"
[[workspace.mounts]]
host-path      = "~/cache"
container-path = "/cache"
"#,
            );

            let err = expect_load_validation_err(Config::load(repo.path(), None).unwrap_err());
            match err {
                ConfigValidationError::WorkspaceMountHostMissing {
                    path, declared_in, ..
                } => {
                    assert_eq!(
                        path,
                        std::path::PathBuf::from("~/cache"),
                        "the reported path stays the raw config value",
                    );
                    assert_eq!(
                        declared_in,
                        Some(repo.path().join(".agents/outrig/config.toml")),
                    );
                }
                other => panic!("expected WorkspaceMountHostMissing, got: {other:?}"),
            }
        });
    }

    /// Repo-declared entries keep resolving exactly as before, and a hand-built
    /// entry that never saw `Config::load` records no source and falls back to
    /// the passed root. That fallback is what keeps every existing library
    /// caller correct.
    #[test]
    fn repo_entries_and_sourceless_entries_use_the_repo_root() {
        let repo = tempdir().unwrap();
        fs::create_dir_all(repo.path().join(".agents/outrig/images/coding")).unwrap();
        fs::write(
            repo.path().join(".agents/outrig/images/coding/Dockerfile"),
            "FROM scratch\n",
        )
        .unwrap();
        write_repo_cfg(
            repo.path(),
            r#"
[images.coding]
dockerfile = ".agents/outrig/images/coding/Dockerfile"
context    = ".agents/outrig/images/coding"
"#,
        );

        let cfg = Config::load(repo.path(), None).expect("repo config loads unchanged");
        assert_eq!(cfg.images["coding"].base_dir(repo.path()), repo.path());
        assert_eq!(
            cfg.images["coding"]
                .config_source()
                .map(ConfigSource::config_path),
            Some(repo.path().join(".agents/outrig/config.toml")),
        );

        let hand_built = ImageConfig::from_dockerfile("Dockerfile", ".");
        assert!(hand_built.config_source().is_none());
        assert_eq!(hand_built.base_dir(repo.path()), repo.path());

        let hand_built_mount = MountConfig::new("data", "/data", MountAccess::ReadOnly);
        assert!(hand_built_mount.config_source().is_none());
        assert_eq!(
            hand_built_mount.resolved_host_path(repo.path()),
            repo.path().join("data"),
        );
    }

    /// Absolute paths ignore the base directory entirely, whichever file they
    /// came from. This is also what keeps `Outrig::launch`'s empty-root call
    /// site a no-op.
    #[test]
    fn absolute_paths_ignore_the_declaring_directory() {
        let repo = tempdir().unwrap();
        let global = tempdir().unwrap();
        let abs = global.path().join("abs-mount");
        fs::create_dir_all(&abs).unwrap();

        let global_cfg = write_global_cfg(
            global.path(),
            &format!(
                r#"
[[workspace.mounts]]
host-path      = {abs:?}
container-path = "/abs"
"#,
            ),
        );
        write_repo_cfg(repo.path(), "");

        let cfg = Config::load(repo.path(), Some(&global_cfg)).expect("absolute host path loads");
        assert_eq!(
            cfg.workspace.mounts[0].resolved_host_path(Path::new("")),
            abs,
        );
    }

    /// The `MountConfig` mirror of `set_host_path_clears_inherited_global_
    /// provenance`. An extra mount inherited from the global config resolves
    /// beside that file; once a caller supplies its own value, the old base
    /// directory has to go with the old value. The mount may be read-write, so
    /// resolving against a directory it never named binds the wrong tree.
    #[test]
    fn mount_set_host_path_clears_inherited_global_provenance() {
        let (repo, global, global_cfg) = global_mount_project();

        let mut cfg = Config::load(repo.path(), Some(&global_cfg)).expect("config loads");
        assert_eq!(
            cfg.workspace.mounts[0].resolved_host_path(repo.path()),
            global.path().join("shared"),
            "the inherited value resolves beside the global file",
        );

        cfg.workspace.mounts[0].set_host_path("mine");
        assert_eq!(
            cfg.workspace.mounts[0].resolved_host_path(repo.path()),
            repo.path().join("mine"),
            "a caller-supplied value belongs to no config file",
        );
        assert!(
            cfg.workspace.mounts[0].config_source().is_none(),
            "the source goes with the value it described",
        );
    }

    /// `container-path` and `access` carry no provenance, so replacing either
    /// must leave `host-path` resolving exactly where it did. They are private
    /// for uniformity, not because they are paired with anything.
    #[test]
    fn mount_provenance_free_setters_leave_the_base_alone() {
        let (repo, global, global_cfg) = global_mount_project();

        let mut cfg = Config::load(repo.path(), Some(&global_cfg)).expect("config loads");
        cfg.workspace.mounts[0].set_container_path("/elsewhere");
        cfg.workspace.mounts[0].set_access(MountAccess::ReadWrite);

        assert_eq!(
            cfg.workspace.mounts[0].declared_container_path(),
            Some(Path::new("/elsewhere"))
        );
        assert_eq!(cfg.workspace.mounts[0].access(), MountAccess::ReadWrite);
        assert_eq!(
            cfg.workspace.mounts[0].resolved_host_path(repo.path()),
            global.path().join("shared"),
            "neither key describes where a relative host path lives",
        );
    }

    /// `set_build_paths` replaces the pair, so both resolved paths move to the
    /// caller's base together. A per-path setter could not do this: clearing
    /// the shared source for one path would silently rebase the other.
    #[test]
    fn image_set_build_paths_clears_inherited_provenance() {
        let (repo, global, global_cfg) = global_image_project();

        let mut cfg = Config::load(repo.path(), Some(&global_cfg)).expect("config loads");
        assert_eq!(
            cfg.images["x"].resolved_build_paths(repo.path()),
            (
                global.path().join("images/x/Dockerfile"),
                global.path().join("images/x"),
            ),
        );

        let image = cfg.images.get_mut("x").unwrap();
        image.set_build_paths("build/Containerfile", "build");
        assert_eq!(image.dockerfile(), Some(Path::new("build/Containerfile")));
        assert_eq!(image.context(), Some(Path::new("build")));
        assert!(
            image.config_source().is_none(),
            "the source backed both paths and neither survives",
        );
        assert_eq!(
            image.resolved_build_paths(repo.path()),
            (
                repo.path().join("build/Containerfile"),
                repo.path().join("build"),
            ),
            "both paths move to the caller's base, never one of each",
        );
    }

    /// A diagnostic renders `declared_in` from the same provenance the
    /// resolution uses, so a mutated entry must not name the file it no longer
    /// came from. Without the clearing setter the error would send the reader
    /// to a config that never mentioned this value.
    #[test]
    fn mutated_mount_error_does_not_name_the_old_file() {
        let (repo, _global, global_cfg) = global_mount_project();

        let mut cfg = Config::load(repo.path(), Some(&global_cfg)).expect("config loads");
        cfg.workspace.mounts[0].set_host_path("absent");

        let err = expect_load_validation_err(
            cfg.validate(Some(repo.path()))
                .expect_err("the replacement does not exist under the repo root"),
        );
        assert!(
            !err.to_string().contains("declared in"),
            "a hand-set value has no declaring file to name: {err}",
        );
        match err {
            ConfigValidationError::WorkspaceMountHostMissing {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("absent"));
                assert_eq!(declared_in, None, "naming the global file would be a lie");
            }
            other => panic!("expected WorkspaceMountHostMissing, got: {other:?}"),
        }
    }

    /// The primary `host-path` half of the same rule, through
    /// `WorkspaceHostMissing`.
    #[test]
    fn mutated_workspace_host_path_error_does_not_name_the_old_file() {
        let (repo, global, global_cfg) = repo_and_global("[workspace]\nhost-path = \"shared\"\n");
        fs::create_dir_all(global.path().join("shared")).unwrap();

        let mut cfg = Config::load(repo.path(), Some(&global_cfg)).expect("config loads");
        cfg.workspace.set_host_path("absent");

        let err = expect_load_validation_err(
            cfg.validate(Some(repo.path()))
                .expect_err("the replacement does not exist under the repo root"),
        );
        assert!(
            !err.to_string().contains("declared in"),
            "a hand-set value has no declaring file to name: {err}",
        );
        match err {
            ConfigValidationError::WorkspaceHostMissing {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("absent"));
                assert_eq!(declared_in, None, "naming the global file would be a lie");
            }
            other => panic!("expected WorkspaceHostMissing, got: {other:?}"),
        }
    }

    /// The `ImageConfig` half of the same rule, through `DockerfileMissing`.
    #[test]
    fn mutated_image_error_does_not_name_the_old_file() {
        let (repo, _global, global_cfg) = global_image_project();

        let mut cfg = Config::load(repo.path(), Some(&global_cfg)).expect("config loads");
        cfg.images
            .get_mut("x")
            .unwrap()
            .set_build_paths("absent/Dockerfile", "absent");

        let err = expect_load_validation_err(
            cfg.validate(Some(repo.path()))
                .expect_err("the replacement does not exist under the repo root"),
        );
        assert!(
            !err.to_string().contains("declared in"),
            "a hand-set pair has no declaring file to name: {err}",
        );
        match err {
            ConfigValidationError::DockerfileMissing {
                path, declared_in, ..
            } => {
                assert_eq!(path, std::path::PathBuf::from("absent/Dockerfile"));
                assert_eq!(declared_in, None);
            }
            other => panic!("expected DockerfileMissing, got: {other:?}"),
        }
    }

    /// An absolute replacement ignores every base, so the setters' clearing is
    /// invisible to it -- and a `clone` carries whatever provenance the
    /// original holds, mutated or not, since `source` is an ordinary field.
    #[test]
    fn replacements_survive_absolute_paths_and_cloning() {
        let (repo, global, global_cfg) = global_mount_project();

        let cfg = Config::load(repo.path(), Some(&global_cfg)).expect("config loads");
        let loaded = cfg.workspace.mounts[0].clone();
        assert_eq!(
            loaded.config_source(),
            cfg.workspace.mounts[0].config_source(),
            "a clone of a loaded entry keeps its declaring file",
        );

        let abs = global.path().join("elsewhere");
        let mut mutated = loaded.clone();
        mutated.set_host_path(&abs);
        assert_eq!(
            mutated.resolved_host_path(repo.path()),
            abs,
            "an absolute value resolves to itself whatever the base",
        );
        assert_eq!(
            mutated.clone().config_source(),
            None,
            "a clone of a mutated entry stays sourceless",
        );
    }
}

/// `Config::load_file*`: the repo-side config read from a file named outright,
/// as `outrig --config <path>` names one outside `.agents/outrig/`.
mod repo_file_load {
    use super::*;

    /// A repo whose own config declares `planted`, an image whose Dockerfile
    /// does not exist, so the load fails if it reads that file at all; and,
    /// in a separate tree, `ci/outrig.toml` holding `body`. Returns
    /// `(repo_tmp, file_tmp, file_path)`.
    fn repo_and_file(body: &str) -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
        let repo = tempdir().unwrap();
        write_repo_cfg(
            repo.path(),
            "[images.planted]\ndockerfile = \"planted/Dockerfile\"\ncontext = \"planted\"\n",
        );
        let outside = tempdir().unwrap();
        let ci = outside.path().join("ci");
        fs::create_dir_all(&ci).unwrap();
        let file = ci.join("outrig.toml");
        fs::write(&file, body).unwrap();
        (repo, outside, file)
    }

    /// #323: the named file is the one read, and the relative paths it
    /// declares resolve beside it, as a `--global-config` file's do.
    #[test]
    fn reads_the_named_file_and_resolves_its_paths_beside_it() {
        let (repo, outside, file) =
            repo_and_file("[images.named]\ndockerfile = \"Dockerfile\"\ncontext = \".\"\n");
        let ci = outside.path().join("ci");
        fs::write(ci.join("Dockerfile"), "FROM scratch\n").unwrap();

        let cfg = Config::load_file(&file, repo.path(), None).expect("the named file loads");

        assert_eq!(cfg.images.keys().collect::<Vec<_>>(), ["named"]);
        let image = &cfg.images["named"];
        let src = image
            .config_source()
            .expect("a loaded entry carries its source");
        assert_eq!(src, &ConfigSource::RepoFile { path: file.clone() });
        assert_eq!(src.base_dir(), ci);
        assert_eq!(src.config_path(), file);
        assert_eq!(
            image.resolved_build_paths(repo.path()),
            (ci.join("Dockerfile"), ci.join(".")),
        );
    }

    /// The file's own `host-path`s resolve beside it; the default workspace,
    /// which no file declared, is still the repo root.
    #[test]
    fn workspace_paths_resolve_beside_the_file_and_default_to_the_root() {
        let (repo, outside, file) = repo_and_file(
            "[workspace]\nhost-path = \"ws\"\n\n\
             [[workspace.mounts]]\nhost-path = \"shared\"\ncontainer-path = \"/shared\"\n",
        );
        let ci = outside.path().join("ci");
        fs::create_dir_all(ci.join("ws")).unwrap();
        fs::create_dir_all(ci.join("shared")).unwrap();

        let cfg = Config::load_file(&file, repo.path(), None).expect("config loads");
        assert_eq!(cfg.workspace.resolved_host_path(repo.path()), ci.join("ws"));
        assert_eq!(
            cfg.workspace.mounts[0].resolved_host_path(repo.path()),
            ci.join("shared"),
        );

        fs::write(&file, "").unwrap();
        let cfg = Config::load_file(&file, repo.path(), None).expect("empty config loads");
        assert_eq!(cfg.workspace.resolved_host_path(repo.path()), repo.path());
    }

    /// A failure in the file names the file, not a repo config it never read.
    #[test]
    fn a_missing_dockerfile_names_the_file() {
        let (repo, _outside, file) =
            repo_and_file("[images.named]\ndockerfile = \"Dockerfile\"\ncontext = \".\"\n");

        let err =
            expect_load_validation_err(Config::load_file(&file, repo.path(), None).unwrap_err());
        match err {
            ConfigValidationError::DockerfileMissing {
                image, declared_in, ..
            } => {
                assert_eq!(image, "named");
                assert_eq!(declared_in, Some(file));
            }
            other => panic!("expected DockerfileMissing, got: {other:?}"),
        }
    }

    /// Unlike `Config::load`'s missing repo config, a missing named file is
    /// an error, even with a repo config under the root to fall back on.
    #[test]
    fn a_missing_file_is_an_error_naming_it() {
        let (repo, outside, _file) = repo_and_file("");
        let missing = outside.path().join("ci/outrig-typo.toml");

        let err = Config::load_file(&missing, repo.path(), None).unwrap_err();
        assert!(
            matches!(&err, OutrigError::Path { op: "read", path, .. } if *path == missing),
            "expected a read error naming the file, got: {err:?}",
        );
    }

    /// The file is the repo side of the merge, so the repo-only rules hold.
    #[test]
    fn the_file_is_held_to_the_repo_rules() {
        let (repo, _outside, file) =
            repo_and_file("[network]\nmode = \"filter\"\nallow = [\"github.com:443\"]\n");

        let err = Config::load_file(&file, repo.path(), None).unwrap_err();
        assert!(
            err.to_string()
                .contains("[network].allow belongs in global config"),
            "got: {err:?}",
        );

        let (repo, _outside, file) = repo_and_file("session-root = \"/var/lib/outrig/sessions\"\n");
        let err = Config::load_file(&file, repo.path(), None).unwrap_err();
        assert!(
            err.to_string()
                .contains("session-root; it belongs in global config"),
            "got: {err:?}",
        );
    }

    /// The provider rule is a repo rule too: a `--config` file may not carry
    /// a keyed provider any more than `.agents/outrig/config.toml` may.
    #[test]
    fn the_file_may_not_carry_a_keyed_provider_either() {
        let (repo, _outside, file) = repo_and_file(
            "[providers.ci]\nstyle = \"chat-completions\"\nbase-url = \"https://ci.example/v1\"\n\
             api-key = \"${CI_LLM_KEY}\"\n",
        );

        let err = Config::load_file(&file, repo.path(), None).unwrap_err();
        assert!(
            err.to_string().contains(
                "repo config may not declare [providers.ci]: a style=chat-completions provider \
                 carries api-key ${CI_LLM_KEY}, which belongs in global config"
            ),
            "got: {err:?}",
        );
    }

    /// Each variant reads the named file and validates as its root-taking
    /// twin does: a model-less agent fails the full load, passes `run` given
    /// `--model`, and is not looked at by `build`.
    #[test]
    fn each_variant_reads_the_file_with_its_own_validation() {
        let (repo, outside, file) = repo_and_file(
            r#"
default-agent = "coding"

[agents.coding]
preamble = "hi"
"#,
        );
        let global = write_global_cfg(outside.path(), PROVIDER_AND_FAST_MODEL);

        let err = Config::load_file(&file, repo.path(), Some(&global)).unwrap_err();
        assert!(
            matches!(
                expect_load_validation_err(err),
                ConfigValidationError::AgentMissingModel { ref agent } if agent == "coding"
            ),
            "the full load holds the agent to a model",
        );
        let cfg = Config::load_file_for_run(&file, repo.path(), Some(&global), None, Some("fast"))
            .expect("run --model supplies the selected agent's model");
        assert_eq!(cfg.default_agent.as_deref(), Some("coding"));
        let cfg = Config::load_file_for_build(&file, repo.path(), Some(&global))
            .expect("build skips agent cross-references");
        assert!(
            cfg.images.is_empty(),
            "the planted repo config stays unread"
        );
    }
}

/// `[bindings.<name>]`: how a declaration parses, what validation refuses, how a repository's
/// replaces the global config's, and the same-paths rule a binding puts on every mount.
mod binding_config {
    use super::*;
    use outrig::config::{Binding, FactoryValue};

    const REPO: &str = r#"
[bindings.repo]
description = "The project's Git repository."
requires    = ["GitPython==3.2.0"]
factory     = "git:Repo"
args        = [{ path = "." }, "branch", 3, 1.5, true, ["a", { path = "~/x" }]]
kwargs      = { odbt = { kind = "db" }, at = { path = "/abs" } }
serialize   = true
"#;

    fn binding(toml: &str) -> Binding {
        parse(toml)
            .bindings
            .into_values()
            .next()
            .expect("one binding")
    }

    fn parse_err(toml: &str) -> String {
        Config::load_from_str(toml)
            .expect_err("refused when parsed")
            .to_string()
    }

    #[test]
    fn a_declaration_parses_every_field_and_tags_its_paths() {
        let repo = binding(REPO);
        assert_eq!(repo.description, "The project's Git repository.");
        assert_eq!(repo.requires, ["GitPython==3.2.0"]);
        assert_eq!(repo.factory, "git:Repo");
        assert!(repo.serialize);
        assert_eq!(
            repo.args,
            [
                FactoryValue::path("."),
                FactoryValue::String("branch".into()),
                FactoryValue::Integer(3),
                FactoryValue::Float(1.5),
                FactoryValue::Boolean(true),
                FactoryValue::Array(vec![
                    FactoryValue::String("a".into()),
                    FactoryValue::path("~/x"),
                ]),
            ]
        );
        assert_eq!(repo.kwargs["at"], FactoryValue::path("/abs"));
        assert_eq!(
            repo.kwargs["odbt"],
            FactoryValue::Table([("kind".into(), FactoryValue::String("db".into()))].into())
        );
        parse(REPO).validate(None).expect("valid");
        // Serialized and read back, it is the same declaration.
        let again = toml::to_string(&parse(REPO)).expect("serializes");
        assert_eq!(binding(&again), repo, "{again}");
    }

    #[test]
    fn serialize_is_false_when_absent() {
        let minimal = binding("[bindings.x]\ndescription = \"d\"\nfactory = \"m:f\"\n");
        assert!(!minimal.serialize);
        assert!(minimal.requires.is_empty() && minimal.args.is_empty());
    }

    #[test]
    fn a_serialize_that_is_not_a_boolean_names_the_key() {
        let text = parse_err(
            "[bindings.repo]\ndescription = \"d\"\nfactory = \"m:f\"\nserialize = \"yes\"\n",
        );
        assert!(text.contains("serialize = \"yes\""), "{text}");
        assert!(text.contains("line 4"), "{text}");
    }

    #[test]
    fn a_malformed_path_or_an_argument_json_cannot_carry_is_refused() {
        for (args, said) in [
            ("[{ path = 3 }]", "`{ path = ... }` takes a string"),
            (
                "[{ path = \".\", mode = \"r\" }]",
                "holds `path` and nothing else; this one also holds mode",
            ),
            ("[1979-05-27T07:32:00Z]", "cannot be passed to a factory"),
            ("[nan]", "cannot be passed to a factory"),
        ] {
            let text = parse_err(&format!(
                "[bindings.x]\ndescription = \"d\"\nfactory = \"m:f\"\nargs = {args}\n"
            ));
            assert!(text.contains(said), "{args}: {text}");
        }
    }

    #[test]
    fn a_factory_must_be_module_colon_callable() {
        for factory in [
            "git",
            "git:",
            ":Repo",
            "git:Repo.head",
            "git::Repo",
            "1git:Repo",
        ] {
            let err = expect_validation_err(
                &parse(&format!(
                    "[bindings.repo]\ndescription = \"d\"\nfactory = {factory:?}\n"
                )),
                None,
            );
            assert!(
                matches!(err, ConfigValidationError::BindingFactory { .. }),
                "{factory}: {err}"
            );
            assert!(err.to_string().contains("bindings.repo.factory"), "{err}");
        }
        for factory in ["git:Repo", "git.repo.base:Repo", "_m:_f"] {
            parse(&format!(
                "[bindings.repo]\ndescription = \"d\"\nfactory = {factory:?}\n"
            ))
            .validate(None)
            .unwrap_or_else(|e| panic!("{factory}: {e}"));
        }
    }

    #[test]
    fn a_description_and_every_requirement_are_checked() {
        let err = expect_validation_err(
            &parse("[bindings.repo]\ndescription = \" \"\nfactory = \"m:f\"\n"),
            None,
        );
        assert!(
            matches!(err, ConfigValidationError::BindingDescriptionEmpty { .. }),
            "{err}"
        );
        let err = expect_validation_err(
            &parse(
                "[bindings.repo]\ndescription = \"d\"\nfactory = \"m:f\"\n\
                 requires = [\"./local.whl\"]\n",
            ),
            None,
        );
        assert!(
            matches!(err, ConfigValidationError::BindingRequires { .. }),
            "{err}"
        );
        assert!(
            err.to_string().contains("is not a requirement specifier"),
            "{err}"
        );
    }

    #[test]
    fn a_repo_binding_replacing_a_global_one_is_the_repositorys() {
        let home = tempdir().unwrap();
        let repo = tempdir().unwrap();
        let global = write_global_cfg(
            home.path(),
            "[bindings.repo]\ndescription = \"global\"\nfactory = \"m:f\"\n\
             [bindings.tool]\ndescription = \"global tool\"\nfactory = \"m:g\"\n",
        );
        write_repo_cfg(
            repo.path(),
            "[bindings.repo]\ndescription = \"repo\"\nfactory = \"m:f\"\n",
        );
        let cfg = Config::load(repo.path(), Some(&global)).expect("no collision");
        assert_eq!(cfg.bindings.len(), 2);
        assert_eq!(cfg.bindings["repo"].description, "repo");
        assert!(matches!(
            cfg.bindings["repo"].config_source(),
            Some(ConfigSource::Repo { .. })
        ));
        assert!(matches!(
            cfg.bindings["tool"].config_source(),
            Some(ConfigSource::Global { .. })
        ));
    }

    #[test]
    fn with_a_binding_a_container_path_must_be_its_host_path() {
        let repo = tempdir().unwrap();
        fs::create_dir_all(repo.path().join("data")).unwrap();
        let root = repo.path().to_str().unwrap();
        let binding = "[bindings.x]\ndescription = \"d\"\nfactory = \"m:f\"\n";

        let err = expect_validation_err(
            &parse(&format!(
                "{binding}[workspace]\ncontainer-path = \"/src\"\n"
            )),
            Some(repo.path()),
        );
        let ConfigValidationError::BindingContainerPath { key, .. } = &err else {
            panic!("{err}");
        };
        assert_eq!(key, "workspace.container-path");
        assert!(
            err.to_string()
                .contains("workspace.container-path \"/src\""),
            "{err}"
        );

        let err = expect_validation_err(
            &parse(&format!(
                "{binding}[[workspace.mounts]]\nhost-path = \"data\"\ncontainer-path = \"/data\"\n"
            )),
            Some(repo.path()),
        );
        let ConfigValidationError::BindingContainerPath { key, host, .. } = &err else {
            panic!("{err}");
        };
        assert_eq!(key, "workspace.mounts[0].container-path");
        assert_eq!(host, &repo.path().join("data"));

        // The host path itself, or none at all, is fine.
        parse(&format!(
            "{binding}[workspace]\ncontainer-path = {root:?}\n\
             [[workspace.mounts]]\nhost-path = \"data\"\ncontainer-path = \"{root}/./data\"\n"
        ))
        .validate(Some(repo.path()))
        .expect("the host paths");
        parse(&format!(
            "{binding}[[workspace.mounts]]\nhost-path = \"data\"\n"
        ))
        .validate(Some(repo.path()))
        .expect("defaulted to the host path");
        // Without a binding, a container path is the config's to choose.
        parse(
            "[workspace]\ncontainer-path = \"/src\"\n\
             [[workspace.mounts]]\nhost-path = \"data\"\ncontainer-path = \"/data\"\n",
        )
        .validate(Some(repo.path()))
        .expect("no binding, no rule");
    }

    #[test]
    fn a_mount_without_a_container_path_appears_at_its_host_path() {
        let repo = tempdir().unwrap();
        fs::create_dir_all(repo.path().join("data")).unwrap();
        let cfg = parse("[[workspace.mounts]]\nhost-path = \"data/../data\"\n");
        cfg.validate(Some(repo.path()))
            .expect("valid without a binding");
        let mount = &cfg.workspace.mounts[0];
        assert_eq!(mount.declared_container_path(), None);
        assert_eq!(
            mount.resolved_container_path(repo.path()),
            repo.path().join("data")
        );
        // Serialized, it stays undeclared.
        let again = toml::to_string(&cfg).expect("serializes");
        assert!(!again.contains("container-path"), "{again}");
    }
}

/// A config file's load sets aside what it cannot use, with a warning naming
/// the file and line: a key no table has, from any file, and -- from the
/// global file alone, which every outrig on the machine reads -- a value that
/// does not deserialize.
mod lenient_load {
    use super::*;

    use outrig::config::ConfigWarningKind;

    fn keys(cfg: &Config) -> Vec<&str> {
        cfg.warnings().iter().map(|w| w.key()).collect()
    }

    fn reasons(cfg: &Config) -> Vec<&str> {
        cfg.warnings()
            .iter()
            .map(|w| match w.kind() {
                ConfigWarningKind::InvalidValue { reason, .. } => reason.as_str(),
                other => panic!("expected InvalidValue, got {other:?}"),
            })
            .collect()
    }

    /// The shape of a global config written for a newer outrig, read by this
    /// build: it loads and validates, with one warning per key it does not
    /// know -- a table, a provider's key, and a model's.
    #[test]
    fn a_global_config_for_a_newer_outrig_loads_and_validates() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            r#"
default-model = "fast"

[telemetry]
mode = "record"

[providers.openai]
style        = "chat-completions"
base-url     = "https://api.openai.com/v1"
api-key      = "${OPENAI_API_KEY}"
prompt-cache = "auto"

[models.fast]
provider         = "openai"
identifier       = "gpt-4o-mini"
reasoning-effort = "high"
"#,
        );
        write_repo_cfg(tmp.path(), "");

        let cfg = Config::load(tmp.path(), Some(&global)).expect("it loads and validates");
        assert_eq!(
            keys(&cfg),
            [
                "telemetry",
                "providers.openai.prompt-cache",
                "models.fast.reasoning-effort"
            ],
        );
        for warning in cfg.warnings() {
            assert_eq!(warning.file(), Some(global.as_path()));
            assert_eq!(*warning.kind(), ConfigWarningKind::UnknownKey);
        }
        assert_eq!(
            cfg.warnings()[0].to_string(),
            format!("{}:4: unknown key `telemetry`, ignored", global.display()),
        );
    }

    /// A repo file's warning names the repo file, and the merge keeps both
    /// sides': the global file's first.
    #[test]
    fn each_files_warnings_name_it_and_survive_the_merge() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), "from-global = 1\n");
        write_repo_cfg(tmp.path(), "\nfrom-repo = 1\n");

        let cfg = Config::load_for_build(tmp.path(), Some(&global)).expect("loads");
        let found: Vec<_> = cfg
            .warnings()
            .iter()
            .map(|w| (w.key(), w.file().map(Path::to_path_buf), w.line()))
            .collect();
        assert_eq!(
            found,
            [
                ("from-global", Some(global.clone()), 1),
                (
                    "from-repo",
                    Some(tmp.path().join(".agents/outrig/config.toml")),
                    2,
                ),
            ],
        );
    }

    /// From the global file, a value that does not deserialize is dropped
    /// with the smallest entry that holds it. Here that is a whole provider:
    /// its `style` goes first, and then the table that cannot stand without
    /// it, whose warning says the `style` was ignored rather than missing. The
    /// run's own provider and model are untouched, so the merged config still
    /// validates.
    #[test]
    fn a_global_value_that_does_not_deserialize_is_dropped() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            &format!(
                "default-model = \"fast\"
{PROVIDER_AND_FAST_MODEL}
[providers.newer]
style    = \"openai-responses\"
base-url = \"https://example.com/v1\"
api-key  = \"${{KEY}}\"
"
            ),
        );
        write_repo_cfg(tmp.path(), "");

        let cfg = Config::load(tmp.path(), Some(&global)).expect("loads without the provider");
        assert!(!cfg.providers.contains_key("newer"));
        assert!(cfg.providers.contains_key("openai"));
        assert_eq!(keys(&cfg), ["providers.newer", "providers.newer.style"]);
        let reasons = reasons(&cfg);
        assert_eq!(reasons[0], "its `style` was ignored");
        assert!(
            reasons[1].contains("unknown variant `openai-responses`"),
            "{reasons:?}"
        );
        assert!(
            cfg.warnings()[1]
                .to_string()
                .ends_with("`providers.newer.style` ignored: unknown variant `openai-responses`, expected one of `chat-completions`, `responses`, `messages`"),
            "{}",
            cfg.warnings()[1],
        );
    }

    /// A literal key in the global config is refused as it always was -- the
    /// provider is never loaded -- and its warning, printed on every run, does
    /// not repeat the key, whatever shape it has: bare, behind a shell-style
    /// default, or with a character the error escapes.
    #[test]
    fn a_dropped_api_key_is_not_repeated_in_its_warning() {
        let tmp = tempdir().unwrap();
        for key in [
            "sk-secret-key-123",
            "${KEY:-sk-secret-key-123}",
            "sk-secret\\tkey-123",
        ] {
            let global = write_global_cfg(
                tmp.path(),
                &format!(
                    "[providers.leaky]\nstyle    = \"chat-completions\"\n\
                     base-url = \"https://api.openai.com/v1\"\napi-key  = \"{key}\"\n"
                ),
            );

            let cfg = Config::load_global(&global).expect("loads without the provider");
            assert!(cfg.providers.is_empty());
            let [warning] = cfg.warnings() else {
                panic!("{key}: expected one warning, got {:?}", cfg.warnings());
            };
            assert_eq!(warning.key(), "providers.leaky");
            let shown = warning.to_string();
            assert!(!shown.contains("secret"), "{key}: {shown}");
            assert!(
                shown.ends_with(
                    "`providers.leaky` ignored: api-key is not a \"${VAR}\" reference \
                     (VAR must match ^[A-Z_][A-Z0-9_]*$)"
                ),
                "{shown}"
            );
        }
    }

    /// A global provider's `style = "anthropic"` is rewritten to `"messages"`
    /// in the document before the first deserialize attempt even runs
    /// (`rename_deprecated_styles`), so when a sibling key costs the provider
    /// as a whole -- an `api-key` that is not a `${VAR}` reference, here, same
    /// as `a_dropped_api_key_is_not_repeated_in_its_warning` above -- the
    /// table never survives pruning to be the one this build read `anthropic`
    /// into. The rewrite earns no warning of its own then: only the table's
    /// own `InvalidValue` warning says what happened, and nothing here was
    /// deprecated.
    #[test]
    fn a_discarded_legacy_provider_gets_no_deprecation_warning() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            "[providers.leaky]\nstyle    = \"anthropic\"\n             base-url = \"https://api.anthropic.com\"\napi-key  = \"sk-secret-key-123\"\n",
        );

        let cfg = Config::load_global(&global).expect("loads without the provider");
        assert!(cfg.providers.is_empty());
        let [warning] = cfg.warnings() else {
            panic!("expected one warning, got {:?}", cfg.warnings());
        };
        assert_eq!(warning.key(), "providers.leaky");
        assert!(
            matches!(warning.kind(), ConfigWarningKind::InvalidValue { .. }),
            "got: {:?}",
            warning.kind()
        );
    }

    /// Only the entry whose error quotes an `api-key` gets the redacted reason:
    /// another entry's warning keeps its own, even beside a one-letter key.
    #[test]
    fn another_entrys_reason_is_its_own() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            r#"
[providers.p]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "x"

[models.m]
provider   = "p"
identifier = "x"
max-tokens = "big"
"#,
        );

        let cfg = Config::load_global(&global).expect("loads");
        assert_eq!(keys(&cfg), ["providers.p", "models.m.max-tokens"]);
        assert_eq!(
            reasons(&cfg)[1],
            "invalid type: string \"big\", expected u32",
        );
    }

    /// An array element is named by its index in the file, though an element
    /// before it was dropped first, and a field missing from the file is
    /// called missing.
    #[test]
    fn array_indices_are_the_files_own() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            r#"
[[workspace.mounts]]
container-path = "/a"

[[workspace.mounts]]
host-path      = "/b"
container-path = "/b"

[[workspace.mounts]]
host-path      = "/c"
container-path = "/c"
acess          = "read-write"
"#,
        );

        let cfg = Config::load_global(&global).expect("loads");
        let found: Vec<_> = cfg.warnings().iter().map(|w| (w.key(), w.line())).collect();
        assert_eq!(
            found,
            [
                ("workspace.mounts[0]", 2),
                ("workspace.mounts[2].acess", 12)
            ]
        );
        let ConfigWarningKind::InvalidValue { reason, .. } = cfg.warnings()[0].kind() else {
            panic!("expected InvalidValue, got {:?}", cfg.warnings()[0]);
        };
        assert_eq!(reason, "missing field `host-path`");
        let hosts: Vec<_> = cfg.workspace.mounts.iter().map(|m| m.host_path()).collect();
        assert_eq!(hosts, [Path::new("/b"), Path::new("/c")]);
    }

    /// Only a mount is a record a load drops on its own. Anywhere else a bad
    /// element costs the whole key, a table among strings included: dropping
    /// it alone would leave `sh -c` running the next argument as its script.
    #[test]
    fn a_bad_element_costs_the_whole_list_unless_it_is_a_mount() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            r#"
[images.c]
image-name = "debian"

[images.c.mcp]
sh = { command = ["/bin/sh", "-c", { env = "SCRIPT" }, "printf marker"] }

[sidecars.s]
image = "tools"
args  = ["--a", { x = 1 }, "--b"]

[[sidecars.s.mounts]]
container-path = "/a"
"#,
        );

        let cfg = Config::load_global(&global).expect("loads");
        assert_eq!(
            keys(&cfg),
            [
                "images.c.mcp.sh.command",
                "sidecars.s.args",
                "sidecars.s.mounts[0]"
            ],
        );
        let McpServerSpec::Full { command, .. } = &cfg.images["c"].mcp()["sh"] else {
            panic!(
                "expected the full form, got {:?}",
                cfg.images["c"].mcp()["sh"]
            );
        };
        assert_eq!(*command, None);
        assert!(cfg.sidecars["s"].args.is_empty());
        assert!(cfg.sidecars["s"].mounts.is_empty());
    }

    /// A misspelled required key is set aside as unknown and then reported
    /// missing. A file that fails on it names the misspelling, as a strict
    /// parse did, rather than the key it stood for.
    #[test]
    fn a_failing_entry_names_its_misspelled_key() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), PROVIDER_AND_FAST_MODEL);
        write_repo_cfg(
            tmp.path(),
            "[[workspace.mounts]]\nhost-pth       = \"/a\"\ncontainer-path = \"/a\"\n",
        );
        let err = Config::load_for_build(tmp.path(), Some(&global)).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `host-pth`"),
            "got: {err}"
        );

        let err = Config::load_from_str(
            "[providers.p]\nstyle   = \"chat-completions\"\nbase-ur = \"https://example.com\"\n\
             api-key = \"${KEY}\"\n",
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown field `base-ur`"),
            "got: {err}"
        );
    }

    /// Every unknown key in a table is set aside in one pass, so a file with
    /// thousands of them loads in about the time of one.
    #[test]
    fn a_flood_of_unknown_keys_loads() {
        let mut text = String::from("default-agent = \"coding\"\n");
        for i in 0..5000 {
            text.push_str(&format!("unknown-{i} = 1\n"));
        }
        text.push_str("\n[workspace]\n");
        for i in 0..2000 {
            text.push_str(&format!("unknown-{i} = 1\n"));
        }

        let started = std::time::Instant::now();
        let cfg = Config::load_from_str(&text).expect("loads");
        assert_eq!(cfg.warnings().len(), 7000);
        assert_eq!(cfg.default_agent.as_deref(), Some("coding"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }

    /// `[[providers]]` is an array where a table of providers belongs; the
    /// global load drops it and goes on.
    #[test]
    fn a_global_array_where_a_table_belongs_is_dropped() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            "session-root = \"sessions\"\n\n[[providers]]\nstyle = \"chat-completions\"\n",
        );

        let cfg = Config::load_global(&global).expect("loads without it");
        assert!(cfg.providers.is_empty());
        assert_eq!(cfg.session_root, Some(tmp.path().join("sessions")));
        assert!(
            cfg.warnings().iter().any(|w| w.key() == "providers"),
            "{:?}",
            cfg.warnings()
        );
    }

    /// Smallest means the key when the rest of its table stands, one table of
    /// an array of tables, and the whole key for any other array: an argv
    /// short one argument would run something else.
    #[test]
    fn a_dropped_value_takes_the_smallest_entry_with_it() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            r#"
[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
max-tokens = "plenty"

[images.c]
image-name = "docker.io/library/debian:stable"

[images.c.mcp]
fs = { command = ["mcp-fs", 5] }

[[workspace.mounts]]
host-path      = "/a"
container-path = "/a"

[[workspace.mounts]]
container-path = "/b"
"#,
        );

        let cfg = Config::load_global(&global).expect("loads");
        assert_eq!(
            keys(&cfg),
            [
                "models.fast.max-tokens",
                "images.c.mcp.fs.command",
                "workspace.mounts[1]"
            ],
        );
        assert_eq!(
            cfg.models["fast"].identifier.as_deref(),
            Some("gpt-4o-mini")
        );
        assert_eq!(cfg.models["fast"].max_tokens, None);
        assert_eq!(cfg.workspace.mounts.len(), 1);
        assert_eq!(cfg.workspace.mounts[0].host_path(), Path::new("/a"));
    }

    /// A key set aside can be why a rule fails: a misspelled `provider` leaves
    /// its model with none. The unvalidated loads hand back the warning that
    /// explains it, for a caller to show before the validation error the
    /// validated loads return.
    #[test]
    fn the_unvalidated_loads_keep_the_warning_a_validation_error_needs() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), PROVIDER_AND_FAST_MODEL);
        let typo = r#"
default-model = "typo"

[models.typo]
provder    = "openai"
identifier = "gpt-4o-mini"
"#;
        write_repo_cfg(tmp.path(), typo);
        let file = tmp.path().join("ci.toml");
        fs::write(&file, typo).unwrap();

        for cfg in [
            Config::load_unvalidated(tmp.path(), Some(&global)).expect("parses"),
            Config::load_file_unvalidated(&file, Some(&global)).expect("parses"),
        ] {
            assert_eq!(keys(&cfg), ["models.typo.provder"]);
            let err = expect_validation_err(&cfg, Some(tmp.path()));
            assert!(
                matches!(&err, ConfigValidationError::ModelSourceMissing { .. }),
                "got: {err:?}"
            );
        }
        let err = Config::load(tmp.path(), Some(&global)).unwrap_err();
        assert!(
            matches!(
                expect_load_validation_err(err),
                ConfigValidationError::ModelSourceMissing { .. }
            ),
            "the validated load fails the same rule",
        );
    }

    /// A repo file, or one named by `--config`, sets aside only unknown keys:
    /// the same bad value fails its load, as it always has.
    #[test]
    fn a_repo_value_that_does_not_deserialize_still_fails() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), PROVIDER_AND_FAST_MODEL);
        let bad = r#"
[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"
max-tokens = "plenty"
"#;
        let repo = write_repo_cfg(tmp.path(), bad);
        let err = Config::load_for_build(tmp.path(), Some(&global)).unwrap_err();
        assert_eq!(named_file(&err), repo);
        assert!(
            matches!(in_file_source(err), OutrigError::Config(_)),
            "the repo file's bad value fails its load",
        );

        let file = tmp.path().join("ci.toml");
        fs::write(&file, bad).unwrap();
        let err = Config::load_file_for_build(&file, tmp.path(), Some(&global)).unwrap_err();
        assert_eq!(named_file(&err), file);
        assert!(
            matches!(in_file_source(err), OutrigError::Config(_)),
            "a --config file's bad value fails its load",
        );
    }

    /// `[network]` and the `security` tables set nothing aside, even from the
    /// global file: what they leave out, a container gets.
    #[test]
    fn strict_tables_fail_from_the_global_file_too() {
        let tmp = tempdir().unwrap();
        for body in [
            "[network]\nmode = \"filtr\"\n",
            "[network]\nmod = \"filter\"\n",
            "[network]\ndeny = [{ host = \"example.com\", port = \"https\" }]\n",
            "[images.c]\nimage-name = \"debian\"\n[images.c.security]\ncap-drop = \"ALL\"\n",
            "[sidecars.s]\nimage = \"tools\"\n[sidecars.s.security]\ncap-dorp = [\"ALL\"]\n",
        ] {
            let global = write_global_cfg(tmp.path(), body);
            let err = Config::load_global(&global).expect_err(body);
            assert_eq!(named_file(&err), global, "{body}");
            assert!(
                matches!(in_file_source(err), OutrigError::Config(_)),
                "{body}: a strict table sets nothing aside",
            );
        }
    }

    /// A syntax error leaves nothing to read, so it fails even the global
    /// file: running without it would drop every provider and any
    /// `[network]` policy.
    #[test]
    fn a_syntax_error_fails_the_global_file() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            "[providers.openai\nstyle = \"chat-completions\"\n",
        );
        let err = Config::load_global(&global).unwrap_err();
        assert_eq!(named_file(&err), global);
        assert!(
            matches!(in_file_source(err), OutrigError::Config(_)),
            "a syntax error leaves nothing to read",
        );
    }

    /// A misquoted name is still the error it was, hint and all, from either
    /// file: setting its stray key aside would leave a nameless half-entry.
    #[test]
    fn a_misquoted_name_still_fails_the_global_file() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(
            tmp.path(),
            "[models.opus-4.7]\nprovider = \"openai\"\nidentifier = \"x\"\n",
        );
        let err = Config::load_global(&global).unwrap_err();
        assert_eq!(named_file(&err), global);
        assert!(
            matches!(in_file_source(err), OutrigError::ConfigDottedKey { .. }),
            "the hint survives the file's name",
        );
    }
}

/// #413: a load reads up to two files -- the global config, and the repo
/// config or a `--config` file -- and the faults they are refused for are
/// described in words that say nothing about which file was read: a TOML
/// excerpt quotes a line and a column, and the repo-only rules say "repo
/// config". Every such error names the file it is about.
mod errors_name_their_file {
    use super::*;

    /// A table header that never closes: a syntax error wherever the text came
    /// from, and the one the reader cannot place without the file name.
    const UNCLOSED_TABLE: &str = "[images.named\nimage-name = \"debian\"\n";

    /// A key only the operator's file may set, which fails the repo-only rules
    /// rather than the parse.
    const REPO_FORBIDDEN: &str = "[network]\ndefault = \"deny\"\n";

    #[test]
    fn a_syntax_error_names_the_global_file() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), UNCLOSED_TABLE);

        let err = Config::load(tmp.path(), Some(&global)).unwrap_err();
        assert_eq!(named_file(&err), global);
        let message = err.to_string();
        assert!(
            message.starts_with(&format!("{}: TOML parse error", global.display())),
            "the excerpt follows the file it was read from, got: {message}",
        );
    }

    #[test]
    fn a_syntax_error_names_the_repo_file() {
        let tmp = tempdir().unwrap();
        let repo = write_repo_cfg(tmp.path(), UNCLOSED_TABLE);

        let err = Config::load(tmp.path(), None).unwrap_err();
        assert_eq!(named_file(&err), repo);
        assert!(err.to_string().contains("TOML parse error"), "got: {err}");
    }

    #[test]
    fn a_syntax_error_names_the_config_file() {
        let tmp = tempdir().unwrap();
        let named = tmp.path().join("ci/outrig.toml");
        fs::create_dir_all(named.parent().unwrap()).unwrap();
        fs::write(&named, UNCLOSED_TABLE).unwrap();

        let err = Config::load_file(&named, tmp.path(), None).unwrap_err();
        assert_eq!(named_file(&err), named);
        assert!(err.to_string().contains("TOML parse error"), "got: {err}");
    }

    /// The point of naming the file: with a broken file on each side in turn,
    /// the name moves with the fault instead of the reader guessing.
    #[test]
    fn the_file_named_is_the_one_at_fault() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), UNCLOSED_TABLE);
        let repo = write_repo_cfg(tmp.path(), "[images.named]\nimage-name = \"debian\"\n");

        let err = Config::load(tmp.path(), Some(&global)).unwrap_err();
        assert_eq!(named_file(&err), global);

        let global = write_global_cfg(tmp.path(), PROVIDER_AND_FAST_MODEL);
        write_repo_cfg(tmp.path(), UNCLOSED_TABLE);

        let err = Config::load(tmp.path(), Some(&global)).unwrap_err();
        assert_eq!(named_file(&err), repo);
    }

    /// The repo-only rules speak of "the repo config", which is the repo's own
    /// file or the one `--config` named; the error says which.
    #[test]
    fn a_repo_only_rule_names_the_file_that_broke_it() {
        let tmp = tempdir().unwrap();
        let repo = write_repo_cfg(tmp.path(), REPO_FORBIDDEN);

        let err = Config::load(tmp.path(), None).unwrap_err();
        assert_eq!(named_file(&err), repo);
        assert_eq!(
            err.to_string(),
            format!(
                "{}: repo config may set [network].mode only; [network].default belongs in \
                 global config",
                repo.display()
            ),
        );

        let tmp = tempdir().unwrap();
        let named = tmp.path().join("ci.toml");
        fs::write(&named, REPO_FORBIDDEN).unwrap();

        let err = Config::load_file(&named, tmp.path(), None).unwrap_err();
        assert_eq!(named_file(&err), named);
        assert!(
            matches!(
                in_file_source(err),
                OutrigError::ConfigValidation(ConfigValidationError::RepoNetworkPolicy {
                    key: "default"
                })
            ),
            "the rule is the one the repo file broke",
        );
    }

    /// A rule of the *merged* config is nobody's file: the two halves are
    /// equally answerable for a model whose provider the other was to declare,
    /// so no file is named rather than one being blamed.
    #[test]
    fn a_merged_rule_names_no_file() {
        let tmp = tempdir().unwrap();
        write_repo_cfg(
            tmp.path(),
            "[models.fast]\nprovider = \"absent\"\nidentifier = \"gpt-4o-mini\"\n",
        );

        let err = Config::load(tmp.path(), None).unwrap_err();
        assert!(
            matches!(
                err,
                OutrigError::ConfigValidation(ConfigValidationError::UnknownModelProvider { .. })
            ),
            "got: {err:?}",
        );
    }
}

/// #444: a repo config file may reference only the host variables the global
/// config's `[repo] env-allow` lists. Every refusal here comes from a file
/// load, because only a load records, on each image, the kind of file that
/// declared it.
mod repo_env_allow {
    use super::*;

    use outrig::config::ConfigWarningKind;

    const LIST_GITHUB: &str = "[repo]\nenv-allow = [\"GITHUB_TOKEN\"]\n";

    /// A build-from-Dockerfile image `dev` whose `build-args` are `build_args`
    /// (an inline table), beside the Dockerfile it names.
    fn write_build_arg_repo(root: &Path, build_args: &str) {
        write_repo_cfg(
            root,
            &format!(
                "[images.dev]\ndockerfile = \"Dockerfile\"\ncontext = \".\"\n\
                 build-args = {build_args}\n"
            ),
        );
        fs::write(root.join("Dockerfile"), "FROM scratch\n").unwrap();
    }

    /// The repo config under `root` -- and `file`, which the caller has given
    /// the same text -- through each of the six loaders, as `(name, result)`.
    fn every_loader(
        root: &Path,
        file: &Path,
        global: Option<&Path>,
    ) -> Vec<(&'static str, outrig::error::Result<Config>)> {
        vec![
            ("load", Config::load(root, global)),
            (
                "load_for_run",
                Config::load_for_run(root, global, None, None),
            ),
            ("load_for_build", Config::load_for_build(root, global)),
            ("load_file", Config::load_file(file, root, global)),
            (
                "load_file_for_run",
                Config::load_file_for_run(file, root, global, None, None),
            ),
            (
                "load_file_for_build",
                Config::load_file_for_build(file, root, global),
            ),
        ]
    }

    /// The issue's first case. `build-args = { X = "${VAR}" }` in a repo file,
    /// with nothing listed, is refused by every loader -- `--config` included
    /// -- naming the image, the key, the variable, and the file that declared
    /// it.
    #[test]
    fn a_repo_build_arg_reference_off_the_list_is_refused() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), "");
        write_build_arg_repo(tmp.path(), r#"{ GH = "${GITHUB_TOKEN}" }"#);
        let repo_file = tmp.path().join(".agents/outrig/config.toml");
        let file = tmp.path().join("ci.toml");
        fs::copy(&repo_file, &file).unwrap();

        for (loader, result) in every_loader(tmp.path(), &file, Some(&global)) {
            let declared = if loader.starts_with("load_file") {
                &file
            } else {
                &repo_file
            };
            let err = result.expect_err(loader);
            assert_eq!(
                err.to_string(),
                format!(
                    "repo config may not reference ${{GITHUB_TOKEN}} in image \"dev\" \
                     build-arg \"GH\" (declared in {declared:?}): list \"GITHUB_TOKEN\" in \
                     [repo] env-allow in global config to allow it"
                ),
                "{loader}",
            );
            let validation = expect_load_validation_err(err);
            assert!(
                matches!(
                    &validation,
                    ConfigValidationError::RepoBuildArgRef { image, key, var, declared_in, .. }
                        if image == "dev"
                            && key == "GH"
                            && var == "GITHUB_TOKEN"
                            && declared_in.as_deref() == Some(declared.as_path())
                ),
                "{loader}: got {validation:?}",
            );
        }
    }

    /// The issue's second case, in each shape an `[images.<n>.mcp]` entry with
    /// an environment takes: exec-stdio in the primary, exec-stdio in a named
    /// sidecar, and entrypoint-stdio in an anonymous one. The error also names
    /// the server.
    #[test]
    fn a_repo_mcp_env_reference_off_the_list_is_refused() {
        for (server, entry, key, var) in [
            (
                "fetch",
                r#"{ command = ["fetch"], env = { PLAIN = "x", TOKEN = "Bearer ${FETCH_TOKEN}" } }"#,
                "TOKEN",
                "FETCH_TOKEN",
            ),
            (
                "fs",
                r#"{ command = ["fs"], sidecar = "tools", env = { K = "${SIDE_SECRET}" } }"#,
                "K",
                "SIDE_SECRET",
            ),
            (
                "serve",
                r#"{ image = "ghcr.io/example/mcp-fetch:2", env = { T = "${ENTRY_SECRET}" } }"#,
                "T",
                "ENTRY_SECRET",
            ),
        ] {
            let tmp = tempdir().unwrap();
            let global = write_global_cfg(tmp.path(), "");
            write_repo_cfg(
                tmp.path(),
                &format!(
                    "[sidecars.tools]\nimage = \"mcp-tools\"\n\n\
                     [images.dev]\nimage-name = \"docker.io/library/debian\"\n\n\
                     [images.dev.mcp]\nshort = [\"bin\"]\n{server} = {entry}\n"
                ),
            );

            let err =
                expect_load_validation_err(Config::load(tmp.path(), Some(&global)).unwrap_err());
            assert!(
                matches!(
                    &err,
                    ConfigValidationError::RepoMcpEnvRef {
                        image, server: s, key: k, var: v, declared_in: Some(_), ..
                    } if image == "dev" && s == server && k == key && v == var
                ),
                "{server}: got {err:?}",
            );
            assert!(
                err.to_string().contains(&format!(
                    "in image \"dev\" mcp server \"{server}\" env key \"{key}\""
                )),
                "{server}: got {err}",
            );
        }
    }

    /// A listed variable loads as it did before the rule, the reference kept
    /// for the call site that resolves it; a second variable beside it that is
    /// not listed is still refused.
    #[test]
    fn a_listed_variable_loads_and_an_unlisted_one_beside_it_does_not() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), LIST_GITHUB);

        write_build_arg_repo(tmp.path(), r#"{ GH = "${GITHUB_TOKEN}" }"#);
        let cfg = Config::load(tmp.path(), Some(&global)).expect("a listed build-arg loads");
        assert_eq!(
            cfg.images["dev"].build_args()["GH"],
            EnvValue::EnvRef("GITHUB_TOKEN".to_string()),
        );
        assert_eq!(cfg.repo.env_allow(), ["GITHUB_TOKEN"]);

        write_repo_cfg(
            tmp.path(),
            "[images.dev]\nimage-name = \"debian\"\n\n[images.dev.mcp]\n\
             srv = { command = [\"srv\"], env = { T = \"${GITHUB_TOKEN}\" } }\n",
        );
        let cfg = Config::load(tmp.path(), Some(&global)).expect("a listed MCP env loads");
        assert_eq!(
            cfg.images["dev"].mcp()["srv"].env()["T"],
            EnvValue::EnvRef("GITHUB_TOKEN".to_string()),
        );

        write_build_arg_repo(
            tmp.path(),
            r#"{ GH = "${GITHUB_TOKEN}", AWS = "${AWS_SECRET_ACCESS_KEY}" }"#,
        );
        let err = expect_load_validation_err(Config::load(tmp.path(), Some(&global)).unwrap_err());
        assert!(
            matches!(
                &err,
                ConfigValidationError::RepoBuildArgRef { key, var, .. }
                    if key == "AWS" && var == "AWS_SECRET_ACCESS_KEY"
            ),
            "got: {err:?}",
        );
    }

    #[test]
    fn every_embedded_variable_must_be_listed() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), LIST_GITHUB);
        write_build_arg_repo(tmp.path(), r#"{ GH = "a-${X}-${GITHUB_TOKEN}-${Y}-${X}" }"#);
        let err = expect_load_validation_err(Config::load(tmp.path(), Some(&global)).unwrap_err());
        assert!(
            matches!(&err, ConfigValidationError::RepoBuildArgRef { var, .. } if var == "X, Y"),
            "{err:?}"
        );
        assert!(err.to_string().contains("reference ${X}, ${Y}"), "{err}");
        assert!(err.to_string().contains("list \"X\", \"Y\""), "{err}");
        let global = write_global_cfg(
            tmp.path(),
            "[repo]\nenv-allow = [\"GITHUB_TOKEN\", \"X\", \"Y\"]\n",
        );
        Config::load(tmp.path(), Some(&global)).expect("every reference is listed");
    }

    /// Escaped reference openers name no host variable and need no entry.
    #[test]
    fn literals_and_non_references_need_no_entry() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), "");
        write_repo_cfg(
            tmp.path(),
            r#"
[images.dev]
dockerfile = "Dockerfile"
context    = "."
build-args = { NODE_VERSION = "20", LOWER = "$${lower}", EMBEDDED = "pre-$${X}-post", BARE = "$FOO" }

[images.dev.mcp]
fetch = { command = ["fetch"], env = { CARGO_HOME = "/workspace/.cargo", LOWER = "$${lower}" } }
"#,
        );
        fs::write(tmp.path().join("Dockerfile"), "FROM scratch\n").unwrap();

        Config::load(tmp.path(), Some(&global)).expect("literals are not references");
    }

    /// The rule is about what a repo file may name. The operator's own global
    /// config names what it likes -- but a repo image of the same name replaces
    /// the whole entry, references included, so what it then holds is the
    /// repo's.
    #[test]
    fn a_global_configs_own_references_need_no_entry_but_a_repo_replacement_does() {
        let tmp = tempdir().unwrap();
        let gdir = tmp.path().join("global");
        fs::create_dir_all(&gdir).unwrap();
        fs::write(gdir.join("Dockerfile"), "FROM scratch\n").unwrap();
        let global = write_global_cfg(
            &gdir,
            r#"
[images.shared]
dockerfile = "Dockerfile"
context    = "."
build-args = { T = "${OPERATOR_SECRET}" }

[images.shared-mcp]
image-name = "docker.io/library/debian"

[images.shared-mcp.mcp]
srv = { command = ["srv"], env = { K = "${OPERATOR_SECRET}" } }
"#,
        );
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        write_repo_cfg(&repo, "");

        let cfg = Config::load(&repo, Some(&global)).expect("the operator's own references load");
        let secret = EnvValue::EnvRef("OPERATOR_SECRET".to_string());
        assert_eq!(cfg.images["shared"].build_args()["T"], secret);
        assert_eq!(cfg.images["shared-mcp"].mcp()["srv"].env()["K"], secret);

        fs::write(repo.join("Dockerfile"), "FROM scratch\n").unwrap();
        write_repo_cfg(
            &repo,
            "[images.shared]\ndockerfile = \"Dockerfile\"\ncontext = \".\"\n\
             build-args = { T = \"${OPERATOR_SECRET}\" }\n",
        );
        let err = expect_load_validation_err(Config::load(&repo, Some(&global)).unwrap_err());
        assert!(
            matches!(
                &err,
                ConfigValidationError::RepoBuildArgRef { image, .. } if image == "shared"
            ),
            "got: {err:?}",
        );
    }

    /// `source` says where an image's paths came from, and `set_build_paths`
    /// and `set_image_name` clear it. Who wrote the references in `build-args`
    /// and `mcp` is not that, so an embedder that loads, rewrites an image's
    /// paths, and then validates does not turn the repo's references into a
    /// hand-built entry's.
    #[test]
    fn rewriting_a_loaded_images_paths_does_not_exempt_it() {
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), "");

        write_build_arg_repo(tmp.path(), r#"{ GH = "${GITHUB_TOKEN}" }"#);
        let mut cfg = Config::load_unvalidated(tmp.path(), Some(&global))
            .expect("the load alone refuses no reference");
        let image = cfg.images.get_mut("dev").unwrap();
        image.set_build_paths("Dockerfile", ".");
        assert!(
            image.config_source().is_none(),
            "the setter forgot the file"
        );
        let err = expect_load_validation_err(cfg.validate(Some(tmp.path())).unwrap_err());
        assert!(
            matches!(
                &err,
                ConfigValidationError::RepoBuildArgRef {
                    declared_in: None,
                    ..
                }
            ),
            "got: {err:?}",
        );

        write_repo_cfg(
            tmp.path(),
            "[images.dev]\nimage-name = \"debian\"\n\n[images.dev.mcp]\n\
             srv = { command = [\"srv\"], env = { K = \"${SECRET}\" } }\n",
        );
        let mut cfg = Config::load_unvalidated(tmp.path(), Some(&global))
            .expect("the load alone refuses no reference");
        let image = cfg.images.get_mut("dev").unwrap();
        image.set_image_name("ubuntu");
        assert!(
            image.config_source().is_none(),
            "the setter forgot the file"
        );
        let err = expect_load_validation_err(cfg.validate(Some(tmp.path())).unwrap_err());
        assert!(
            matches!(
                &err,
                ConfigValidationError::RepoMcpEnvRef {
                    declared_in: None,
                    ..
                }
            ),
            "got: {err:?}",
        );
    }

    /// The boundary, on record: an image no file declared -- read by
    /// `Config::load_from_str`, or built by hand -- is the caller's own, so it
    /// is not held to the list, and `validate_as_repo`, a rule of one file,
    /// says nothing about references.
    #[test]
    fn an_image_no_file_declared_is_not_held_to_the_list() {
        let cfg = parse(
            "[images.dev]\nimage-name = \"debian\"\n\n[images.dev.mcp]\n\
             srv = { command = [\"srv\"], env = { K = \"${SECRET}\" } }\n",
        );
        assert!(cfg.images["dev"].config_source().is_none());
        cfg.validate(None).expect("an unstamped image is exempt");
        cfg.validate_as_repo()
            .expect("a repo file's references are validate's rule");

        let mut image = ImageConfig::from_dockerfile("Dockerfile", ".");
        image
            .build_args_mut()
            .insert("T".to_string(), EnvValue::EnvRef("SECRET".to_string()));
        let mut cfg = Config::default();
        cfg.images.insert("dev".to_string(), image);
        cfg.validate(None)
            .expect("a hand-built image is its builder's own");
    }

    /// Only the operator's file says what a repo file may reference, so a repo
    /// file declaring the list is refused whatever it holds -- an empty list
    /// too, which still touches the policy -- before any reference is read.
    #[test]
    fn a_repo_file_may_not_declare_the_list() {
        for body in [
            "[repo]\nenv-allow = [\"GITHUB_TOKEN\"]\n",
            "[repo]\nenv-allow = []\n",
        ] {
            let tmp = tempdir().unwrap();
            write_repo_cfg(tmp.path(), body);

            let err = expect_load_validation_err(Config::load(tmp.path(), None).unwrap_err());
            assert!(
                matches!(
                    err,
                    ConfigValidationError::RepoGlobalOnlyKey {
                        key: "[repo].env-allow"
                    }
                ),
                "{body}: got {err:?}",
            );
            assert_eq!(
                err.to_string(),
                "repo config may not set [repo].env-allow; it belongs in global config",
            );
        }

        let tmp = tempdir().unwrap();
        write_repo_cfg(tmp.path(), "[repo]\n");
        Config::load(tmp.path(), None).expect("a `[repo]` table that declares nothing is fine");
    }

    /// `merge` is infallible, so it must be unable to apply a list a repo side
    /// carries -- a hand-built value that never met `validate_as_repo`.
    #[test]
    fn merge_never_reads_the_list_from_the_repo_side() {
        let mut repo = Config::default();
        repo.repo.set_env_allow(["GITHUB_TOKEN"]);
        assert!(
            repo.validate_as_repo().is_err(),
            "the repo value really declares it",
        );

        let merged = merge(Config::default(), repo.clone());
        assert!(merged.repo.env_allow().is_empty());

        let merged = merge(parse("[repo]\nenv-allow = [\"HTTPS_PROXY\"]\n"), repo);
        assert_eq!(merged.repo.env_allow(), ["HTTPS_PROXY"]);
    }

    /// The global file reads leniently, so an `env-allow` that does not
    /// deserialize is set aside with a warning rather than failing every repo
    /// on the machine. That leaves the list empty and every reference refused:
    /// a mistake there narrows access and never widens it. The load returns the
    /// warning and the refusal comes from the validation after it, the order
    /// the CLI prints them in, so the warning explains the refusal.
    #[test]
    fn an_env_allow_that_does_not_deserialize_is_set_aside_and_refuses_everything() {
        for (body, key) in [
            ("[repo]\nenv-allow = \"GITHUB_TOKEN\"\n", "repo.env-allow"),
            ("[repo]\nenv-allow = [\"github_token\"]\n", "repo.env-allow"),
            (
                "[repo]\nenv-allow = [\"${GITHUB_TOKEN}\"]\n",
                "repo.env-allow",
            ),
            ("[repo]\nenv-allow = [\"GITHUB_*\"]\n", "repo.env-allow"),
            (
                "[repo]\nenv-allow = [\"GITHUB_TOKEN\", 5]\n",
                "repo.env-allow",
            ),
            ("[repo]\nenv-alow = [\"GITHUB_TOKEN\"]\n", "repo.env-alow"),
        ] {
            let tmp = tempdir().unwrap();
            let global = write_global_cfg(tmp.path(), body);
            write_build_arg_repo(tmp.path(), r#"{ GH = "${GITHUB_TOKEN}" }"#);

            let cfg = Config::load_unvalidated(tmp.path(), Some(&global))
                .unwrap_or_else(|e| panic!("{body}: the load must go on: {e}"));
            let keys: Vec<&str> = cfg.warnings().iter().map(|w| w.key()).collect();
            assert_eq!(keys, [key], "{body}");
            assert!(cfg.repo.env_allow().is_empty(), "{body}");

            let err = expect_load_validation_err(cfg.validate(Some(tmp.path())).unwrap_err());
            assert!(
                matches!(err, ConfigValidationError::RepoBuildArgRef { .. }),
                "{body}: got {err:?}",
            );
        }

        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), "[repo]\nenv-allow = [\"github_token\"]\n");
        let cfg = Config::load_global(&global).unwrap();
        assert!(
            matches!(
                cfg.warnings()[0].kind(),
                ConfigWarningKind::InvalidValue { reason, .. }
                    if reason == "env-allow entry \"github_token\" is not a variable name \
                                  (must match ^[A-Z_][A-Z0-9_]*$)"
            ),
            "got: {:?}",
            cfg.warnings()[0],
        );
        assert!(
            toml::from_str::<Config>("[repo]\nenv-allow = [\"github_token\"]\n").is_err(),
            "the type itself stays strict",
        );
    }

    /// The list is serialized state: a config written out and read back holds
    /// the same one, and an absent list writes no `[repo]` table at all.
    #[test]
    fn the_list_round_trips_and_an_absent_one_is_not_written() {
        let cfg = parse("[repo]\nenv-allow = [\"GITHUB_TOKEN\", \"HTTPS_PROXY\"]\n");
        assert_eq!(cfg.repo.env_allow(), ["GITHUB_TOKEN", "HTTPS_PROXY"]);

        let text = toml::to_string(&cfg).expect("config serializes");
        assert!(
            text.contains("[repo]\nenv-allow = [\"GITHUB_TOKEN\", \"HTTPS_PROXY\"]"),
            "got: {text}",
        );
        assert_eq!(parse(&text).repo, cfg.repo);

        let text = toml::to_string(&Config::default()).expect("config serializes");
        assert!(!text.contains("repo"), "got: {text}");
    }
}

/// `[images.<n>.mcp]`'s `url` entry: a streamable-HTTP server the host dials, in no container.
mod mcp_url {
    use super::*;

    fn dev(entry: &str) -> Config {
        parse(&format!(
            "[images.dev]\nimage-name = \"docker.io/library/debian\"\n\n\
             [images.dev.mcp]\n{entry}\n"
        ))
    }

    /// Every key a `url` entry takes parses, and the entry validates.
    #[test]
    fn a_url_entry_parses_with_its_keys() {
        let cfg = dev(
            r#"docs = { url = "https://docs.example.test/mcp", headers = { X-Token = "${TOKEN}", X-Team = "core" }, trust-anchor = "ca.pem", trust = "only", allow-stateless = false, call-timeout-secs = 30 }"#,
        );
        cfg.validate(None).expect("a url entry validates");
        let spec = &cfg.images["dev"].mcp()["docs"];
        assert!(spec.is_url() && !spec.is_placed() && !spec.has_command());
        assert_eq!(spec.url(), Some("https://docs.example.test/mcp"));
        assert_eq!(
            spec.headers()["X-Token"],
            EnvValue::EnvRef("TOKEN".to_string())
        );
        assert_eq!(spec.trust_anchor(), Some(Path::new("ca.pem")));
        assert_eq!(spec.trust(), outrig::config::McpTrust::Only);
        assert_eq!(
            (spec.allow_stateless(), spec.call_timeout_secs()),
            (Some(false), Some(30))
        );
    }

    /// A `url` entry takes no key of a server run in a container, and an entry with no `url`
    /// takes none of the keys only a `url` entry does.
    #[test]
    fn a_url_entry_takes_no_container_key() {
        for (entry, key, without_url) in [
            (
                r#"docs = { url = "https://d.test/mcp", command = ["x"] }"#,
                "command",
                false,
            ),
            (
                r#"docs = { url = "https://d.test/mcp", image = "i" }"#,
                "image",
                false,
            ),
            (
                r#"docs = { url = "https://d.test/mcp", env = { A = "b" } }"#,
                "env",
                false,
            ),
            (
                r#"docs = { command = ["x"], headers = { A = "b" } }"#,
                "headers",
                true,
            ),
            (
                r#"docs = { command = ["x"], trust = "only" }"#,
                "trust",
                true,
            ),
        ] {
            let err = expect_validation_err(&dev(entry), None);
            assert!(
                matches!(
                    &err,
                    ConfigValidationError::McpUrlConflict { key: k, without_url: w, .. }
                        if *k == key && *w == without_url
                ),
                "{entry}: got {err:?}"
            );
            assert!(err.to_string().contains(&format!("`{key}`")), "{err}");
        }
    }

    /// A `${VAR}` in a repository's `url` entry's headers is held to `[repo] env-allow`, as one in
    /// `env` is: off the list it is refused at load, naming the header; listed, it loads.
    #[test]
    fn a_repo_header_reference_off_the_list_is_refused() {
        let repo = |tmp: &Path| {
            write_repo_cfg(
                tmp,
                "[images.dev]\nimage-name = \"docker.io/library/debian\"\n\n\
                 [images.dev.mcp]\n\
                 docs = { url = \"https://d.test/mcp\", headers = { X-Token = \"Bearer ${DOCS_TOKEN}\" } }\n",
            );
        };
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), "");
        repo(tmp.path());
        let err = expect_load_validation_err(Config::load(tmp.path(), Some(&global)).unwrap_err());
        assert!(
            matches!(
                &err,
                ConfigValidationError::RepoMcpHeaderRef {
                    server, header, var, declared_in: Some(file), ..
                } if server == "docs" && header == "X-Token" && var == "DOCS_TOKEN"
                    && file.ends_with(".agents/outrig/config.toml")
            ),
            "got {err:?}"
        );
        assert!(err.to_string().contains("config.toml"), "{err}");
        let tmp = tempdir().unwrap();
        let global = write_global_cfg(tmp.path(), "[repo]\nenv-allow = [\"DOCS_TOKEN\"]\n");
        repo(tmp.path());
        Config::load(tmp.path(), Some(&global)).expect("a listed header reference loads");
    }

    /// A `url` entry is placed in no container: the plan holds it as dialed, it is not among the
    /// servers the primary runs, and it shadows an image label's entry of its name.
    #[test]
    fn a_url_entry_is_planned_as_dialed() {
        use outrig::container::sidecar::{Placement, merge_primary_labels, plan_from_config};

        let cfg = dev(r#"docs = { url = "https://d.test/mcp" }"#);
        let mut plan = plan_from_config(&cfg, &cfg.images["dev"]);
        assert_eq!(plan.servers["docs"].placement, Placement::Url);
        merge_primary_labels(
            &mut plan,
            [("docs".to_string(), McpServerSpec::exec(["label-docs"]))].into(),
        );
        assert_eq!(plan.servers["docs"].placement, Placement::Url);
        assert!(plan.sidecars.is_empty());
    }
}

#[test]
fn host_python_is_global_only_and_relative_to_its_config_file() {
    use std::path::Path;
    let root = tempfile::tempdir().unwrap();
    let global_path = root.path().join("config.toml");
    std::fs::write(&global_path, "[host]\npython = './venv/bin/python'\n").unwrap();
    let global = Config::load_global(&global_path).unwrap();
    assert_eq!(
        global.host.python(),
        Some(root.path().join("venv/bin/python").as_path())
    );
    let repo = parse("[host]\npython = '/repo/evil'\n");
    let error = repo.validate_as_repo().unwrap_err().to_string();
    assert!(error.contains("[host].python"), "{error}");
    assert_eq!(
        merge(global, repo).host.python(),
        Some(root.path().join("venv/bin/python").as_path())
    );
    let repo = parse("[host]\npython = '/repo/evil'\n");
    assert_eq!(merge(Config::default(), repo).host.python(), None);
    assert_eq!(
        parse("[host]\npython = '/absolute/python'\n").host.python(),
        Some(Path::new("/absolute/python"))
    );
    assert!(Config::load_from_str("[host]\npython = 42\n").is_err());
}

#[test]
fn host_python_is_not_silently_dropped_from_a_global_file_or_allowed_in_a_repo_file() {
    let root = tempfile::tempdir().unwrap();
    let global = root.path().join("global.toml");
    std::fs::write(&global, "[host]\npython = 42\n").unwrap();
    assert!(Config::load_global(&global).is_err());
    let repo_cfg = root.path().join(".agents/outrig/config.toml");
    std::fs::create_dir_all(repo_cfg.parent().unwrap()).unwrap();
    std::fs::write(&repo_cfg, "[host]\npython = './untrusted'\n").unwrap();
    let error = Config::load_unvalidated(root.path(), None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("[host].python"), "{error}");
}

#[test]
fn a_global_host_python_name_is_kept_for_path_search_at_launch() {
    let root = tempfile::tempdir().unwrap();
    let global = root.path().join("config.toml");
    std::fs::write(&global, "[host]\npython = 'python3'\n").unwrap();
    let cfg = Config::load_global(&global).unwrap();
    assert_eq!(cfg.host.python(), Some(std::path::Path::new("python3")));
    assert_eq!(
        merge(cfg, Config::default()).host.python(),
        Some(std::path::Path::new("python3"))
    );
}
