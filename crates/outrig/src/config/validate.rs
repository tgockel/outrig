//! Cross-reference validation for a merged `Config`. Mirrors the rules in
//! `doc/reference/config.md`'s "Validation rules" section.
//!
//! Two entry points, because two kinds of rule live here. [`validate`] runs on
//! the *merged* config and checks that it hangs together. [`validate_as_repo`]
//! runs on a single *unmerged* repo file and checks what that file was allowed
//! to say on its own -- a question the merged value mostly cannot answer, since
//! the merge has by then taken each global-only key from the global side and
//! replaced any global provider a repo entry shadowed, with no record of which
//! file won. An image-config is the exception: it records whether a repo file
//! declared it, which is what lets [`validate`] hold that file's `${VAR}`
//! references to the global config's `[repo] env-allow`.
//!
//! `api-key` syntax is enforced at parse time by `super::api_key`; this module
//! only checks cross-references, MCP server-name shape, and disk-existence of
//! config-declared paths.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use thiserror::Error;

use super::{
    Agent, ApiStyle, Binding, CHILDREN_MAX_CEILING, Config, EnvValue, HOST_GRACE_SECS_CEILING,
    ImageConfig, ImageSourceRef, LlmProvider, MCP_CALL_TIMEOUT_SECS_CEILING,
    MODEL_CONCURRENCY_MAX_CEILING, McpServerSpec, Model, ModelSourceRef, NetworkMode,
    PRIMARY_VIEW_ADDED_CAPS, PRIMARY_VIEW_DEFAULT_CAPS, REQUEST_TIMEOUT_SECS_CEILING,
    REQUESTS_MAX_CEILING, RETRY_BUDGET_SECS_CEILING, SERVICE_RESULT_MAX_CEILING_BYTES,
    SERVICE_RESULT_MAX_FLOOR_BYTES, SUBAGENT_DEPTH_MAX_CEILING, SUBAGENT_WIDTH_MAX_CEILING,
    Selection, TOOL_CALL_MAX_LIMIT, TOOL_RESULT_MAX_CEILING_BYTES, TOOL_RESULT_MAX_FLOOR_BYTES,
    canonical_capability_name, is_env_key, lexical, normalize_capability_name,
};

/// Renders the trailing `(declared in <file>)` note, or nothing when the entry
/// records no source. Kept out of the `#[error]` strings so an unrecorded
/// source prints no clause rather than a `None`.
fn declared_in_clause(declared_in: &Option<PathBuf>) -> String {
    declared_in
        .as_ref()
        .map_or_else(String::new, |p| format!(" (declared in {p:?})"))
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConfigValidationError {
    /// Resource declaration, authority or visibility contract violation.
    #[error("{0}")]
    Resource(String),
    #[error("default-image {name:?} does not match any [images.<name>]")]
    UnknownDefaultImage { name: String },

    #[error("default-agent {name:?} does not match any [agents.<name>]")]
    UnknownDefaultAgent { name: String },

    #[error("default-model {name:?} does not match any [models.<name>]")]
    UnknownDefaultModel { name: String },

    #[error("agent {agent:?} has model={model:?} which does not match any [models.<name>]")]
    UnknownAgentModel { agent: String, model: String },

    #[error("agent {agent:?} omits 'model' and no top-level 'default-model' is set")]
    AgentMissingModel { agent: String },

    #[error(
        "agent {agent:?} has image={image:?} which does not match any \
         [images.<name>]"
    )]
    UnknownAgentImage { agent: String, image: String },

    #[error(
        "model {model:?} has provider={provider:?} which does not match any \
         [providers.<name>]"
    )]
    UnknownModelProvider { model: String, provider: String },

    #[error(
        "image {image:?} has invalid mcp server name {server:?} \
         (must match ^[a-zA-Z][a-zA-Z0-9_-]*$)"
    )]
    InvalidMcpServerName { image: String, server: String },

    #[error(
        "image {image:?} declares mcp server {server:?}, but that name is reserved \
         for OutRig's built-in tools; its tools would collide with `{server}__*`"
    )]
    ReservedMcpServerName { image: String, server: String },

    #[error("image {image:?} mcp server {server:?} has empty command")]
    EmptyMcpCommand { image: String, server: String },

    /// `image` can't key a build image's block, for `reason`. The message is
    /// built from `reason`; it is not a `source`, since its text would print
    /// twice wherever an error chain is shown.
    #[error("image {image:?}: {reason}")]
    #[non_exhaustive]
    BuildImageNameInvalid {
        image: String,
        reason: BuildImageNameError,
    },

    #[error("image {image:?}: neither `image-name` nor `dockerfile`+`context` is set")]
    ImageSourceMissing { image: String },

    #[error(
        "image {image:?}: conflicting fields {fields:?} -- set either `image-name` \
         or `dockerfile`+`context`, not both"
    )]
    ImageSourceConflict {
        image: String,
        fields: Vec<&'static str>,
    },

    #[error("image {image:?}: `image-name` must not be empty")]
    ImageNameEmpty { image: String },

    #[error("image {image:?}: `{missing}` is required when `{present}` is set")]
    ImageHalfBuilt {
        image: String,
        present: &'static str,
        missing: &'static str,
    },

    #[error("image {image:?}: `build-args` cannot be used with `image-name`")]
    ImageNameWithBuildArgs { image: String },

    #[error("model {model:?}: neither `provider` nor `alias` is set")]
    #[non_exhaustive]
    ModelSourceMissing { model: String },

    #[error(
        "model {model:?}: conflicting fields {fields:?} -- set either `alias` \
         or `provider`, not both"
    )]
    #[non_exhaustive]
    ModelSourceConflict {
        model: String,
        fields: Vec<&'static str>,
    },

    #[error("model {model:?}: `alias` must name at least one model")]
    #[non_exhaustive]
    ModelAliasEmpty { model: String },

    #[error("model {model:?}: `{field}` applies only to an `alias` row")]
    #[non_exhaustive]
    ModelSelectionOnProvider { model: String, field: &'static str },

    #[error("model {model:?}: `strikes` applies only to `selection = \"sticky\"`")]
    #[non_exhaustive]
    ModelStrikesWithoutSticky { model: String },

    #[error("model {model:?}: `strikes` must be at least 1; got 0")]
    #[non_exhaustive]
    ModelStrikesZero { model: String },

    #[error(
        "model {model:?} has alias target {target:?} which does not match any \
         [models.<name>]"
    )]
    #[non_exhaustive]
    UnknownModelAliasTarget { model: String, target: String },

    #[error("model alias cycle: {cycle}")]
    #[non_exhaustive]
    ModelAliasCycle { cycle: String },

    #[error(
        "model {model:?}: `alias` chain is more than {max} hops deep; an alias \
         graph this deep is a mistake rather than a configuration"
    )]
    #[non_exhaustive]
    ModelAliasTooDeep { model: String, max: usize },

    #[error(
        "image {image:?} dockerfile path {path:?} does not exist{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    DockerfileMissing {
        image: String,
        path: PathBuf,
        /// The config file that declared `path`. A bare relative path reads as
        /// a repo problem even when it came from the global config. `None` for
        /// a hand-built config that never went through `Config::load`.
        declared_in: Option<PathBuf>,
    },

    #[error(
        "image {image:?} context path {path:?} does not exist{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    ContextMissing {
        image: String,
        path: PathBuf,
        /// The config file that declared `path`, or `None` when unrecorded.
        declared_in: Option<PathBuf>,
    },

    #[error("session-root {path:?} must be an absolute path")]
    SessionRootNotAbsolute { path: PathBuf },

    #[error(
        "workspace host-path {path:?} does not exist{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    WorkspaceHostMissing {
        path: PathBuf,
        /// The config file that declared `host-path`, or `None` for the
        /// built-in `.` or a hand-built value.
        declared_in: Option<PathBuf>,
    },

    #[error(
        "workspace host-path {path:?} is not a directory{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    WorkspaceHostNotDirectory {
        path: PathBuf,
        /// The config file that declared `host-path`, or `None` when unrecorded.
        declared_in: Option<PathBuf>,
    },

    #[error(
        "workspace host-path {path:?} must not contain `:`{}; {}",
        declared_in_clause(declared_in),
        BIND_MOUNT_COLON_DETAIL
    )]
    #[non_exhaustive]
    WorkspaceHostFieldSeparator {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    // No `declared_in` on these three: only `host-path` records the file it
    // came from, and `container-path` is inherited from the global config
    // apart from it.
    #[error("workspace container-path {path:?} must be absolute")]
    #[non_exhaustive]
    WorkspaceContainerNotAbsolute { path: PathBuf },

    #[error("workspace container-path must not be /")]
    #[non_exhaustive]
    WorkspaceContainerRoot {},

    #[error(
        "workspace container-path {path:?} must not contain `:`; {}",
        BIND_MOUNT_COLON_DETAIL
    )]
    #[non_exhaustive]
    WorkspaceContainerFieldSeparator { path: PathBuf },

    // The seven below restate `MountRuleViolation` in workspace terms, so
    // their `declared_in` means exactly what the variant it is mapped from
    // means.
    #[error(
        "workspace mount host-path {path:?} does not exist{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    WorkspaceMountHostMissing {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "workspace mount host-path {path:?} is not a directory{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    WorkspaceMountHostNotDirectory {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "workspace mount container-path {path:?} must be absolute{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    WorkspaceMountContainerNotAbsolute {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "workspace mount container-path must not be /{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    WorkspaceMountContainerRoot { declared_in: Option<PathBuf> },

    #[error(
        "workspace mount container-path {path:?} is declared more than once{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    WorkspaceMountContainerDuplicate {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    /// A host directory mounted twice in one session, the workspace's
    /// included: what a program `outrig run-new` runs asks for is checked against
    /// the configured mounts.
    #[error(
        "workspace mount host-path {path:?} is mounted more than once{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    WorkspaceMountHostDuplicate {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "workspace mount host-path {path:?} must not contain `:`{}; {}",
        declared_in_clause(declared_in),
        BIND_MOUNT_COLON_DETAIL
    )]
    #[non_exhaustive]
    WorkspaceMountHostFieldSeparator {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "workspace mount container-path {path:?} must not contain `:`{}; {}",
        declared_in_clause(declared_in),
        BIND_MOUNT_COLON_DETAIL
    )]
    #[non_exhaustive]
    WorkspaceMountContainerFieldSeparator {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error("image {image:?}: `{field}` capability name must not be empty")]
    CapabilityNameEmpty { image: String, field: &'static str },

    #[error(
        "image {image:?}: `{field}` capability {capability:?} must match \
         ^[A-Z0-9_]+$ after optional CAP_ stripping"
    )]
    CapabilityNameInvalid {
        image: String,
        field: &'static str,
        capability: String,
    },

    #[error("image {image:?}: `{field}` capability {capability:?} is declared more than once")]
    CapabilityNameDuplicate {
        image: String,
        field: &'static str,
        capability: String,
    },

    #[error(
        "image {image:?}: capability {capability:?} is listed in both `cap-drop` \
         and `cap-add`"
    )]
    CapabilityDropAddConflict { image: String, capability: String },

    #[error("image {image:?}: `devices` entry must not be empty")]
    DevicePathEmpty { image: String },

    #[error("image {image:?}: `devices` entry {device:?} must be an absolute path")]
    DevicePathRelative { image: String, device: String },

    #[error(
        "image {image:?}: `devices` entry {device:?} is malformed: {detail}; expected \
         `<host-path>[:<container-path>][:<permissions>]`"
    )]
    DevicePathMalformed {
        image: String,
        device: String,
        detail: String,
    },

    #[error("image {image:?}: `devices` entry {device:?} is declared more than once")]
    DevicePathDuplicate { image: String, device: String },

    #[error("image {image:?}: `unmask` entry must not be empty")]
    UnmaskPathEmpty { image: String },

    #[error("image {image:?}: `unmask` entry {path:?} must be an absolute path or `ALL`")]
    UnmaskPathRelative { image: String, path: String },

    #[error(
        "image {image:?}: `unmask` entry {path:?} must not contain `:`; podman splits an \
         unmask value on it, so declare one path per entry"
    )]
    UnmaskPathListSeparator { image: String, path: String },

    #[error("image {image:?}: `unmask` entry {path:?} is declared more than once")]
    UnmaskPathDuplicate { image: String, path: String },

    #[error(
        "image {image:?}: `unmask` entry {path:?} must be spelled `ALL`; podman only lifts \
         the read-only paths for that exact casing, so {path:?} would leave `/sys/fs/cgroup` \
         read-only while looking like a full unmask"
    )]
    UnmaskAllNotCanonical { image: String, path: String },

    #[error(
        "image {image:?}: `unmask` must be exactly [\"ALL\"] when it lists `ALL`; podman \
         applies the full unmask only when `ALL` comes first, and every other entry is \
         redundant beside it"
    )]
    UnmaskAllNotAlone { image: String },

    #[error(
        "image {image:?}: `unmask` entry {path:?} {detail}; podman logs a pattern syntax \
         error and leaves the path masked instead of failing the launch"
    )]
    UnmaskPathBadGlob {
        image: String,
        path: String,
        detail: &'static str,
    },

    #[error("{path} must be between 1 and {max}; got {value}")]
    ToolCallMaxOutOfRange { path: String, value: u32, max: u32 },

    #[error("{path} must be between 1 and {max} (1 disables subagents); got {value}")]
    SubagentDepthMaxOutOfRange { path: String, value: u32, max: u32 },

    #[error("{path} must be between 1 and {max}; got {value}")]
    SubagentWidthMaxOutOfRange { path: String, value: u32, max: u32 },

    /// A limit on a `run-new` session's children or model calls --
    /// `children-max`, `model-concurrency-max`, `requests-max` or
    /// `token-budget` -- outside its range. `max` is `None` for one with no
    /// ceiling.
    #[error("{path} must be {}; got {value}", range_text(*.min, *.max))]
    #[non_exhaustive]
    LimitOutOfRange {
        path: String,
        value: u64,
        min: u64,
        max: Option<u64>,
    },

    #[error("{path} must be at least {min} bytes; got {value}")]
    ToolResultMaxTooSmall { path: String, value: u32, min: u32 },

    #[error("{path} must be at most {max} bytes; got {value}")]
    ToolResultMaxTooLarge { path: String, value: u32, max: u32 },

    #[error("{path} must be at most {max} seconds (0 disables retries); got {value}")]
    RetryBudgetSecsTooLarge { path: String, value: u64, max: u64 },

    #[error("[host] grace-secs must be at most {max} seconds; got {value}")]
    HostGraceSecsTooLarge { value: u64, max: u64 },

    #[error("{path} must be between 1 and {max} seconds; got {value}")]
    RequestTimeoutSecsTooLarge { path: String, value: u64, max: u64 },

    #[error(
        "{path} must be between 1 and {max} seconds; got 0, which is an immediate \
         timeout rather than a disabled one -- every request would fail before \
         it could be answered"
    )]
    RequestTimeoutSecsZero { path: String, max: u64 },

    #[error(
        "{path} must be at least 1; got 0, which leaves the model no room to \
         answer -- leave the key unset for the default"
    )]
    MaxTokensZero { path: String },

    // `detail` says what is wrong without quoting the value, which can carry
    // credentials in its userinfo.
    #[error("{path} must be an http:// or https:// URL; {detail}")]
    #[non_exhaustive]
    BaseUrlInvalid { path: String, detail: String },

    #[error("{path} must be between 1 and {max} seconds; got {value}")]
    McpCallTimeoutSecsTooLarge { path: String, value: u64, max: u64 },

    #[error(
        "{path} must be between 1 and {max} seconds; got 0, which is an immediate \
         timeout rather than a disabled one -- every tools/call would fail before \
         it could be answered"
    )]
    McpCallTimeoutSecsZero { path: String, max: u64 },

    #[error(
        "{path} must be between 1 and {max} seconds; got {value}: it bounds every attempt to \
         start an MCP server and every wait between them"
    )]
    McpConnectBudgetSecsOutOfRange { path: String, value: u64, max: u64 },

    #[error(
        "{path} must be between {min} and {max} bytes; got {value}: it bounds the result, as \
         JSON, a service call hands agent code"
    )]
    ServiceResultMaxBytesOutOfRange {
        path: String,
        value: u64,
        min: u64,
        max: u64,
    },

    #[error("{message}")]
    NetworkPolicyInvalid { message: String },

    #[error(
        "repo config may set [network].mode only; [network].{key} belongs in \
         global config"
    )]
    RepoNetworkPolicy { key: &'static str },

    #[error(
        "repository override of [{dependency}] would host a global MCP server; \
         global MCP servers must use operator-controlled sidecars and images"
    )]
    GlobalMcpDependencyOverride { dependency: String },

    #[error("[mcp.{server}] cannot use command or the primary image in global config")]
    GlobalMcpPrimary { server: String },

    #[error("[mcp.{server}] cannot use view = \"primary\" in global config")]
    GlobalMcpPrimaryView { server: String },

    #[error("repo config may not set {key}; it belongs in global config")]
    RepoGlobalOnlyKey { key: &'static str },

    #[error(
        "repo config may not declare [providers.{provider}]: a style={style} \
         provider carries api-key ${{{var}}}, which belongs in global config"
    )]
    #[non_exhaustive]
    RepoProviderApiKey {
        provider: String,
        style: &'static str,
        var: String,
    },

    // The names in the next two come from a repo file, so they print with
    // `{:?}`: a control character in one would otherwise reach the operator's
    // terminal. `var` cannot hold one -- it matched the reference grammar.
    #[error(
        "repo config may not reference {references} in image {image:?} build-arg {key:?}{}: \
         list {allowed} in [repo] env-allow in global config to allow it",
        declared_in_clause(declared_in),
        references = super::reference_names(var),
        allowed = super::allow_names(var)
    )]
    #[non_exhaustive]
    RepoBuildArgRef {
        image: String,
        key: String,
        var: String,
        /// The repo config file that declared the image, or `None` when
        /// unrecorded.
        declared_in: Option<PathBuf>,
    },

    #[error(
        "repo config may not reference {references} in image {image:?} mcp server {server:?} \
         env key {key:?}{}: list {allowed} in [repo] env-allow in global config to allow it",
        declared_in_clause(declared_in),
        references = super::reference_names(var),
        allowed = super::allow_names(var)
    )]
    #[non_exhaustive]
    RepoMcpEnvRef {
        image: String,
        server: String,
        key: String,
        var: String,
        /// The repo config file that declared the image, or `None` when
        /// unrecorded.
        declared_in: Option<PathBuf>,
    },

    // `declared_in` is boxed, unlike its siblings': a second variant as large
    // as `RepoMcpEnvRef` would cost this enum its niche, growing every
    // `Result` that carries it.
    #[error(
        "repo config may not reference {references} in image {image:?} mcp server {server:?} \
         header {header:?}{}: list {allowed} in [repo] env-allow in global config to allow it",
        declared_in_clause(&declared_in.as_deref().map(Path::to_path_buf)),
        references = super::reference_names(var),
        allowed = super::allow_names(var)
    )]
    #[non_exhaustive]
    RepoMcpHeaderRef {
        image: String,
        server: String,
        header: String,
        var: String,
        /// The repo config file that declared the image, or `None` when
        /// unrecorded.
        declared_in: Option<Box<Path>>,
    },

    // As with the two above, the key comes from a config file and prints with
    // `{:?}`: it is exactly the keys that are not variable names that land
    // here, and one could otherwise carry a control character to the terminal.
    #[error(
        "image {image:?} build-arg key {key:?} is not an environment variable name{}; {}",
        declared_in_clause(declared_in),
        ENV_KEY_DETAIL
    )]
    #[non_exhaustive]
    BuildArgKeyInvalid {
        image: String,
        key: String,
        /// The config file that declared the image, or `None` when unrecorded.
        declared_in: Option<PathBuf>,
    },

    #[error(
        "image {image:?} mcp server {server:?} env key {key:?} is not an environment \
         variable name{}; {}",
        declared_in_clause(declared_in),
        ENV_KEY_DETAIL
    )]
    #[non_exhaustive]
    McpEnvKeyInvalid {
        image: String,
        server: String,
        key: String,
        /// The config file that declared the image, or `None` when unrecorded.
        declared_in: Option<PathBuf>,
    },

    #[error(
        "model {model:?} (style={style}) must set 'identifier' (the string sent \
         to the provider API)"
    )]
    #[non_exhaustive]
    RemoteModelMissingIdentifier { model: String, style: &'static str },

    #[error(
        "invalid sidecar name {sidecar:?} \
         (must match ^[A-Za-z0-9][A-Za-z0-9_-]*$ -- it embeds in container names)"
    )]
    SidecarNameInvalid { sidecar: String },

    #[error("sidecar {sidecar:?}: `image` must not be empty")]
    SidecarImageEmpty { sidecar: String },

    #[error("sidecar {sidecar:?} mount {violation}")]
    SidecarMount {
        sidecar: String,
        violation: MountRuleViolation,
    },

    /// A `[sidecars.<name>.security]` rule, carried whole rather than restated:
    /// a sidecar reuses the image blocks' `[security]` rules, and this is the
    /// variant that lets its message open with `sidecar` instead of borrowing
    /// the `image {image:?}` variants above and naming a block that does not
    /// exist. The image-config side keeps those variants, so this is additive.
    #[error("sidecar {sidecar:?}: {violation}")]
    #[non_exhaustive]
    SidecarSecurity {
        sidecar: String,
        violation: SecurityRuleViolation,
    },

    #[error(
        "image {image:?} mcp server {server:?} sets both `sidecar` and `image`; \
         they are mutually exclusive"
    )]
    McpPlacementConflict { image: String, server: String },

    /// A `url` entry beside a key of a server run in a container, or a key
    /// only a `url` entry takes on one that names none.
    #[error(
        "image {image:?} mcp server {server:?} sets `{key}`{}; a `url` entry is dialed from \
         the host and runs in no container, so it takes `url`, `headers`, `trust-anchor`, \
         `trust`, `allow-stateless` and `call-timeout-secs` only",
        if *without_url { " and no `url`" } else { " beside `url`" }
    )]
    #[non_exhaustive]
    McpUrlConflict {
        image: String,
        server: String,
        key: &'static str,
        /// Whether `key` is one only a `url` entry takes, on an entry with no
        /// `url`.
        without_url: bool,
    },

    #[error(
        "image {image:?} mcp server {server:?} has sidecar={sidecar:?} which does not \
         match any [sidecars.<name>]"
    )]
    McpUnknownSidecar {
        image: String,
        server: String,
        sidecar: String,
    },

    #[error("image {image:?} mcp server {server:?}: `image` must not be empty")]
    McpInlineImageEmpty { image: String, server: String },

    #[error(
        "image {image:?} mcp server {server:?} sets both `command` and `args`; \
         `args` is for entrypoint-stdio servers, and `command` is already a \
         full argv"
    )]
    McpArgsWithCommand { image: String, server: String },

    #[error(
        "image {image:?} mcp server {server:?} sets `args` without `image` or \
         `sidecar`; a server in the primary container is exec-stdio and takes \
         its arguments in `command`"
    )]
    McpArgsWithoutPlacement { image: String, server: String },

    #[error(
        "image {image:?} mcp server {server:?} sets `args` and so does its \
         sidecar {sidecar:?}; declare the arguments in one place"
    )]
    McpArgsDeclaredTwice {
        image: String,
        server: String,
        sidecar: String,
    },

    #[error(
        "sidecar {sidecar:?} sets `args` but no [images.<name>.mcp] entry hosts \
         an entrypoint-stdio server in it; `args` is the argv of the image's \
         ENTRYPOINT, which runs only for an entry that omits `command`"
    )]
    SidecarArgsWithoutEntrypoint { sidecar: String },

    #[error(
        "image {image:?} sidecar {sidecar:?} hosts entrypoint-stdio server \
         {server:?} alongside {other:?}; the container process is the server, \
         so an entrypoint host serves exactly one"
    )]
    SidecarEntrypointNotAlone {
        image: String,
        sidecar: String,
        server: String,
        other: String,
    },

    #[error(
        "image {image:?} sidecar {sidecar:?} hosts entrypoint-stdio server \
         {server:?} but is start = \"manual\"; container lifetime is the \
         server's, so an entrypoint host must start with the session"
    )]
    SidecarEntrypointNotAuto {
        image: String,
        sidecar: String,
        server: String,
    },

    #[error(
        "sidecar {sidecar:?} sets view = \"primary\" and workspace access; the \
         primary's view already contains the workspace at its real path, so the \
         two are mutually exclusive"
    )]
    SidecarViewWorkspaceConflict { sidecar: String },

    #[error(
        "sidecar {sidecar:?} sets view = \"primary\" with capability-profile = \
         \"drop-all\"; the launcher needs {}, which drop-all removes",
        primary_view_capability_list()
    )]
    SidecarViewDropsCaps { sidecar: String },

    // `capability` is the entry as podman reads it (upper case, no `CAP_`), so
    // a `"cap_sys_chroot"` from a hand-built spec reads the same as the config
    // spelling would. `ALL` is a possible value: it is `drop-all` in the list.
    #[error(
        "sidecar {sidecar:?} sets view = \"primary\" with {capability:?} in cap-drop; the \
         launcher needs {} to join the primary's mount namespace and become the session \
         user, which dropping it removes",
        primary_view_capability_list()
    )]
    #[non_exhaustive]
    SidecarViewCapDrop { sidecar: String, capability: String },

    #[error(
        "sidecar {sidecar:?} sets view = \"primary\" with no-new-privileges = false; the \
         launcher puts the payload under no_new_privs itself, so that nothing it starts can \
         regain the capabilities the join needed, and this key cannot turn that off"
    )]
    #[non_exhaustive]
    SidecarViewNoNewPrivsOff { sidecar: String },

    #[error(
        "image {image:?} sidecar {sidecar:?} sets view = \"primary\" but hosts \
         exec-stdio server {server:?}; the view runs the launcher as the \
         container ENTRYPOINT, so it is entrypoint-stdio only"
    )]
    SidecarViewRequiresEntrypoint {
        image: String,
        sidecar: String,
        server: String,
    },

    #[error(
        "image {image:?} mcp server {server:?} sets view = \"primary\" without \
         the inline entrypoint-stdio form (an `image` and no `command`); for a \
         named sidecar, set `view` on its [sidecars.<name>] block instead"
    )]
    McpViewNotInlineEntrypoint { image: String, server: String },

    #[error(
        "image {image:?}: sidecar name {name:?} collides with mcp server {name:?}, \
         which declares an anonymous sidecar via `image`; anonymous sidecars occupy \
         their server's name"
    )]
    SidecarNameCollision { image: String, name: String },

    #[error("unknown plugin {name:?}; available plugins: {available}")]
    UnknownPlugin { name: String, available: String },

    #[error("[plugins.{name}] and [bindings.{name}] declare the same binding name")]
    PluginBindingCollision { name: String },
    #[error("{message}")]
    InvalidPluginOptions { message: String },

    #[error(
        "binding {name:?}: a binding's name must be a Python identifier -- ASCII letters, digits \
         and `_`, not starting with a digit -- and not a keyword{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    BindingName {
        name: String,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "binding {name:?}: the name is taken in every kernel, by {taken}{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    BindingNameTaken {
        name: String,
        taken: &'static str,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "bindings.{name}.factory {factory:?} must be `module:callable`, as `git:Repo`{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    BindingFactory {
        name: String,
        factory: String,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "bindings.{name}.description must not be empty: it is how the agent learns what the \
         binding is{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    BindingDescriptionEmpty {
        name: String,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "bindings.{name}.requires: {reason}{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    BindingRequires {
        name: String,
        reason: String,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "{key} {container:?} is not its host path {host:?}: with a binding, every directory the \
         session mounts appears in the container at its host path, so a path means the same file \
         to the agent and to the binding; leave `container-path` unset, or set it to the host \
         path{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    BindingContainerPath {
        /// The key to edit: `workspace.container-path`, or
        /// `workspace.mounts[<i>].container-path`.
        key: String,
        container: PathBuf,
        host: PathBuf,
        declared_in: Option<PathBuf>,
    },
}

impl ConfigValidationError {
    /// [`BuildImageNameInvalid`](Self::BuildImageNameInvalid) for `image`,
    /// refused for `reason`. The variant is `#[non_exhaustive]`, so a tool that
    /// holds the [`check_build_image_name`] error for a name and wants the
    /// error a config load would give builds it here.
    pub fn build_image_name_invalid(image: impl Into<String>, reason: BuildImageNameError) -> Self {
        Self::BuildImageNameInvalid {
            image: image.into(),
            reason,
        }
    }
}

/// Why a key that is not a variable name is refused here rather than by the
/// engine. Both `*KeyInvalid` messages end with it, so the two tables say the
/// same thing.
const ENV_KEY_DETAIL: &str = "podman and buildah read each entry as \
     `KEY=value`, so a key holding `=` sets a shorter name with the rest of \
     itself in the value, and an empty one is refused when the engine runs; \
     write a name matching ^[A-Za-z_][A-Za-z0-9_]*$";

#[derive(Debug, Clone, Copy)]
pub(super) struct ValidationOptions<'a> {
    pub agent_model_override: Option<&'a str>,
    /// Whether to check the `[providers]` / `[models]` / `[agents]` blocks.
    /// `outrig build` sets this false: it resolves images and never opens an
    /// HTTP connection, so a config whose LLM half is broken still builds.
    ///
    /// The provider range checks -- `retry-budget-secs`,
    /// `request-timeout-secs` -- ride along inside this gate, so `outrig build`
    /// accepts values `outrig run` rejects. That is deliberate: the bounds
    /// exist to keep an interactive turn from wedging, and a build has no turn
    /// to wedge.
    pub validate_llm: bool,
    pub known_image_names: &'a [&'a str],
}

impl Default for ValidationOptions<'_> {
    fn default() -> Self {
        Self {
            agent_model_override: None,
            validate_llm: true,
            known_image_names: &[],
        }
    }
}

pub(super) fn validate_with_options(
    cfg: &Config,
    repo_root: Option<&Path>,
    options: ValidationOptions<'_>,
) -> Result<(), ConfigValidationError> {
    validate_workspace_host_path(cfg, repo_root)?;
    validate_workspace_container_path(cfg)?;
    validate_workspace_mounts(cfg, repo_root)?;
    super::resource::validate(cfg, repo_root)?;
    validate_bindings(cfg, repo_root)?;

    if let Some(name) = &cfg.default_image
        && !cfg.images.contains_key(name)
        && !options.known_image_names.contains(&name.as_str())
    {
        return Err(ConfigValidationError::UnknownDefaultImage { name: name.clone() });
    }

    if options.validate_llm {
        if let Some(name) = &cfg.default_agent
            && !cfg.agents.contains_key(name)
        {
            return Err(ConfigValidationError::UnknownDefaultAgent { name: name.clone() });
        }
        if let Some(name) = &cfg.default_model
            && !cfg.models.contains_key(name)
        {
            return Err(ConfigValidationError::UnknownDefaultModel { name: name.clone() });
        }

        for (agent_name, agent) in &cfg.agents {
            match &agent.model {
                Some(m) => {
                    if !cfg.models.contains_key(m) {
                        return Err(ConfigValidationError::UnknownAgentModel {
                            agent: agent_name.clone(),
                            model: m.clone(),
                        });
                    }
                }
                None => {
                    // default-model existence already checked above; here we just
                    // need it to be set at all.
                    let has_run_model_override =
                        options.agent_model_override == Some(agent_name.as_str());
                    if cfg.default_model.is_none() && !has_run_model_override {
                        return Err(ConfigValidationError::AgentMissingModel {
                            agent: agent_name.clone(),
                        });
                    }
                }
            }
            if let Some(c) = &agent.image
                && !cfg.images.contains_key(c)
                && !options.known_image_names.contains(&c.as_str())
            {
                return Err(ConfigValidationError::UnknownAgentImage {
                    agent: agent_name.clone(),
                    image: c.clone(),
                });
            }
        }
    }

    validate_global_mcp(cfg)?;

    // Sidecar blocks stand on their own, so they validate before anything
    // references them -- a malformed block is reported as such rather than as
    // a broken reference from whichever image-config happened to sort first.
    for (sidecar_name, sidecar) in &cfg.sidecars {
        validate_sidecar(cfg, repo_root, sidecar_name, sidecar)?;
        validate_sidecar_args_reachable(cfg, sidecar_name, sidecar)?;
    }

    for (image_name, image) in &cfg.images {
        validate_image_source(image_name, image, repo_root)?;
        // A build image's name becomes its container image repository, so it
        // must be a valid repository component. Image-name configs use the
        // `image-name` field as the tag, so their block key is just a label.
        // `validate_image_source` ran above, so `source()` won't panic here.
        if matches!(image.source(), ImageSourceRef::Build { .. }) {
            check_build_image_name(image_name).map_err(|reason| {
                ConfigValidationError::build_image_name_invalid(image_name, reason)
            })?;
        }
        validate_image_security(image_name, image)?;
        validate_env_keys(image_name, image)?;
        validate_repo_env_refs(cfg, image_name, image)?;

        for (server_name, spec) in image.mcp() {
            if !is_valid_mcp_server_name(server_name) {
                return Err(ConfigValidationError::InvalidMcpServerName {
                    image: image_name.clone(),
                    server: server_name.clone(),
                });
            }
            if server_name == crate::RESERVED_SERVER {
                return Err(ConfigValidationError::ReservedMcpServerName {
                    image: image_name.clone(),
                    server: server_name.clone(),
                });
            }
            validate_mcp_placement(cfg, image_name, server_name, spec)?;
            if mcp_command_is_empty(spec) {
                return Err(ConfigValidationError::EmptyMcpCommand {
                    image: image_name.clone(),
                    server: server_name.clone(),
                });
            }
            if let Some(value) = spec.call_timeout_secs() {
                check_mcp_call_timeout_secs(
                    &format!("images.{image_name}.mcp.{server_name}.call-timeout-secs"),
                    value,
                )?;
            }
        }

        // Only this image's declarations can be checked before its primary
        // label is read. A global entrypoint sharing a sidecar may be shadowed
        // by that label; check the effective union at session start instead.
        let sidecars: BTreeSet<&str> = image
            .mcp()
            .values()
            .filter_map(|spec| spec.sidecar())
            .collect();
        for sidecar_name in sidecars {
            let sidecar = &cfg.sidecars[sidecar_name];
            validate_sidecar_hosting(image_name, image, sidecar_name, sidecar)?;
        }
    }

    // A loaded config cannot fail these two: both keys are resolved against
    // the global file's directory as it is read. What reaches here relative is
    // a value no file declared -- hand-built, or from `load_from_str` -- which
    // has no directory to resolve against.
    if let Some(path) = &cfg.session_root
        && !path.is_absolute()
    {
        return Err(ConfigValidationError::SessionRootNotAbsolute { path: path.clone() });
    }

    if let Some(value) = cfg.tool_call_max {
        validate_tool_call_max("top-level tool-call-max", value)?;
    }
    if let Some(value) = cfg.tool_result_max {
        validate_tool_result_max("top-level tool-result-max", value)?;
    }
    if let Some(value) = cfg.subagent_depth_max {
        validate_subagent_depth_max("top-level subagent-depth-max", value)?;
    }
    if let Some(value) = cfg.subagent_width_max {
        validate_subagent_width_max("top-level subagent-width-max", value)?;
    }
    validate_limits("top-level ", &Limited::of_config(cfg))?;
    if let Some(value) = cfg.host.declared_grace_secs()
        && value > HOST_GRACE_SECS_CEILING
    {
        return Err(ConfigValidationError::HostGraceSecsTooLarge {
            value,
            max: HOST_GRACE_SECS_CEILING,
        });
    }
    if let Some(value) = cfg.request_timeout_secs {
        validate_request_timeout_secs("top-level request-timeout-secs", value)?;
    }
    if let Some(value) = cfg.retry_budget_secs {
        validate_retry_budget_secs("top-level retry-budget-secs", value)?;
    }
    if let Some(value) = cfg.mcp_call_timeout_secs {
        check_mcp_call_timeout_secs("top-level mcp-call-timeout-secs", value)?;
    }
    if let Some(value) = cfg.mcp_connect_budget_secs
        && !(1..=MCP_CALL_TIMEOUT_SECS_CEILING).contains(&value)
    {
        return Err(ConfigValidationError::McpConnectBudgetSecsOutOfRange {
            path: "top-level mcp-connect-budget-secs".into(),
            value,
            max: MCP_CALL_TIMEOUT_SECS_CEILING,
        });
    }
    if let Some(value) = cfg.service_result_max_bytes
        && !(SERVICE_RESULT_MAX_FLOOR_BYTES..=SERVICE_RESULT_MAX_CEILING_BYTES).contains(&value)
    {
        return Err(ConfigValidationError::ServiceResultMaxBytesOutOfRange {
            path: "top-level service-result-max-bytes".into(),
            value,
            min: SERVICE_RESULT_MAX_FLOOR_BYTES,
            max: SERVICE_RESULT_MAX_CEILING_BYTES,
        });
    }
    validate_network_policy(cfg)?;

    // Deliberately outside the `validate_llm` gate below, which `outrig build`
    // turns off, for two different reasons.
    //
    // `validate_model_source` is a shape rule rather than a cross-reference
    // one: it establishes the invariant `Model::source` panics on, and until
    // `provider` became optional serde's own "missing field" enforced half of
    // it on every path, `outrig build` included. Gating it would quietly let a
    // build accept `[models.x]` with nothing in it. The images loop above
    // treats `validate_image_source` exactly this way.
    //
    // `model_candidates` *is* a cross-reference check, but one that resolves
    // entirely within `[models]` -- an alias target is another row in this same
    // table, not a provider, an endpoint, or a credential. So it says nothing
    // about whether this build can reach an LLM, which is the only thing the
    // gate exists to skip. A build therefore still accepts a typo'd `provider`
    // while rejecting a typo'd alias target, which looks inconsistent and is
    // not: one is reachability, the other is internal consistency.
    for (model_name, model) in &cfg.models {
        validate_model_source(model_name, model)?;
    }
    // One pass for the whole table rather than a flatten per row: a subtree
    // shared by many names is walked once, which keeps an ordinary "many names,
    // one shared alias" config from costing cubic work at every load.
    cfg.validate_model_alias_graph()?;

    if options.validate_llm {
        for (provider_name, provider) in &cfg.providers {
            // Deliberately without a `_` arm, matching the model loop below: a
            // new provider style has to stop here and say whether it retries
            // and whether it speaks HTTP at all.
            let (base_url, retry_budget_secs, request_timeout_secs) = match provider {
                LlmProvider::ChatCompletions {
                    base_url,
                    retry_budget_secs,
                    request_timeout_secs,
                    ..
                }
                | LlmProvider::Responses {
                    base_url,
                    retry_budget_secs,
                    request_timeout_secs,
                    ..
                }
                | LlmProvider::Messages {
                    base_url,
                    retry_budget_secs,
                    request_timeout_secs,
                    ..
                } => (base_url, *retry_budget_secs, *request_timeout_secs),
            };
            validate_base_url(&format!("providers.{provider_name}.base-url"), base_url)?;
            if let Some(value) = retry_budget_secs {
                validate_retry_budget_secs(
                    &format!("providers.{provider_name}.retry-budget-secs"),
                    value,
                )?;
            }
            if let Some(value) = request_timeout_secs {
                validate_request_timeout_secs(
                    &format!("providers.{provider_name}.request-timeout-secs"),
                    value,
                )?;
            }
        }

        for (agent_name, agent) in &cfg.agents {
            if let Some(value) = agent.max_tokens {
                validate_max_tokens(&format!("agents.{agent_name}.max-tokens"), value)?;
            }
            if let Some(value) = agent.tool_call_max {
                validate_tool_call_max(&format!("agents.{agent_name}.tool-call-max"), value)?;
            }
            if let Some(value) = agent.tool_result_max {
                validate_tool_result_max(&format!("agents.{agent_name}.tool-result-max"), value)?;
            }
            if let Some(value) = agent.subagent_depth_max {
                validate_subagent_depth_max(
                    &format!("agents.{agent_name}.subagent-depth-max"),
                    value,
                )?;
            }
            if let Some(value) = agent.subagent_width_max {
                validate_subagent_width_max(
                    &format!("agents.{agent_name}.subagent-width-max"),
                    value,
                )?;
            }
            validate_limits(&format!("agents.{agent_name}."), &Limited::of_agent(agent))?;
        }

        for (model_name, model) in &cfg.models {
            // An alias has no provider of its own; its targets are rows in this
            // same loop and are checked on their own account. The shape pass
            // above ran ungated, so `source()` cannot panic here.
            let ModelSourceRef::Provider {
                provider: provider_name,
            } = model.source()
            else {
                continue;
            };
            if let Some(value) = model.max_tokens {
                validate_max_tokens(&format!("models.{model_name}.max-tokens"), value)?;
            }
            let provider = cfg.providers.get(provider_name).ok_or_else(|| {
                ConfigValidationError::UnknownModelProvider {
                    model: model_name.clone(),
                    provider: provider_name.to_string(),
                }
            })?;
            // Deliberately without a `_` arm: this crate can match the enum
            // exhaustively even though it is `#[non_exhaustive]`, so a new
            // style has to stop here and say which field rules it follows
            // rather than inheriting someone else's by default. The rules are
            // the style the model is called with: its own, else its
            // provider's.
            let style = model.effective_style(provider);
            match style {
                ApiStyle::ChatCompletions | ApiStyle::Responses | ApiStyle::Messages => {
                    validate_remote_model(style.as_str(), model_name, model)?
                }
            }
        }
    }

    Ok(())
}

/// The rules that apply to a repo config file, checked on the unmerged value.
///
/// Four today, drawing one line: what the operator's machine does stays with
/// the operator. `session-root` picks where this machine writes -- for
/// sessions also where `clean` and `discard` delete and what `clean` reads as a
/// stray container -- so one machine has one.
/// `[network]`'s policy keys describe the machine's egress, so a repo config
/// may declare `mode` and nothing else. `[repo].env-allow` says which host
/// variables a repo config may reference, a question a repo file must not
/// answer for itself. A provider's `api-key` names a host environment variable
/// and its `base-url` says where the host process sends it, and every style
/// carries a key, so a repo config may declare no provider; a repo model may
/// still name a global provider, and set its own `style`, since whatever the
/// style the key goes only to that provider's `base-url`. Checked in schema
/// order. See [`Config::validate_as_repo`](super::Config::validate_as_repo).
pub(super) fn validate_as_repo(cfg: &Config) -> Result<(), ConfigValidationError> {
    if cfg.resource_policy.is_some() {
        return Err(ConfigValidationError::RepoGlobalOnlyKey {
            key: "[resource-policy]",
        });
    }
    if !cfg.mcp.is_empty() {
        return Err(ConfigValidationError::RepoGlobalOnlyKey { key: "[mcp]" });
    }
    if cfg.host.python().is_some() {
        return Err(ConfigValidationError::RepoGlobalOnlyKey {
            key: "[host].python",
        });
    }
    if cfg.session_root.is_some() {
        return Err(ConfigValidationError::RepoGlobalOnlyKey {
            key: "session-root",
        });
    }
    if let Some(key) = cfg.network.declared_policy_key() {
        return Err(ConfigValidationError::RepoNetworkPolicy { key });
    }
    if !cfg.repo.is_default() {
        return Err(ConfigValidationError::RepoGlobalOnlyKey {
            key: "[repo].env-allow",
        });
    }
    if let Some((name, provider)) = cfg.providers.iter().next() {
        // Deliberately without a `_` arm, as in `validate`: a new provider
        // style has to say here whether a repo file may declare it.
        let (LlmProvider::ChatCompletions { api_key, .. }
        | LlmProvider::Responses { api_key, .. }
        | LlmProvider::Messages { api_key, .. }) = provider;
        return Err(ConfigValidationError::RepoProviderApiKey {
            provider: name.clone(),
            style: provider.style(),
            var: api_key.var_name().to_string(),
        });
    }
    Ok(())
}

/// A global server cannot depend on the session's primary image. Check this
/// at global-file load as well as on a hand-built merged configuration.
pub(super) fn validate_global_mcp(cfg: &Config) -> Result<(), ConfigValidationError> {
    if let Some(dependency) = &cfg.mcp_dependency_override {
        return Err(ConfigValidationError::GlobalMcpDependencyOverride {
            dependency: dependency.clone(),
        });
    }
    for (name, spec) in &cfg.mcp {
        let image = "global";
        if !is_valid_mcp_server_name(name) {
            return Err(ConfigValidationError::InvalidMcpServerName {
                image: image.into(),
                server: name.clone(),
            });
        }
        if name == crate::RESERVED_SERVER {
            return Err(ConfigValidationError::ReservedMcpServerName {
                image: image.into(),
                server: name.clone(),
            });
        }
        if spec.has_command() || (!spec.is_url() && !spec.is_placed()) {
            return Err(ConfigValidationError::GlobalMcpPrimary {
                server: name.clone(),
            });
        }
        if spec.view() == super::SidecarView::Primary
            || spec
                .sidecar()
                .and_then(|sc| cfg.sidecars.get(sc))
                .is_some_and(|sc| sc.view == super::SidecarView::Primary)
        {
            return Err(ConfigValidationError::GlobalMcpPrimaryView {
                server: name.clone(),
            });
        }
        if let Some(key) = first_invalid_env_key(spec) {
            return Err(ConfigValidationError::McpEnvKeyInvalid {
                image: image.into(),
                server: name.clone(),
                key: key.to_string(),
                declared_in: cfg.mcp_global_path().map(Path::to_path_buf),
            });
        }
        validate_mcp_placement(cfg, image, name, spec)?;
        if mcp_command_is_empty(spec) {
            return Err(ConfigValidationError::EmptyMcpCommand {
                image: image.into(),
                server: name.clone(),
            });
        }
        if let Some(value) = spec.call_timeout_secs() {
            check_mcp_call_timeout_secs(&format!("mcp.{name}.call-timeout-secs"), value)?;
        }
    }
    let mut global = super::ImageConfig::from_image_name("global");
    global.mcp_mut().extend(cfg.mcp.clone());
    for sidecar_name in cfg
        .mcp
        .values()
        .filter_map(|spec| spec.sidecar())
        .collect::<BTreeSet<_>>()
    {
        if let Some(sidecar) = cfg.sidecars.get(sidecar_name) {
            validate_sidecar_hosting("global", &global, sidecar_name, sidecar)?;
        }
    }
    Ok(())
}

/// Hold the `${VAR}` references of an image a repo config file declared to the
/// global config's `[repo] env-allow`.
///
/// A reference in `build-args` or in an MCP server's `env` is read from the
/// host environment and handed to code the repo controls -- a build of its own
/// Dockerfile, a server command it chose -- so a repo file may name only the
/// variables the operator listed. The two places are the only ones the schema
/// holds an [`EnvValue`] in. An image's own `org.outrig.mcp` label can carry
/// such references too, but it is not a config file and this does not see it:
/// a session holds a label's references to the same list once the label has
/// merged in, through `embedded::check_label_server_env` -- from the CLI's
/// session setup, and from `Outrig::launch` for the library.
///
/// This is a rule of the merged value, not of [`validate_as_repo`], because it
/// needs the global config's list as well as the repo file. The CLI also
/// reports what the load set aside between the two steps, and a global
/// `env-allow` that was set aside is the reason a reference is then refused,
/// so the warning has to come first.
///
/// An image no file declared -- hand-built, or read by `Config::load_from_str`
/// -- and one the global config declared are the caller's own, and are not held
/// to the list. Every image a repo file declares is checked, used or not:
/// validation does not know which one a session will select.
fn validate_repo_env_refs(
    cfg: &Config,
    image_name: &str,
    image: &ImageConfig,
) -> Result<(), ConfigValidationError> {
    if !image.repo_declared {
        return Ok(());
    }
    let unlisted = |value: &EnvValue| value.unlisted_ref(cfg.repo.env_allow());
    for (key, value) in &image.build_args {
        if let Some(var) = unlisted(value) {
            return Err(ConfigValidationError::RepoBuildArgRef {
                image: image_name.to_string(),
                key: key.clone(),
                var,
                declared_in: image.declared_in(),
            });
        }
    }
    for (server, spec) in &image.mcp {
        for (key, value) in spec.env() {
            if let Some(var) = unlisted(value) {
                return Err(ConfigValidationError::RepoMcpEnvRef {
                    image: image_name.to_string(),
                    server: server.clone(),
                    key: key.clone(),
                    var,
                    declared_in: image.declared_in(),
                });
            }
        }
        for (header, value) in spec.headers() {
            if let Some(var) = unlisted(value) {
                return Err(ConfigValidationError::RepoMcpHeaderRef {
                    image: image_name.to_string(),
                    server: server.clone(),
                    header: header.clone(),
                    var,
                    declared_in: image.declared_in().map(PathBuf::into_boxed_path),
                });
            }
        }
    }
    Ok(())
}

/// Hold every `env` and `build-args` key of an image-config to the variable
/// name grammar, before anything renders one into a `KEY=value` argument.
///
/// podman and buildah split each such argument at its first `=`, so a key
/// holding one names a shorter variable and leaves the rest of itself at the
/// head of the value: `"A=B" = "c"` set `A` to `B=c`, which is a typo that
/// configured something. An empty key reached podman as `--env =x` and failed
/// the first server connect with the engine's own message, naming neither the
/// key nor the file. Both are refused when the config loads instead.
///
/// The grammar is [`is_env_key`]'s, which is also what decides whether a
/// resolved `${VAR}` may be passed to the engine by name: a key outside it
/// kept its value on the command line, so this rule makes that fallback
/// unreachable from a config file rather than removing it -- a hand-built
/// `ExecOptions` still reaches it.
///
/// Every image-config is checked, whoever declared it: a key is misread the
/// same way wherever it was written, and unlike a `${VAR}` reference it grants
/// no access to the operator's environment. `declared_in` names the file when
/// the entry records one.
fn validate_env_keys(image_name: &str, image: &ImageConfig) -> Result<(), ConfigValidationError> {
    for key in image.build_args.keys() {
        if !is_env_key(key) {
            return Err(ConfigValidationError::BuildArgKeyInvalid {
                image: image_name.to_string(),
                key: key.clone(),
                declared_in: image.declared_in(),
            });
        }
    }
    for (server, spec) in &image.mcp {
        if let Some(key) = first_invalid_env_key(spec) {
            return Err(ConfigValidationError::McpEnvKeyInvalid {
                image: image_name.to_string(),
                server: server.clone(),
                key: key.to_string(),
                declared_in: image.declared_in(),
            });
        }
    }
    Ok(())
}

/// The first key of `spec`'s `env` that is not a variable name, in key order.
fn first_invalid_env_key(spec: &McpServerSpec) -> Option<&str> {
    spec.env()
        .keys()
        .map(String::as_str)
        .find(|key| !is_env_key(key))
}

/// The first `env` key of `mcp` that is not a variable name, with the server
/// that declared it, in server then key order.
///
/// The two paths that read MCP servers from outside a config file -- an
/// image's `org.outrig.mcp` label and a standalone `image.toml` -- hold their
/// tables to the same grammar through this, framing the pair in their own
/// errors, so one rule decides for everything that becomes `--env` arguments.
pub(crate) fn check_env_keys(mcp: &BTreeMap<String, McpServerSpec>) -> Option<(&str, &str)> {
    mcp.iter()
        .find_map(|(server, spec)| first_invalid_env_key(spec).map(|key| (server.as_str(), key)))
}

fn validate_network_policy(cfg: &Config) -> Result<(), ConfigValidationError> {
    cfg.network
        .policy()
        .validate(cfg.network.mode() == NetworkMode::Filter)
        .map_err(|message| ConfigValidationError::NetworkPolicyInvalid { message })
}

fn validate_image_security(
    image_name: &str,
    image: &ImageConfig,
) -> Result<(), ConfigValidationError> {
    check_security(image.security())
        .map_err(|violation| image_security_error(image_name, violation))
}

/// Restate a [`SecurityRuleViolation`] as the per-image variant that has
/// carried it since before the rule enum existed. The image-config side of the
/// surface is unchanged by design: `[images.<name>]` errors are what a 0.2
/// consumer already matches on, and a patch release may not take those fields
/// away. Only the sidecar side is new, as
/// [`ConfigValidationError::SidecarSecurity`].
fn image_security_error(
    image_name: &str,
    violation: SecurityRuleViolation,
) -> ConfigValidationError {
    let image = image_name.to_string();
    match violation {
        SecurityRuleViolation::CapabilityNameEmpty { field } => {
            ConfigValidationError::CapabilityNameEmpty { image, field }
        }
        SecurityRuleViolation::CapabilityNameInvalid { field, capability } => {
            ConfigValidationError::CapabilityNameInvalid {
                image,
                field,
                capability,
            }
        }
        SecurityRuleViolation::CapabilityNameDuplicate { field, capability } => {
            ConfigValidationError::CapabilityNameDuplicate {
                image,
                field,
                capability,
            }
        }
        SecurityRuleViolation::CapabilityDropAddConflict { capability } => {
            ConfigValidationError::CapabilityDropAddConflict { image, capability }
        }
        SecurityRuleViolation::DevicePathEmpty {} => {
            ConfigValidationError::DevicePathEmpty { image }
        }
        SecurityRuleViolation::DevicePathRelative { device } => {
            ConfigValidationError::DevicePathRelative { image, device }
        }
        SecurityRuleViolation::DevicePathMalformed { device, detail } => {
            ConfigValidationError::DevicePathMalformed {
                image,
                device,
                detail,
            }
        }
        SecurityRuleViolation::DevicePathDuplicate { device } => {
            ConfigValidationError::DevicePathDuplicate { image, device }
        }
        SecurityRuleViolation::UnmaskPathEmpty {} => {
            ConfigValidationError::UnmaskPathEmpty { image }
        }
        SecurityRuleViolation::UnmaskPathRelative { path } => {
            ConfigValidationError::UnmaskPathRelative { image, path }
        }
        SecurityRuleViolation::UnmaskPathListSeparator { path } => {
            ConfigValidationError::UnmaskPathListSeparator { image, path }
        }
        SecurityRuleViolation::UnmaskPathDuplicate { path } => {
            ConfigValidationError::UnmaskPathDuplicate { image, path }
        }
        SecurityRuleViolation::UnmaskAllNotCanonical { path } => {
            ConfigValidationError::UnmaskAllNotCanonical { image, path }
        }
        SecurityRuleViolation::UnmaskAllNotAlone {} => {
            ConfigValidationError::UnmaskAllNotAlone { image }
        }
        SecurityRuleViolation::UnmaskPathBadGlob { path, detail } => {
            ConfigValidationError::UnmaskPathBadGlob {
                image,
                path,
                detail,
            }
        }
    }
}

/// Validate a `[security]` block against rules that name no owning block, so
/// the caller can frame the failure as the block it came from. Every rule here
/// applies identically to an `[images.<name>.security]` and a
/// `[sidecars.<sc>.security]`: a sidecar reuses the whole block.
fn check_security(security: &super::ContainerSecurity) -> Result<(), SecurityRuleViolation> {
    let drops = check_capability_list("cap-drop", &security.cap_drop)?;
    let adds = check_capability_list("cap-add", &security.cap_add)?;

    if let Some(capability) = drops.intersection(&adds).next() {
        return Err(SecurityRuleViolation::CapabilityDropAddConflict {
            capability: capability.clone(),
        });
    }

    check_device_list(&security.devices)?;
    check_unmask_list(&security.unmask)
}

/// Shape-check the `devices` list. Whether the node exists is deliberately not
/// checked: validation runs on machines that are not the launch host, and
/// podman's own error covers a missing node clearly enough.
///
/// An entry is podman's `--device` value, `<host>[:<container>][:<perms>]`,
/// and the shape check refuses only what podman refuses at launch. This is
/// the opposite of `check_unmask_list`'s treatment of `:` on purpose:
/// podman splits an `unmask` value into several paths, but the colons of a
/// `--device` value separate the parts of one device.
fn check_device_list(devices: &[String]) -> Result<(), SecurityRuleViolation> {
    let mut seen = BTreeSet::new();

    for device in devices {
        if device.trim().is_empty() {
            return Err(SecurityRuleViolation::DevicePathEmpty {});
        }
        let fields: Vec<&str> = device.split(':').collect();
        if !Path::new(fields[0]).is_absolute() {
            return Err(SecurityRuleViolation::DevicePathRelative {
                device: device.clone(),
            });
        }
        if let Err(detail) = check_device_suffix(&fields[1..]) {
            return Err(SecurityRuleViolation::DevicePathMalformed {
                device: device.clone(),
                detail: detail.to_string(),
            });
        }
        if !seen.insert(device.clone()) {
            return Err(SecurityRuleViolation::DevicePathDuplicate {
                device: device.clone(),
            });
        }
    }

    Ok(())
}

/// Check the fields after the host path the way podman parses them: one
/// field is a container path or a permission string, two are a container
/// path then permissions, and more is refused. An empty container path
/// defaults to the host path, so `/dev/null:` and `/dev/null::rw` are fine.
/// Empty permissions after a container path are fine too: for a device
/// directory such as `/dev/dri` podman expands the children with default
/// `rwm`, and only refuses them for a single node. Which one the source is
/// depends on the launch host, so that call is left to podman.
fn check_device_suffix(rest: &[&str]) -> Result<(), &'static str> {
    // Each of `r`, `w`, `m` at most once: podman refuses `rrw` at launch.
    let is_perms = |f: &str| {
        !f.is_empty()
            && f.chars().all(|c| matches!(c, 'r' | 'w' | 'm'))
            && f.chars().enumerate().all(|(i, c)| !f[..i].contains(c))
    };
    let is_dst = |f: &str| f.is_empty() || Path::new(f).is_absolute();
    match rest {
        [] => Ok(()),
        [one] if is_dst(one) || is_perms(one) => Ok(()),
        [_] => Err("the second field must be an absolute path or permissions (`r`, `w`, `m`)"),
        [dst, perms] => {
            if !is_dst(dst) {
                Err("the container path must be absolute")
            } else if !perms.is_empty() && !is_perms(perms) {
                Err("permissions must be some of `r`, `w`, `m`, each at most once")
            } else {
                Ok(())
            }
        }
        _ => Err("at most three `:`-separated fields are allowed"),
    }
}

/// Shape-check the `unmask` list. Entries reach podman verbatim, which is what
/// keeps `ALL` -- podman's "mask nothing" token rather than a path -- from
/// being something a caller who asked for `/proc/*` gets by accident. The two
/// rules that look pedantic are the ones measured against podman 5.7, where
/// both near-misses are silent:
///
/// - `ALL` only clears the *read-only* paths (`/sys/fs/cgroup` becomes
///   writable) when it is spelled in exact uppercase and comes first. Lowercase
///   `all` still clears the masked paths, so the container looks right while
///   cgroup stays read-only, and `["/proc/*", "ALL"]` does the same. Rather than
///   silently reordering a caller's list, `ALL` has to stand alone -- every
///   other entry is redundant beside it anyway.
/// - A malformed glob is a no-op, not an error: podman logs `syntax error in
///   pattern` and creates the container with the path still masked, so the
///   failure surfaces later as an unrelated-looking one.
fn check_unmask_list(unmask: &[String]) -> Result<(), SecurityRuleViolation> {
    let mut seen = BTreeSet::new();

    for path in unmask {
        if path.trim().is_empty() {
            return Err(SecurityRuleViolation::UnmaskPathEmpty {});
        }
        // Unlike `devices`, where `:` joins the parts of one device, podman
        // splits an unmask value on it. Checked before the absolute-path rule:
        // a colon-joined list is made of
        // absolute paths, so the rule below would wave it through into an
        // argument podman then splits back into several.
        if path.contains(':') {
            return Err(SecurityRuleViolation::UnmaskPathListSeparator { path: path.clone() });
        }
        if path.eq_ignore_ascii_case(UNMASK_ALL) {
            if path != UNMASK_ALL {
                return Err(SecurityRuleViolation::UnmaskAllNotCanonical { path: path.clone() });
            }
            if unmask.len() > 1 {
                return Err(SecurityRuleViolation::UnmaskAllNotAlone {});
            }
        } else {
            if !Path::new(path).is_absolute() {
                return Err(SecurityRuleViolation::UnmaskPathRelative { path: path.clone() });
            }
            if let Err(detail) = check_glob_syntax(path) {
                return Err(SecurityRuleViolation::UnmaskPathBadGlob {
                    path: path.clone(),
                    detail,
                });
            }
        }
        if !seen.insert(path.clone()) {
            return Err(SecurityRuleViolation::UnmaskPathDuplicate { path: path.clone() });
        }
    }

    Ok(())
}

/// Podman's "mask nothing" token. Load-bearing in exactly this casing.
const UNMASK_ALL: &str = "ALL";

/// Reject the patterns Go's `filepath.Match` reports `ErrBadPattern` for, since
/// podman matches unmask entries with it and treats that error as a log line
/// rather than a failure. Deliberately a shape check against Go's documented
/// grammar rather than a port of `Match` itself: a pattern this accepts and Go
/// rejects is no worse than today, while every malformed form seen in practice
/// -- an unterminated class, a dangling escape -- is caught here where the
/// config is read instead of going quiet at launch.
fn check_glob_syntax(pattern: &str) -> Result<(), &'static str> {
    let mut chars = pattern.chars();

    while let Some(c) = chars.next() {
        match c {
            // Go's Match escapes the next character; a trailing `\` has none.
            '\\' => {
                chars.next().ok_or("ends with a dangling `\\` escape")?;
            }
            '[' => {
                // A class may open with a negation, then needs at least one
                // character before the `]` that closes it -- `[]` and `[^]`
                // are both `ErrBadPattern` in Go, not empty classes.
                let mut len = 0usize;
                let mut closed = false;
                let mut first = true;
                while let Some(c) = chars.next() {
                    if first {
                        first = false;
                        if c == '^' || c == '!' {
                            continue;
                        }
                    }
                    match c {
                        '\\' => {
                            if chars.next().is_none() {
                                return Err("ends with a dangling `\\` escape");
                            }
                            len += 1;
                        }
                        ']' if len > 0 => {
                            closed = true;
                            break;
                        }
                        _ => len += 1,
                    }
                }
                if !closed {
                    return Err("has an unterminated `[` character class");
                }
            }
            _ => {}
        }
    }

    Ok(())
}

/// Placement rules for one `[images.<name>.mcp]` entry: `sidecar`/`image`
/// mutual exclusion, a `sidecar` must name a declared `[sidecars.<sc>]` block,
/// an anonymous sidecar must not collide with one (it occupies its server's
/// name), and `args` belongs only to the entrypoint-stdio form. A placed entry
/// without a `command` *is* that form -- the container's ENTRYPOINT is the
/// server -- whether the container is an inline `image` or a named block.
fn validate_mcp_placement(
    cfg: &Config,
    image_name: &str,
    server_name: &str,
    spec: &McpServerSpec,
) -> Result<(), ConfigValidationError> {
    validate_mcp_url_keys(image_name, server_name, spec)?;
    if spec.sidecar().is_some() && spec.image().is_some() {
        return Err(ConfigValidationError::McpPlacementConflict {
            image: image_name.to_string(),
            server: server_name.to_string(),
        });
    }
    if !spec.args().is_empty() {
        if spec.has_command() {
            return Err(ConfigValidationError::McpArgsWithCommand {
                image: image_name.to_string(),
                server: server_name.to_string(),
            });
        }
        if !spec.is_placed() {
            return Err(ConfigValidationError::McpArgsWithoutPlacement {
                image: image_name.to_string(),
                server: server_name.to_string(),
            });
        }
    }
    if let Some(sidecar) = spec.sidecar() {
        let Some(block) = cfg.sidecars.get(sidecar) else {
            return Err(ConfigValidationError::McpUnknownSidecar {
                image: image_name.to_string(),
                server: server_name.to_string(),
                sidecar: sidecar.to_string(),
            });
        };
        if !spec.args().is_empty() && !block.args.is_empty() {
            return Err(ConfigValidationError::McpArgsDeclaredTwice {
                image: image_name.to_string(),
                server: server_name.to_string(),
                sidecar: sidecar.to_string(),
            });
        }
    }
    if let Some(inline_image) = spec.image() {
        if inline_image.trim().is_empty() {
            return Err(ConfigValidationError::McpInlineImageEmpty {
                image: image_name.to_string(),
                server: server_name.to_string(),
            });
        }
        if cfg.sidecars.contains_key(server_name) {
            return Err(ConfigValidationError::SidecarNameCollision {
                image: image_name.to_string(),
                name: server_name.to_string(),
            });
        }
    }
    // An entry's own `view` configures the inline anonymous sidecar, so it is
    // meaningful only in the inline entrypoint-stdio form (an `image`, no
    // `command`). On a named-sidecar entry the block carries `view`; on a
    // commanded or unplaced entry there is nothing to view.
    if spec.view() != super::SidecarView::None && (spec.image().is_none() || spec.has_command()) {
        return Err(ConfigValidationError::McpViewNotInlineEntrypoint {
            image: image_name.to_string(),
            server: server_name.to_string(),
        });
    }
    Ok(())
}

/// A `url` entry takes no key of a server run in a container, and an entry
/// with no `url` takes none of the keys only a `url` entry does.
fn validate_mcp_url_keys(
    image_name: &str,
    server_name: &str,
    spec: &McpServerSpec,
) -> Result<(), ConfigValidationError> {
    let url = spec.is_url();
    let container_keys = [
        ("command", spec.has_command()),
        ("sidecar", spec.sidecar().is_some()),
        ("image", spec.image().is_some()),
        ("args", !spec.args().is_empty()),
        ("view", spec.view() != super::SidecarView::None),
        ("env", !spec.env().is_empty()),
    ];
    let conflict = match url {
        true => container_keys
            .into_iter()
            .find_map(|(key, set)| set.then_some(key)),
        false => spec.url_key(),
    };
    match conflict {
        Some(key) => Err(ConfigValidationError::McpUrlConflict {
            image: image_name.to_string(),
            server: server_name.to_string(),
            key,
            without_url: !url,
        }),
        None => Ok(()),
    }
}

/// The `[images.<name>.mcp]` entries hosted by `sidecar_name`, in name order.
fn servers_hosted_in<'a>(
    image: &'a ImageConfig,
    sidecar_name: &'a str,
) -> impl Iterator<Item = (&'a String, &'a McpServerSpec)> {
    image
        .mcp()
        .iter()
        .filter(move |(_, spec)| spec.sidecar() == Some(sidecar_name))
}

/// Cross-check one image-config's use of a sidecar it references. An entry
/// that omits `command` makes the block an *entrypoint host* for this session:
/// the container process is the server, which bounds what else the block can
/// do -- it serves exactly one server, and it cannot be `start = "manual"`,
/// because `/sidecar add` starts a container and then execs into it.
///
/// Per image-config, not per block: a shared `[sidecars.<sc>]` may legitimately
/// be an entrypoint host for one image-config and an exec-stdio host for
/// another, since which it is follows from the referencing `[mcp]` entry.
fn validate_sidecar_hosting(
    image_name: &str,
    image: &ImageConfig,
    sidecar_name: &str,
    sidecar: &super::SidecarConfig,
) -> Result<(), ConfigValidationError> {
    let hosted: Vec<(&str, bool)> = servers_hosted_in(image, sidecar_name)
        .map(|(name, spec)| (name.as_str(), spec.is_entrypoint_stdio()))
        .collect();
    check_entrypoint_hosting(image_name, sidecar_name, sidecar.view, &hosted)?;

    // `start` has no library counterpart -- a `SidecarSpec` starts when the
    // caller adds it -- so this rule stays here rather than in the shared
    // check above.
    if sidecar.start == super::SidecarStart::Manual
        && let Some((server, _)) = hosted.iter().find(|(_, entrypoint)| *entrypoint)
    {
        return Err(ConfigValidationError::SidecarEntrypointNotAuto {
            image: image_name.to_string(),
            sidecar: sidecar_name.to_string(),
            server: (*server).to_string(),
        });
    }
    Ok(())
}

/// The placement rules that follow from *which* servers a sidecar hosts:
/// `view = "primary"` runs the `outrig-enter` launcher as the container
/// ENTRYPOINT, so every server must be entrypoint-stdio; and because the
/// container process is the server, an entrypoint host serves exactly one.
///
/// `hosted` is `(server name, is entrypoint-stdio)` in name order. Taking that
/// rather than an `ImageConfig` is what lets the library facade's hand-built
/// [`SidecarSpec`] run the identical checks -- the config path passes its
/// image-config name as `scope`, the library path its podman image ref.
///
/// [`SidecarSpec`]: crate::SidecarSpec
pub(crate) fn check_entrypoint_hosting(
    scope: &str,
    sidecar_name: &str,
    view: super::SidecarView,
    hosted: &[(&str, bool)],
) -> Result<(), ConfigValidationError> {
    if view == super::SidecarView::Primary
        && let Some((exec_server, _)) = hosted.iter().find(|(_, entrypoint)| !*entrypoint)
    {
        return Err(ConfigValidationError::SidecarViewRequiresEntrypoint {
            image: scope.to_string(),
            sidecar: sidecar_name.to_string(),
            server: (*exec_server).to_string(),
        });
    }

    let Some((server, _)) = hosted.iter().find(|(_, entrypoint)| *entrypoint) else {
        return Ok(());
    };
    if let Some((other, _)) = hosted.iter().find(|(name, _)| name != server) {
        return Err(ConfigValidationError::SidecarEntrypointNotAlone {
            image: scope.to_string(),
            sidecar: sidecar_name.to_string(),
            server: (*server).to_string(),
            other: (*other).to_string(),
        });
    }
    Ok(())
}

/// Everything `outrig-enter` needs of the capability set: what OutRig adds and
/// what podman's default set provides.
fn primary_view_capabilities() -> impl Iterator<Item = &'static str> {
    PRIMARY_VIEW_ADDED_CAPS
        .into_iter()
        .chain(PRIMARY_VIEW_DEFAULT_CAPS)
}

/// [`primary_view_capabilities`] as the `CAP_`-prefixed names a message gives.
fn primary_view_capability_list() -> String {
    primary_view_capabilities()
        .map(|name| format!("CAP_{name}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `view = "primary"` exclusions that hold however a sidecar was declared.
/// Shared with the library facade so a hand-built [`SidecarSpec`] is rejected
/// by this code, with this text, rather than by a parallel copy of it.
///
/// [`SidecarSpec`]: crate::SidecarSpec
pub(crate) fn check_view_exclusions(
    sidecar_name: &str,
    view: super::SidecarView,
    workspace: super::SidecarWorkspaceAccess,
    capability_profile: super::CapabilityProfile,
    cap_drop: &[String],
    no_new_privileges: bool,
) -> Result<(), ConfigValidationError> {
    if view != super::SidecarView::Primary {
        return Ok(());
    }
    // The primary's view already holds the workspace at its real path;
    // re-binding it over that is contradictory.
    if workspace != super::SidecarWorkspaceAccess::None {
        return Err(ConfigValidationError::SidecarViewWorkspaceConflict {
            sidecar: sidecar_name.to_string(),
        });
    }
    // The view needs the mount capabilities; drop-all removes them, so the
    // config is contradictory rather than silently re-added.
    if capability_profile == super::CapabilityProfile::DropAll {
        return Err(ConfigValidationError::SidecarViewDropsCaps {
            sidecar: sidecar_name.to_string(),
        });
    }
    // So does an explicit drop of one the launcher needs, or `ALL`, which is
    // `drop-all` spelled in the list. Left alone, the sidecar starts and the
    // launcher dies on whichever syscall needed it first.
    if let Some(capability) = cap_drop
        .iter()
        .filter_map(|entry| canonical_capability_name(entry))
        .find(|name| name == "ALL" || primary_view_capabilities().any(|cap| cap == name))
    {
        return Err(ConfigValidationError::SidecarViewCapDrop {
            sidecar: sidecar_name.to_string(),
            capability,
        });
    }
    // The launcher sets `no_new_privs` on the payload whatever the container
    // was started with, so the opt-out would do nothing but read as if it did.
    if !no_new_privileges {
        return Err(ConfigValidationError::SidecarViewNoNewPrivsOff {
            sidecar: sidecar_name.to_string(),
        });
    }
    Ok(())
}

/// A sidecar name embeds in container names, so it has to match
/// `^[A-Za-z0-9][A-Za-z0-9_-]*$` however it was declared.
pub(crate) fn check_sidecar_name(sidecar_name: &str) -> Result<(), ConfigValidationError> {
    if sidecar_name_re().is_match(sidecar_name) {
        return Ok(());
    }
    Err(ConfigValidationError::SidecarNameInvalid {
        sidecar: sidecar_name.to_string(),
    })
}

/// A sidecar's image ref must be non-empty. Deliberately not resolved here:
/// like `--image`, an unmatched name falls through to raw-podman-ref semantics
/// and fails at start time if the ref is absent locally.
pub(crate) fn check_sidecar_image(
    sidecar_name: &str,
    image: &str,
) -> Result<(), ConfigValidationError> {
    if !image.trim().is_empty() {
        return Ok(());
    }
    Err(ConfigValidationError::SidecarImageEmpty {
        sidecar: sidecar_name.to_string(),
    })
}

/// A block's `args` is its ENTRYPOINT's argv, so it needs *some* image-config
/// to host an entrypoint-stdio server in it, including global MCP entries.
/// Checked across the whole config rather than per image-config: a shared block used exec-stdio by one
/// image-config and entrypoint-stdio by another has perfectly live `args`,
/// inert only on the exec side.
fn validate_sidecar_args_reachable(
    cfg: &Config,
    sidecar_name: &str,
    sidecar: &super::SidecarConfig,
) -> Result<(), ConfigValidationError> {
    if sidecar.args.is_empty() {
        return Ok(());
    }
    let reachable = cfg
        .mcp
        .values()
        .any(|spec| spec.sidecar() == Some(sidecar_name) && spec.is_entrypoint_stdio())
        || cfg.images.values().any(|image| {
            servers_hosted_in(image, sidecar_name).any(|(_, spec)| spec.is_entrypoint_stdio())
        });
    if reachable {
        return Ok(());
    }
    Err(ConfigValidationError::SidecarArgsWithoutEntrypoint {
        sidecar: sidecar_name.to_string(),
    })
}

/// Validate one `[sidecars.<sc>]` block on its own terms: name shape,
/// non-empty image ref, security caps, and its mount list. The sidecar's
/// `image` value is deliberately *not* cross-checked against `[images.<name>]`
/// blocks -- like `--image`, an unmatched name falls through to raw-podman-ref
/// semantics and fails at start time if the ref is absent locally.
pub(crate) fn validate_sidecar(
    cfg: &Config,
    repo_root: Option<&Path>,
    sidecar_name: &str,
    sidecar: &super::SidecarConfig,
) -> Result<(), ConfigValidationError> {
    check_sidecar_name(sidecar_name)?;
    check_sidecar_image(sidecar_name, &sidecar.image)?;

    check_security(&sidecar.security).map_err(|violation| {
        ConfigValidationError::SidecarSecurity {
            sidecar: sidecar_name.to_string(),
            violation,
        }
    })?;

    check_view_exclusions(
        sidecar_name,
        sidecar.view,
        sidecar.workspace,
        sidecar.security.capability_profile,
        &sidecar.security.cap_drop,
        sidecar.security.no_new_privileges,
    )?;

    // The workspace mount (when enabled) reuses the session's container path,
    // so extra mounts must not collide with it.
    let mut reserved = BTreeSet::new();
    if sidecar.workspace != super::SidecarWorkspaceAccess::None {
        reserved.insert(fold_container_path(cfg.workspace.container_path()));
    }
    check_mount_list(&sidecar.mounts, reserved, repo_root).map_err(|violation| {
        ConfigValidationError::SidecarMount {
            sidecar: sidecar_name.to_string(),
            violation,
        }
    })
}

fn check_capability_list(
    field: &'static str,
    capabilities: &[String],
) -> Result<BTreeSet<String>, SecurityRuleViolation> {
    let mut seen = BTreeSet::new();

    for capability in capabilities {
        let Some(normalized) = normalize_capability_name(capability) else {
            if super::capability_name_without_prefix(capability).is_empty() {
                return Err(SecurityRuleViolation::CapabilityNameEmpty { field });
            }
            return Err(SecurityRuleViolation::CapabilityNameInvalid {
                field,
                capability: capability.clone(),
            });
        };

        if !seen.insert(normalized.clone()) {
            return Err(SecurityRuleViolation::CapabilityNameDuplicate {
                field,
                capability: normalized,
            });
        }
    }

    Ok(seen)
}

/// Hold the primary `host-path` to the rules [`check_mount_list`] applies to
/// every extra mount: it must carry no `:`, and -- when a repo root is known
/// -- must exist and be a directory. Podman refuses a bind source that is
/// missing, or a `-v` value a `:` gave a fourth field, but only at `podman
/// run`, and without naming the key or the file that declared it.
///
/// The `:` rule is applied to the path *as declared* and not to what it
/// resolves to, which is the one place this differs from the extra mounts. An
/// undeclared `host-path` resolves to the repo root -- outrig's own pick, the
/// current directory when no config was found -- so a `:` there is a fact
/// about where the user is standing rather than anything a config said. A
/// session that mounts it is still refused, by the caller that knows whether
/// this launch mounts anything at all: `outrig mcp --attach` borrows a
/// running container and serializes no `-v`, and it used to be able to do
/// that from such a directory. See `refuse_workspace_field_separator` in the
/// CLI, which holds the resolved path to this rule for every launch that is
/// not an attach.
fn validate_workspace_host_path(
    cfg: &Config,
    repo_root: Option<&Path>,
) -> Result<(), ConfigValidationError> {
    // Structural, so it runs with or without a repo root, as the
    // container-path rules do: a `:` here malforms the `-v` value whatever it
    // resolves against.
    if has_field_separator(cfg.workspace.host_path()) {
        return Err(ConfigValidationError::WorkspaceHostFieldSeparator {
            path: cfg.workspace.host_path().to_path_buf(),
            declared_in: cfg.workspace.declared_in(),
        });
    }
    let Some(root) = repo_root else {
        return Ok(());
    };
    let resolved = cfg.workspace.resolved_host_path(root);
    let path = cfg.workspace.host_path().to_path_buf();
    let declared_in = cfg.workspace.declared_in();
    if !resolved.exists() {
        return Err(ConfigValidationError::WorkspaceHostMissing { path, declared_in });
    }
    if !resolved.is_dir() {
        return Err(ConfigValidationError::WorkspaceHostNotDirectory { path, declared_in });
    }
    Ok(())
}

/// Hold the primary `container-path` to the shape [`check_mount_list`] asks of
/// every extra mount: absolute, free of podman's `-v` field separator, and not
/// `/`. Podman refuses a relative one only once it creates the container,
/// after the image is built; it takes `/`, and the workspace then covers the
/// image's whole root filesystem. Structural, so it runs with or without a
/// repo root.
fn validate_workspace_container_path(cfg: &Config) -> Result<(), ConfigValidationError> {
    let path = cfg.workspace.container_path();
    if !path.is_absolute() {
        return Err(ConfigValidationError::WorkspaceContainerNotAbsolute {
            path: path.to_path_buf(),
        });
    }
    // Before the root check, as in `check_mount_list`: a path that carries one
    // is malformed as a whole, and folding it would report the fold instead.
    if has_field_separator(path) {
        return Err(ConfigValidationError::WorkspaceContainerFieldSeparator {
            path: path.to_path_buf(),
        });
    }
    if fold_container_path(path) == Path::new("/") {
        return Err(ConfigValidationError::WorkspaceContainerRoot {});
    }
    Ok(())
}

pub(super) fn validate_workspace_mounts(
    cfg: &Config,
    repo_root: Option<&Path>,
) -> Result<(), ConfigValidationError> {
    check_workspace_mounts(cfg, repo_root, workspace_container_path(cfg, repo_root))
}

/// Where the workspace appears in the container: its container path, or with
/// a binding its host path (`validate_bindings`), when that can be known.
pub(super) fn workspace_container_path(cfg: &Config, repo_root: Option<&Path>) -> Option<PathBuf> {
    match cfg.bindings.is_empty() && cfg.plugins.is_empty() {
        true => Some(cfg.workspace.container_path().to_path_buf()),
        false => cfg.workspace.known_host_path(repo_root),
    }
}

/// The paths of a session a program `outrig run-new` runs enters, checked before
/// anything of it starts. The workspace, when `mounted`, must be a directory.
/// Each mount's container path must be absolute, not `/`, and its own -- the
/// workspace's is reserved only when the workspace is mounted, so a session
/// without one can mount a directory at `/workspace`. No host directory, the
/// workspace's included, may be mounted twice. And with a binding, each
/// directory mounted must appear in the container at its host path, as a
/// configuration's must at its load: checked here too, since the program's
/// paths join after it, and the session's start finds out only once its
/// bindings' factories have run.
pub(crate) fn validate_session_paths(
    cfg: &Config,
    repo_root: &Path,
    mounted: bool,
) -> Result<(), ConfigValidationError> {
    if mounted {
        validate_workspace_host_path(cfg, Some(repo_root))?;
    }
    let reserved = workspace_container_path(cfg, Some(repo_root)).filter(|_| mounted);
    check_workspace_mounts(cfg, Some(repo_root), reserved)?;
    let workspace = mounted.then(|| lexical(&cfg.workspace.resolved_host_path(repo_root)));
    let mut hosts: BTreeSet<PathBuf> = workspace.into_iter().collect();
    for mount in &cfg.workspace.mounts {
        if !hosts.insert(lexical(&mount.resolved_host_path(repo_root))) {
            return Err(ConfigValidationError::WorkspaceMountHostDuplicate {
                path: mount.host_path().to_path_buf(),
                declared_in: mount.declared_in(),
            });
        }
    }
    check_binding_paths(cfg, Some(repo_root), mounted)
}

/// [`check_mount_list`] over the workspace's mounts, with `workspace` -- the
/// workspace's own container path, when it has one -- reserved, and each
/// violation stated in workspace terms.
fn check_workspace_mounts(
    cfg: &Config,
    repo_root: Option<&Path>,
    workspace: Option<PathBuf>,
) -> Result<(), ConfigValidationError> {
    let reserved = workspace
        .map(|path| fold_container_path(&path))
        .into_iter()
        .collect();
    check_mount_list(&cfg.workspace.mounts, reserved, repo_root).map_err(
        |violation| match violation {
            MountRuleViolation::ContainerNotAbsolute { path, declared_in } => {
                ConfigValidationError::WorkspaceMountContainerNotAbsolute { path, declared_in }
            }
            MountRuleViolation::ContainerRoot { declared_in } => {
                ConfigValidationError::WorkspaceMountContainerRoot { declared_in }
            }
            MountRuleViolation::ContainerDuplicate { path, declared_in } => {
                ConfigValidationError::WorkspaceMountContainerDuplicate { path, declared_in }
            }
            MountRuleViolation::HostMissing { path, declared_in } => {
                ConfigValidationError::WorkspaceMountHostMissing { path, declared_in }
            }
            MountRuleViolation::HostNotDirectory { path, declared_in } => {
                ConfigValidationError::WorkspaceMountHostNotDirectory { path, declared_in }
            }
            MountRuleViolation::HostFieldSeparator { path, declared_in } => {
                ConfigValidationError::WorkspaceMountHostFieldSeparator { path, declared_in }
            }
            MountRuleViolation::ContainerFieldSeparator { path, declared_in } => {
                ConfigValidationError::WorkspaceMountContainerFieldSeparator { path, declared_in }
            }
        },
    )
}

/// Scope-agnostic `[security]` rule violation. The image-config caller maps it
/// onto the per-image variants of [`ConfigValidationError`] that predate this
/// type; a sidecar's is carried whole by
/// [`ConfigValidationError::SidecarSecurity`]. Splitting the rule from the
/// block it failed in is what lets a sidecar's error say `sidecar`, where it
/// used to borrow the image variants and read `image "sidecars.<name>"`.
///
/// `Display` is the rule alone, with no owner prefix, so each caller supplies
/// the one its block wants: `image "coding": ` or `sidecar "tools": `.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SecurityRuleViolation {
    #[error("`{field}` capability name must not be empty")]
    #[non_exhaustive]
    CapabilityNameEmpty { field: &'static str },

    #[error(
        "`{field}` capability {capability:?} must match \
         ^[A-Z0-9_]+$ after optional CAP_ stripping"
    )]
    #[non_exhaustive]
    CapabilityNameInvalid {
        field: &'static str,
        capability: String,
    },

    #[error("`{field}` capability {capability:?} is declared more than once")]
    #[non_exhaustive]
    CapabilityNameDuplicate {
        field: &'static str,
        capability: String,
    },

    #[error("capability {capability:?} is listed in both `cap-drop` and `cap-add`")]
    #[non_exhaustive]
    CapabilityDropAddConflict { capability: String },

    #[error("`devices` entry must not be empty")]
    #[non_exhaustive]
    DevicePathEmpty {},

    #[error("`devices` entry {device:?} must be an absolute path")]
    #[non_exhaustive]
    DevicePathRelative { device: String },

    #[error(
        "`devices` entry {device:?} is malformed: {detail}; expected \
         `<host-path>[:<container-path>][:<permissions>]`"
    )]
    #[non_exhaustive]
    DevicePathMalformed { device: String, detail: String },

    #[error("`devices` entry {device:?} is declared more than once")]
    #[non_exhaustive]
    DevicePathDuplicate { device: String },

    #[error("`unmask` entry must not be empty")]
    #[non_exhaustive]
    UnmaskPathEmpty {},

    #[error("`unmask` entry {path:?} must be an absolute path or `ALL`")]
    #[non_exhaustive]
    UnmaskPathRelative { path: String },

    #[error(
        "`unmask` entry {path:?} must not contain `:`; podman splits an \
         unmask value on it, so declare one path per entry"
    )]
    #[non_exhaustive]
    UnmaskPathListSeparator { path: String },

    #[error("`unmask` entry {path:?} is declared more than once")]
    #[non_exhaustive]
    UnmaskPathDuplicate { path: String },

    #[error(
        "`unmask` entry {path:?} must be spelled `ALL`; podman only lifts \
         the read-only paths for that exact casing, so {path:?} would leave `/sys/fs/cgroup` \
         read-only while looking like a full unmask"
    )]
    #[non_exhaustive]
    UnmaskAllNotCanonical { path: String },

    #[error(
        "`unmask` must be exactly [\"ALL\"] when it lists `ALL`; podman \
         applies the full unmask only when `ALL` comes first, and every other entry is \
         redundant beside it"
    )]
    #[non_exhaustive]
    UnmaskAllNotAlone {},

    #[error(
        "`unmask` entry {path:?} {detail}; podman logs a pattern syntax \
         error and leaves the path masked instead of failing the launch"
    )]
    #[non_exhaustive]
    UnmaskPathBadGlob { path: String, detail: &'static str },
}

/// Scope-agnostic mount-list rule violation. The workspace caller maps it
/// onto its pre-existing per-rule variants; sidecar (and future) callers
/// wrap it whole and render via `Display`.
///
/// Every variant names the file that declared the offending entry, because
/// [`merge`] *concatenates* the global and repo mount lists: a bare path in the
/// message is ambiguous between two files even when the rule broken has nothing
/// to do with path resolution.
///
/// [`merge`]: super::merge
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MountRuleViolation {
    #[error(
        "container-path {path:?} must be absolute{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    ContainerNotAbsolute {
        path: PathBuf,
        /// The config file that declared this mount, or `None` for a
        /// hand-built entry -- see [`MountConfig::config_source`], the public
        /// accessor for the same provenance. Every variant below carries this
        /// field with the same meaning.
        ///
        /// [`MountConfig::config_source`]: super::MountConfig::config_source
        declared_in: Option<PathBuf>,
    },

    #[error("container-path must not be /{}", declared_in_clause(declared_in))]
    #[non_exhaustive]
    ContainerRoot {
        /// The one handle this rule offers: the message carries no path at all.
        declared_in: Option<PathBuf>,
    },

    #[error(
        "container-path {path:?} is declared more than once{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    ContainerDuplicate {
        path: PathBuf,
        /// The file that declared the *rejected* entry -- the later of the two,
        /// which is the one to edit. The path it collides with may have come
        /// from the other file, or from the block's own reserved set; neither is
        /// tracked, so this deliberately does not claim to name both sides.
        declared_in: Option<PathBuf>,
    },

    #[error("host-path {path:?} does not exist{}", declared_in_clause(declared_in))]
    #[non_exhaustive]
    HostMissing {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "host-path {path:?} is not a directory{}",
        declared_in_clause(declared_in)
    )]
    #[non_exhaustive]
    HostNotDirectory {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "host-path {path:?} must not contain `:`{}; {}",
        declared_in_clause(declared_in),
        BIND_MOUNT_COLON_DETAIL
    )]
    #[non_exhaustive]
    HostFieldSeparator {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },

    #[error(
        "container-path {path:?} must not contain `:`{}; {}",
        declared_in_clause(declared_in),
        BIND_MOUNT_COLON_DETAIL
    )]
    #[non_exhaustive]
    ContainerFieldSeparator {
        path: PathBuf,
        declared_in: Option<PathBuf>,
    },
}

/// Why a `:` in a bind-mount path is refused here rather than at launch. Every
/// `*FieldSeparator` message ends with it, so the two scopes say the same
/// thing.
const BIND_MOUNT_COLON_DETAIL: &str = "podman reads a `-v` value as \
     `<host>:<container>[:<options>]`, so a path carrying one becomes a \
     fourth field the engine refuses at launch";

/// Whether a path carries podman's `-v` field separator.
///
/// Checked on both halves of every bind mount, and on the primary workspace,
/// because [`append_bind_mount`] renders them into one colon-joined value:
/// `<host>:<container>:<options>`. A path with a `:` makes that four fields,
/// which podman refuses -- after the image is acquired and naming neither the
/// key nor the file. It is a shape error, not an injection: the options podman
/// would act on live only in the third field, and a path cannot reach it
/// without pushing the real options further right, where podman stops reading.
///
/// A host path that happens to exist with a `:` in its name is unreachable by
/// this route, and podman offers no escape for one in a `-v`; the `--mount`
/// form would take it. Refusing it is what lets a diagnostic name the key and
/// the file.
///
/// [`append_bind_mount`]: crate::container
fn has_field_separator(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().contains(&b':')
}

/// An absolute in-container path with `.` and `..` folded by component, the way
/// podman cleans a destination before it compares them. `..` at the root stays
/// at the root. Lexical: there is no filesystem to resolve against, and
/// `Path` equality alone never folds `..`. A relative path folds as if it were
/// absolute, so an empty one is `/`: a caller that treats empty as "none" says
/// so before it folds.
pub(crate) fn fold_container_path(path: &Path) -> PathBuf {
    let mut folded = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::ParentDir => {
                folded.pop();
            }
            Component::Normal(part) => folded.push(part),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    folded
}

/// Shared rules for any bind-mount list: absolute container paths, never `/`,
/// neither half *as declared* carrying podman's `-v` field separator, no
/// duplicates (including against `reserved` paths already claimed by the
/// owning block), and -- when a repo root is known -- host paths that exist
/// and are directories.
pub(super) fn check_mount_list(
    mounts: &[super::MountConfig],
    mut reserved: BTreeSet<PathBuf>,
    repo_root: Option<&Path>,
) -> Result<(), MountRuleViolation> {
    for mount in mounts {
        // Per entry, not per list: the list may be a concatenation of two files.
        let declared_in = mount.declared_in();

        // Both halves, as declared: a `:` makes the rendered `-v` value a
        // different shape rather than a different path, so the entry is
        // malformed whatever it points at. Structural, like the container
        // rules below -- checked here even with no repo root, since the rule
        // is about the spelling and not about what is on disk. An undeclared
        // container path is the host path, so the host half covers it.
        if let Some(container) = mount.declared_container_path()
            && has_field_separator(container)
        {
            return Err(MountRuleViolation::ContainerFieldSeparator {
                path: container.to_path_buf(),
                declared_in,
            });
        }
        if has_field_separator(mount.host_path()) {
            return Err(MountRuleViolation::HostFieldSeparator {
                path: mount.host_path().to_path_buf(),
                declared_in,
            });
        }
        // An undeclared container path is the host path, which can only be
        // judged once it can be resolved.
        if let Some(container) = mount.known_container_path(repo_root) {
            if !container.is_absolute() {
                return Err(MountRuleViolation::ContainerNotAbsolute {
                    path: container,
                    declared_in,
                });
            }
            let folded = fold_container_path(&container);
            if folded == Path::new("/") {
                return Err(MountRuleViolation::ContainerRoot { declared_in });
            }
            if !reserved.insert(folded) {
                return Err(MountRuleViolation::ContainerDuplicate {
                    path: container,
                    declared_in,
                });
            }
        }

        if let Some(root) = repo_root {
            let resolved = mount.resolved_host_path(root);
            // Deliberately no `:` check on the resolved path, for the reason
            // `validate_workspace_host_path` gives: what a clean path resolves
            // *through* is a fact about this machine and this launch, not
            // about the config, and a launch that serializes no mount at all
            // (`outrig mcp --attach`) must not be stopped by it. The CLI's
            // `refuse_mount_field_separators` holds the resolved paths to the
            // rule for every launch that does mount.
            if !resolved.exists() {
                return Err(MountRuleViolation::HostMissing {
                    path: mount.host_path().to_path_buf(),
                    declared_in,
                });
            }
            if !resolved.is_dir() {
                return Err(MountRuleViolation::HostNotDirectory {
                    path: mount.host_path().to_path_buf(),
                    declared_in,
                });
            }
        }
    }

    Ok(())
}

/// Every `[bindings.<name>]` entry, and -- when there is one -- that every
/// mounted directory can appear in the container at its host path.
fn validate_bindings(cfg: &Config, repo_root: Option<&Path>) -> Result<(), ConfigValidationError> {
    let plugins = super::plugin_bindings(cfg)?;
    for (name, binding) in cfg.bindings.iter().chain(&plugins) {
        validate_binding(name, binding)?;
    }
    check_binding_paths(cfg, repo_root, true)
}

/// With a binding, that every directory a session mounts can appear in the
/// container at its host path: the workspace, when `workspace` says it is
/// mounted, and each mount.
fn check_binding_paths(
    cfg: &Config,
    repo_root: Option<&Path>,
    workspace: bool,
) -> Result<(), ConfigValidationError> {
    if cfg.bindings.is_empty() && cfg.plugins.is_empty() {
        return Ok(());
    }
    let same = |key: String, container: &Path, host: Option<PathBuf>, declared_in| match host {
        Some(host) if super::lexical(container) != host => {
            Err(ConfigValidationError::BindingContainerPath {
                key,
                container: container.to_path_buf(),
                host,
                declared_in,
            })
        }
        _ => Ok(()),
    };
    if workspace && let Some(container) = cfg.workspace.declared_container_path() {
        same(
            "workspace.container-path".to_string(),
            container,
            cfg.workspace.known_host_path(repo_root),
            cfg.workspace.declared_in(),
        )?;
    }
    for (index, mount) in cfg.workspace.mounts.iter().enumerate() {
        if let Some(container) = mount.declared_container_path() {
            same(
                format!("workspace.mounts[{index}].container-path"),
                container,
                mount.known_host_path(repo_root),
                mount.declared_in(),
            )?;
        }
    }
    Ok(())
}

/// One binding's own rules: its name, factory, description and requirements.
pub(crate) fn validate_binding(name: &str, binding: &Binding) -> Result<(), ConfigValidationError> {
    let declared_in = binding.declared_in();
    check_binding_name(name, declared_in.clone())?;
    if !binding_factory_re().is_match(&binding.factory) {
        return Err(ConfigValidationError::BindingFactory {
            name: name.to_string(),
            factory: binding.factory.clone(),
            declared_in,
        });
    }
    if binding.description.trim().is_empty() {
        return Err(ConfigValidationError::BindingDescriptionEmpty {
            name: name.to_string(),
            declared_in,
        });
    }
    if let Some(reason) = crate::python::install::requirement_problem(&binding.requires) {
        return Err(ConfigValidationError::BindingRequires {
            name: name.to_string(),
            reason,
            declared_in,
        });
    }
    Ok(())
}

/// Python's keywords, which no binding may be named: the name is bound as a
/// global in every kernel, and code could not spell it.
const PYTHON_KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// A binding's name is a global in every kernel, so it must be one Python can
/// spell and one the interpreter has not taken: `runtime`, `asyncio`, the
/// `outrig` module, or a module's own `__dunder__` attributes.
pub(crate) fn check_binding_name(
    name: &str,
    declared_in: Option<PathBuf>,
) -> Result<(), ConfigValidationError> {
    if !binding_name_re().is_match(name) || PYTHON_KEYWORDS.contains(&name) {
        return Err(ConfigValidationError::BindingName {
            name: name.to_string(),
            declared_in,
        });
    }
    let taken = match name {
        "runtime" => Some("the runtime"),
        "asyncio" => Some("the asyncio module"),
        "outrig" => Some("the outrig module"),
        _ if name.len() > 4 && name.starts_with("__") && name.ends_with("__") => {
            Some("Python's own module attributes")
        }
        _ => None,
    };
    match taken {
        Some(taken) => Err(ConfigValidationError::BindingNameTaken {
            name: name.to_string(),
            taken,
            declared_in,
        }),
        None => Ok(()),
    }
}

fn binding_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("binding-name regex compiles"))
}

/// `module:callable`: a dotted module path, then the name of a callable in it.
fn binding_factory_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)*:[A-Za-z_][A-Za-z0-9_]*$")
            .expect("binding-factory regex compiles")
    })
}

pub(crate) fn is_valid_mcp_server_name(server: &str) -> bool {
    mcp_server_name_re().is_match(server)
}

/// Why a name can't key a build image's `[images.<name>]` block, from
/// [`check_build_image_name`].
///
/// The name becomes the repository of the image's tag (`<name>:<hash>`), so it
/// is held to the path-component grammar of podman's image references:
/// lowercase letters and digits, separated by one `.`, one or two `_`, or a
/// run of `-` (`^[a-z0-9]+(([._]|__|-+)[a-z0-9]+)*$`), and to at most 237
/// characters.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum BuildImageNameError {
    /// The name is empty.
    #[error("a build image's name can't be empty")]
    Empty,

    /// The name holds `character`, which is none of a lowercase ASCII letter,
    /// a digit, `.`, `_`, or `-`. The first such character is reported.
    #[error(
        "a build image's name becomes its repository, which can't hold {character:?}: \
         only lowercase letters, digits, `.`, `_`, and `-`"
    )]
    InvalidCharacter { character: char },

    /// The name starts or ends with the separator `separator`.
    #[error(
        "a build image's name becomes its repository, which must start and end with a \
         lowercase letter or digit, not {separator:?}"
    )]
    SeparatorAtEdge { separator: char },

    /// Between two of its parts, the name has the run of separators
    /// `separator`, which is none of one `.`, one or two `_`, or a run of `-`.
    #[error(
        "a build image's name becomes its repository, which can't separate its parts \
         with {separator:?}: only one `.`, one or two `_`, or a run of `-`"
    )]
    InvalidSeparator { separator: String },

    /// The name is `len` characters, over the `max` its tag's repository can
    /// be. Buildah normalizes a short name to `docker.io/library/<name>` and
    /// refuses a repository over 255 characters.
    #[error(
        "a build image's name becomes its repository, which can't be longer than {max} \
         characters, and this one is {len}"
    )]
    TooLong { len: usize, max: usize },
}

/// The longest a build image's name can be: the 255 characters buildah allows
/// a repository, less the 18 of the `docker.io/library/` it prepends to a
/// short name.
const BUILD_IMAGE_NAME_MAX_LEN: usize = 255 - "docker.io/library/".len();

/// Checks that `name` can key a build image's `[images.<name>]` block, the one
/// that sets `dockerfile` and `context`, and says what's wrong when it can't.
/// An `image-name` block's key is only a label and isn't held to this.
///
/// A name that passes is also a single path component: it's neither `.` nor
/// `..`, and it holds no `/`.
pub fn check_build_image_name(name: &str) -> Result<(), BuildImageNameError> {
    let is_separator = |c: char| matches!(c, '.' | '_' | '-');
    if name.is_empty() {
        return Err(BuildImageNameError::Empty);
    }
    if let Some(character) = name
        .chars()
        .find(|&c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || is_separator(c)))
    {
        return Err(BuildImageNameError::InvalidCharacter { character });
    }
    // Only ASCII is left, so bytes are characters.
    if name.len() > BUILD_IMAGE_NAME_MAX_LEN {
        return Err(BuildImageNameError::TooLong {
            len: name.len(),
            max: BUILD_IMAGE_NAME_MAX_LEN,
        });
    }
    if let Some(separator) = [name.chars().next(), name.chars().next_back()]
        .into_iter()
        .flatten()
        .find(|&c| is_separator(c))
    {
        return Err(BuildImageNameError::SeparatorAtEdge { separator });
    }
    // Every run of separators sits between two parts now, and has to be a
    // single one of the grammar's.
    if let Some(run) = name
        .split(|c: char| !is_separator(c))
        .filter(|run| !run.is_empty())
        .find(|run| !matches!(*run, "." | "_" | "__") && run.bytes().any(|b| b != b'-'))
    {
        return Err(BuildImageNameError::InvalidSeparator {
            separator: run.to_string(),
        });
    }
    Ok(())
}

pub(crate) fn mcp_command_is_empty(spec: &McpServerSpec) -> bool {
    match spec {
        McpServerSpec::Short(cmd) => cmd.is_empty(),
        McpServerSpec::Full {
            command: Some(cmd), ..
        } => cmd.is_empty(),
        // The no-command form is entrypoint-stdio when the entry names a
        // container -- inline `image` or a named `sidecar` -- whose ENTRYPOINT
        // is then the server, or a URL the host dials. Naming none leaves
        // nothing to run.
        McpServerSpec::Full { command: None, .. } => !spec.is_placed() && !spec.is_url(),
    }
}

fn validate_tool_call_max(path: &str, value: u32) -> Result<(), ConfigValidationError> {
    if !(1..=TOOL_CALL_MAX_LIMIT).contains(&value) {
        return Err(ConfigValidationError::ToolCallMaxOutOfRange {
            path: path.to_string(),
            value,
            max: TOOL_CALL_MAX_LIMIT,
        });
    }
    Ok(())
}

fn validate_subagent_depth_max(path: &str, value: u32) -> Result<(), ConfigValidationError> {
    if !(1..=SUBAGENT_DEPTH_MAX_CEILING).contains(&value) {
        return Err(ConfigValidationError::SubagentDepthMaxOutOfRange {
            path: path.to_string(),
            value,
            max: SUBAGENT_DEPTH_MAX_CEILING,
        });
    }
    Ok(())
}

/// The children's and model calls' limits one table sets, top level or an
/// `[agents.<name>]` block.
struct Limited {
    children_max: Option<u32>,
    model_concurrency_max: Option<u32>,
    requests_max: Option<u32>,
    token_budget: Option<u64>,
    model_request_limit: Option<u32>,
    model_request_warnings: Option<Vec<u32>>,
}

impl Limited {
    fn of_config(cfg: &Config) -> Self {
        Self {
            children_max: cfg.children_max,
            model_concurrency_max: cfg.model_concurrency_max,
            requests_max: cfg.requests_max,
            token_budget: cfg.token_budget,
            model_request_limit: cfg.model_request_limit,
            model_request_warnings: cfg.model_request_warnings.clone(),
        }
    }

    fn of_agent(agent: &Agent) -> Self {
        Self {
            children_max: agent.children_max,
            model_concurrency_max: agent.model_concurrency_max,
            requests_max: agent.requests_max,
            token_budget: agent.token_budget,
            model_request_limit: agent.model_request_limit,
            model_request_warnings: agent.model_request_warnings.clone(),
        }
    }
}

/// Each limit `limited` sets, held to its range; `prefix` is where the table
/// is -- `top-level ` or `agents.<name>.` -- for the key the error names.
fn validate_limits(prefix: &str, limited: &Limited) -> Result<(), ConfigValidationError> {
    let ranged = [
        ("children-max", limited.children_max, CHILDREN_MAX_CEILING),
        (
            "model-concurrency-max",
            limited.model_concurrency_max,
            MODEL_CONCURRENCY_MAX_CEILING,
        ),
        ("requests-max", limited.requests_max, REQUESTS_MAX_CEILING),
    ];
    for (key, value, ceiling) in ranged {
        if let Some(value) = value
            && !(1..=ceiling).contains(&value)
        {
            return Err(ConfigValidationError::LimitOutOfRange {
                path: format!("{prefix}{key}"),
                value: value.into(),
                min: 1,
                max: Some(ceiling.into()),
            });
        }
    }
    let unbounded = [
        ("token-budget".to_string(), limited.token_budget),
        (
            "model-request-limit".to_string(),
            limited.model_request_limit.map(u64::from),
        ),
    ];
    let warnings = limited.model_request_warnings.iter().flatten();
    let warnings = warnings.enumerate().map(|(i, warning)| {
        (
            format!("model-request-warnings[{i}]"),
            Some(u64::from(*warning)),
        )
    });
    for (key, value) in unbounded.into_iter().chain(warnings) {
        if value == Some(0) {
            return Err(ConfigValidationError::LimitOutOfRange {
                path: format!("{prefix}{key}"),
                value: 0,
                min: 1,
                max: None,
            });
        }
    }
    Ok(())
}

/// How [`ConfigValidationError::LimitOutOfRange`] words its range.
fn range_text(min: u64, max: Option<u64>) -> String {
    match max {
        Some(max) => format!("between {min} and {max}"),
        None => format!("at least {min}"),
    }
}

fn validate_subagent_width_max(path: &str, value: u32) -> Result<(), ConfigValidationError> {
    if !(1..=SUBAGENT_WIDTH_MAX_CEILING).contains(&value) {
        return Err(ConfigValidationError::SubagentWidthMaxOutOfRange {
            path: path.to_string(),
            value,
            max: SUBAGENT_WIDTH_MAX_CEILING,
        });
    }
    Ok(())
}

/// One-sided, unlike its siblings: `0` is a meaningful value (retries off), so
/// there is no floor to enforce -- only a ceiling, because an absurd budget
/// wedges an interactive turn for as long as it names.
fn validate_retry_budget_secs(path: &str, value: u64) -> Result<(), ConfigValidationError> {
    if value > RETRY_BUDGET_SECS_CEILING {
        return Err(ConfigValidationError::RetryBudgetSecsTooLarge {
            path: path.to_string(),
            value,
            max: RETRY_BUDGET_SECS_CEILING,
        });
    }
    Ok(())
}

/// Two-sided, unlike the budget above: this bounds one attempt rather than
/// counting them, so `0` is not "no wait" but an immediate timeout -- reqwest
/// treats `Duration::ZERO` as a deadline already past, failing every request
/// before it can be answered. Both ends reject a config that parses and then
/// cannot work.
fn validate_request_timeout_secs(path: &str, value: u64) -> Result<(), ConfigValidationError> {
    if value == 0 {
        return Err(ConfigValidationError::RequestTimeoutSecsZero {
            path: path.to_string(),
            max: REQUEST_TIMEOUT_SECS_CEILING,
        });
    }
    if value > REQUEST_TIMEOUT_SECS_CEILING {
        return Err(ConfigValidationError::RequestTimeoutSecsTooLarge {
            path: path.to_string(),
            value,
            max: REQUEST_TIMEOUT_SECS_CEILING,
        });
    }
    Ok(())
}

/// A zero output ceiling leaves the model no room to answer, and the Anthropic
/// arm's cap against the published ceiling only lowers a value, so a `0` would
/// reach the wire as written. There is no upper bound here: the ceiling a model
/// allows is the provider's to state.
fn validate_max_tokens(path: &str, value: u32) -> Result<(), ConfigValidationError> {
    if value == 0 {
        return Err(ConfigValidationError::MaxTokensZero {
            path: path.to_string(),
        });
    }
    Ok(())
}

/// Hold a remote provider's `base-url` to what a request can be sent to: it
/// must parse as the `http::Uri` rig builds each request from, and name `http`
/// or `https`, the only schemes reqwest sends to. Anything else loads as a
/// string and then fails every request -- in rig's request builder if it does
/// not parse, with reqwest's `builder error` if its scheme is another -- and
/// neither error names the key.
///
/// `http::Uri` rather than the `url` crate reqwest parses with: the first is
/// already in this crate's tree, and the second would bring IDNA tables into
/// it. What only `url` refuses -- a port past 65535, say -- is left to the
/// first request, which the CLI's retry loop fails at once rather than
/// retrying.
///
/// The detail never quotes the value, which can carry credentials in its
/// userinfo. Naming the scheme is safe: `http::Uri` reads one only where `://`
/// follows it, so it ends before any userinfo begins.
fn validate_base_url(path: &str, value: &str) -> Result<(), ConfigValidationError> {
    let detail = match value.parse::<http::Uri>() {
        Err(e) => format!("it does not parse ({e})"),
        Ok(uri) => match uri.scheme_str() {
            Some("http" | "https") => return Ok(()),
            Some(scheme) => format!("its scheme is {scheme:?}"),
            None => "it has no scheme".to_string(),
        },
    };
    Err(ConfigValidationError::BaseUrlInvalid {
        path: path.to_string(),
        detail,
    })
}

/// The `call-timeout-secs` / `mcp-call-timeout-secs` range rule, shared with
/// the label and `image.toml` reads and the library's hand-built specs, so
/// every route a deadline can arrive by refuses the same values.
pub(crate) fn check_mcp_call_timeout_secs(
    path: &str,
    value: u64,
) -> Result<(), ConfigValidationError> {
    if mcp_call_timeout_secs_in_range(value) {
        return Ok(());
    }
    let (path, max) = (path.to_string(), MCP_CALL_TIMEOUT_SECS_CEILING);
    Err(if value == 0 {
        ConfigValidationError::McpCallTimeoutSecsZero { path, max }
    } else {
        ConfigValidationError::McpCallTimeoutSecsTooLarge { path, value, max }
    })
}

/// The one statement of the range [`check_mcp_call_timeout_secs`] enforces,
/// for the label and `image.toml` reads, which report it in their own error
/// types.
pub(crate) fn mcp_call_timeout_secs_in_range(value: u64) -> bool {
    (1..=MCP_CALL_TIMEOUT_SECS_CEILING).contains(&value)
}

fn validate_tool_result_max(path: &str, value: u32) -> Result<(), ConfigValidationError> {
    if value < TOOL_RESULT_MAX_FLOOR_BYTES {
        return Err(ConfigValidationError::ToolResultMaxTooSmall {
            path: path.to_string(),
            value,
            min: TOOL_RESULT_MAX_FLOOR_BYTES,
        });
    }
    if value > TOOL_RESULT_MAX_CEILING_BYTES {
        return Err(ConfigValidationError::ToolResultMaxTooLarge {
            path: path.to_string(),
            value,
            max: TOOL_RESULT_MAX_CEILING_BYTES,
        });
    }
    Ok(())
}

/// Validate the XOR constraint on model source fields: a row names either a
/// `provider` that serves it or an `alias` naming other models, never both and
/// never neither. The counterpart of [`validate_image_source`], and the check
/// that makes [`Model::source`] safe to call.
///
/// Every provider-shape field counts as a conflict, `max-tokens` included. An
/// alias carrying a ceiling for whichever candidate wins is coherent and may be
/// allowed later; "an alias has no provider-shape fields" is a rule with one
/// clause, while the same rule with an exception in it is two. Relaxing later
/// is additive; tightening later is not.
fn validate_model_source(model_name: &str, model: &Model) -> Result<(), ConfigValidationError> {
    if model.alias.is_some() {
        // The same collector the alias walk reports from, so a row rejected
        // here names exactly the fields it would name there.
        let mut conflicts: Vec<&'static str> = vec!["alias"];
        conflicts.extend(model.provider_shape_fields());
        if conflicts.len() > 1 {
            return Err(ConfigValidationError::ModelSourceConflict {
                model: model_name.to_string(),
                fields: conflicts,
            });
        }
        let model_name = || model_name.to_string();
        if model.strikes.is_some() && model.selection != Some(Selection::Sticky) {
            return Err(ConfigValidationError::ModelStrikesWithoutSticky {
                model: model_name(),
            });
        }
        if model.strikes == Some(0) {
            return Err(ConfigValidationError::ModelStrikesZero {
                model: model_name(),
            });
        }
        // Emptiness, dangling targets, and cycles are graph properties rather
        // than per-row ones, so `Config::model_candidates` owns them.
        return Ok(());
    }

    if model.provider.is_none() {
        return Err(ConfigValidationError::ModelSourceMissing {
            model: model_name.to_string(),
        });
    }
    if let Some(&field) = model.alias_shape_fields().first() {
        return Err(ConfigValidationError::ModelSelectionOnProvider {
            model: model_name.to_string(),
            field,
        });
    }
    Ok(())
}

/// The field rule every remote (HTTP) provider style shares: an `identifier`
/// is required. `style` names the style in diagnostics, so the message points
/// at the row the user wrote rather than at whichever remote provider happens
/// to be listed first.
fn validate_remote_model(
    style: &'static str,
    model_name: &str,
    model: &Model,
) -> Result<(), ConfigValidationError> {
    if model.identifier.is_none() {
        return Err(ConfigValidationError::RemoteModelMissingIdentifier {
            model: model_name.to_string(),
            style,
        });
    }
    Ok(())
}

fn mcp_server_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[a-zA-Z][a-zA-Z0-9_-]*$").expect("mcp server-name regex compiles")
    })
}

/// Sidecar names embed in container names (`outrig-<sid>-<sc>`), so they may
/// start with a digit but are otherwise the server-name alphabet.
fn sidecar_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]*$").expect("sidecar-name regex compiles")
    })
}

/// Validate the XOR constraint on image source fields: exactly one of
/// `image-name` or `dockerfile`+`context` must be set.
fn validate_image_source(
    image_name: &str,
    image: &ImageConfig,
    repo_root: Option<&Path>,
) -> Result<(), ConfigValidationError> {
    let has_image_name = image.image_name().is_some();
    let has_dockerfile = image.dockerfile().is_some();
    let has_context = image.context().is_some();

    if has_image_name {
        // image-name path: reject any build-path fields.
        let mut conflicts: Vec<&'static str> = vec!["image-name"];
        if has_dockerfile {
            conflicts.push("dockerfile");
        }
        if has_context {
            conflicts.push("context");
        }
        if conflicts.len() > 1 {
            return Err(ConfigValidationError::ImageSourceConflict {
                image: image_name.to_string(),
                fields: conflicts,
            });
        }
        if !image.build_args().is_empty() {
            return Err(ConfigValidationError::ImageNameWithBuildArgs {
                image: image_name.to_string(),
            });
        }
        let name = image.image_name().unwrap();
        // Trimmed, as `check_sidecar_image` holds a sidecar's `image` to: a
        // ref of nothing but blanks names no image either way, and left to
        // podman it surfaces at launch as `image not known`, naming neither
        // the key nor the file that declared it.
        if name.trim().is_empty() {
            return Err(ConfigValidationError::ImageNameEmpty {
                image: image_name.to_string(),
            });
        }
    } else {
        // Build path: require both dockerfile and context.
        match (has_dockerfile, has_context) {
            (false, false) => {
                return Err(ConfigValidationError::ImageSourceMissing {
                    image: image_name.to_string(),
                });
            }
            (true, false) => {
                return Err(ConfigValidationError::ImageHalfBuilt {
                    image: image_name.to_string(),
                    present: "dockerfile",
                    missing: "context",
                });
            }
            (false, true) => {
                return Err(ConfigValidationError::ImageHalfBuilt {
                    image: image_name.to_string(),
                    present: "context",
                    missing: "dockerfile",
                });
            }
            (true, true) => {}
        }

        // On-disk existence checks for the build path. Both paths resolve
        // against the directory of the file that declared them, so a global
        // image-config is checked where it actually lives; `path` stays the
        // raw config value and `declared_in` says which file to go edit.
        if let Some(root) = repo_root {
            let (df_path, ctx_path) = image.resolved_build_paths(root);
            if !df_path.exists() {
                return Err(ConfigValidationError::DockerfileMissing {
                    image: image_name.to_string(),
                    path: image.dockerfile().expect("build path").to_path_buf(),
                    declared_in: image.declared_in(),
                });
            }
            if !ctx_path.exists() {
                return Err(ConfigValidationError::ContextMissing {
                    image: image_name.to_string(),
                    path: image.context().expect("build path").to_path_buf(),
                    declared_in: image.declared_in(),
                });
            }
        }
    }

    Ok(())
}
