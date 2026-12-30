//! Curated facade for library callers. Composes existing primitives
//! (`image::ensure_image`, `Container`, `McpClient`) into a single
//! `launch -> tools/call_tool -> shutdown` flow that doesn't expose
//! internals like rig, the REPL, or session storage.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::process::Child;

use crate::config::{
    CapabilityProfile, Config, ContainerSecurity, EnvValue, ImageConfig, McpServerSpec,
    MountAccess, NetworkConfig, NetworkMode, NetworkPolicy, ResolvedEnvValue, SidecarStart,
    SidecarView, SidecarWorkspaceAccess, check_entrypoint_hosting, check_mcp_call_timeout_secs,
    check_sidecar_image, check_sidecar_name, check_view_exclusions, effective_mcp_call_timeout,
    is_valid_mcp_server_name,
};
use crate::container::{
    Container, ContainerCapabilities, ContainerCreateOptions, ContainerLaunchSpec, ContainerMount,
    ContainerWorkspace, ExecOptions, LABEL_SESSION, LABEL_SIDECAR, PrimaryView,
    embedded::{self, McpDeclarationSource},
    enter, mint_session_id,
    sidecar::{self, Placement, SessionMcpPlan},
};
use crate::error::{IoPathExt, OutrigError, Result, SidecarUnwindFailure};
use crate::image::{self, ImageTag};
use crate::mcp::McpClient;
use crate::mcp_content::{McpIcon, McpTool, McpToolAnnotations, McpToolResult};
use crate::network::NetworkInterceptor;
use crate::python::payload;

pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// The primary's engine call, not payload preparation or post-start setup.
/// Ended includes a failed call; dropping the launch during it emits no end.
pub(crate) enum ContainerStartProgress {
    Starting,
    Ended,
}

/// Where the container's image comes from. Either a Dockerfile + context
/// (built via buildah, with the project's content-addressed cache) or an
/// already-built image tag (used verbatim).
pub(crate) enum LaunchSource {
    Build {
        dockerfile: PathBuf,
        context: PathBuf,
        build_args: BTreeMap<String, EnvValue>,
    },
    Image {
        tag: String,
    },
}

/// Host directory mounted into the container as the workspace, plus the
/// in-container path it gets mounted at.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WorkspaceSpec {
    pub host: PathBuf,
    pub container: PathBuf,
}

impl WorkspaceSpec {
    /// Mount `host` as the workspace, visible at `container` inside.
    pub fn new(host: impl Into<PathBuf>, container: impl Into<PathBuf>) -> Self {
        Self {
            host: host.into(),
            container: container.into(),
        }
    }
}

/// Extra host directory mounted into the container.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MountSpec {
    pub host: PathBuf,
    pub container: PathBuf,
    pub access: MountAccess,
}

impl MountSpec {
    /// Mount `host` at `container` with the given access.
    pub fn new(
        host: impl Into<PathBuf>,
        container: impl Into<PathBuf>,
        access: MountAccess,
    ) -> Self {
        Self {
            host: host.into(),
            container: container.into(),
            access,
        }
    }
}

/// Container security policy applied at launch.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SecuritySpec {
    pub capabilities: CapabilitySpec,
    /// Host device nodes to pass through, one `--device=<path>` each.
    pub devices: Vec<String>,
    /// Whether to apply `--security-opt=no-new-privileges`. Clearing this
    /// restores setuid escalation inside the container; see
    /// `doc/concepts/containers.md`.
    pub no_new_privileges: bool,
    /// Paths to exclude from podman's default masking, one
    /// `--security-opt=unmask=<path>` each. A nested container runtime needs
    /// `/proc/*` here; see `doc/concepts/containers.md`.
    pub unmask: Vec<String>,
}

/// Hand-written rather than derived so that `no_new_privileges` defaults to
/// `true`. Devices and privilege escalation are deliberately siblings of
/// `capabilities` rather than fields inside [`CapabilitySpec`]: a device node
/// is not a capability, and `no_new_privs` is a separate process flag.
impl Default for SecuritySpec {
    fn default() -> Self {
        Self {
            capabilities: CapabilitySpec::default(),
            devices: Vec::new(),
            no_new_privileges: true,
            unmask: Vec::new(),
        }
    }
}

/// Linux capability profile plus explicit capability overrides.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct CapabilitySpec {
    pub profile: CapabilityProfile,
    pub cap_drop: Vec<String>,
    pub cap_add: Vec<String>,
}

impl CapabilitySpec {
    /// `profile` with no explicit per-capability overrides. Assign `cap_drop`
    /// / `cap_add` on the result to add them.
    pub fn new(profile: CapabilityProfile) -> Self {
        Self {
            profile,
            ..Self::default()
        }
    }
}

/// Network monitoring policy applied at launch.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct NetworkSpec {
    pub mode: NetworkMode,
    pub policy: Option<NetworkPolicy>,
}

impl NetworkSpec {
    /// The effective attachment policy. Default never initializes interception;
    /// audit deliberately ignores any saved filter rules.
    fn attachment_policy(&self) -> Result<Option<NetworkPolicy>> {
        match self.mode {
            NetworkMode::Default => Ok(None),
            NetworkMode::Audit => Ok(Some(NetworkPolicy::allow_all())),
            NetworkMode::Filter => {
                let policy = self.policy.clone().ok_or_else(|| {
                    OutrigError::Configuration(
                        "network filter mode requires a NetworkPolicy; use \
                         with_network_filter(policy)"
                            .into(),
                    )
                })?;
                policy.validate(true).map_err(OutrigError::Configuration)?;
                Ok(Some(policy))
            }
        }
    }
}

/// One MCP server hosted by a [`SidecarSpec`] sidecar, in either of the two
/// transports a sidecar supports.
///
/// The distinction is the same one the config path draws through
/// [`McpServerSpec::is_entrypoint_stdio`]: an exec-stdio server is one process
/// among many in a container that outlives it, while an entrypoint-stdio
/// server *is* the container process. Modeling it as two variants rather than
/// an optional command keeps "no command and no args" unrepresentable.
///
/// Deliberately not [`McpServerSpec`], which it otherwise resembles: that type
/// also carries the placement keys (`sidecar`, `image`, `view`) that decide
/// *which* container hosts a server, and here the enclosing [`SidecarSpec`]
/// has already answered that. A caller building a sidecar cannot express a
/// contradictory placement because there is nowhere to write one.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum SidecarServerSpec {
    /// Spawned with `podman exec -i` inside a running sidecar. Any number of
    /// these can share one container.
    #[non_exhaustive]
    ExecStdio {
        command: Vec<String>,
        env: BTreeMap<String, EnvValue>,
        /// This server's `tools/call` deadline in seconds; see
        /// [`SidecarServerSpec::with_call_timeout_secs`].
        call_timeout_secs: Option<u64>,
    },
    /// The container's own `ENTRYPOINT`, spoken to over `podman start
    /// --attach --interactive`. `args` are its positional arguments, which is
    /// how off-the-shelf MCP images take the directories they serve. A
    /// sidecar hosting one of these hosts nothing else: container lifetime is
    /// server lifetime.
    #[non_exhaustive]
    Entrypoint {
        args: Vec<String>,
        env: BTreeMap<String, EnvValue>,
        /// This server's `tools/call` deadline in seconds; see
        /// [`SidecarServerSpec::with_call_timeout_secs`].
        call_timeout_secs: Option<u64>,
    },
}

impl SidecarServerSpec {
    /// A server exec'd as `command`, with no extra environment. Mirrors
    /// [`McpServerSpec::exec`].
    pub fn exec(command: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::ExecStdio {
            command: command.into_iter().map(Into::into).collect(),
            env: BTreeMap::new(),
            call_timeout_secs: None,
        }
    }

    /// A server that is its container's `ENTRYPOINT`, handed `args`. Mirrors
    /// [`McpServerSpec::entrypoint`] -- the image comes from the enclosing
    /// [`SidecarSpec`], so it is not repeated here.
    pub fn entrypoint(args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::Entrypoint {
            args: args.into_iter().map(Into::into).collect(),
            env: BTreeMap::new(),
            call_timeout_secs: None,
        }
    }

    /// Environment for the server process, resolved at spawn time. Sealed
    /// variants cannot be updated field-wise from outside, so this is the
    /// only way to attach one.
    pub fn with_env(mut self, env: BTreeMap<String, EnvValue>) -> Self {
        match &mut self {
            Self::ExecStdio { env: slot, .. } | Self::Entrypoint { env: slot, .. } => *slot = env,
        }
        self
    }

    /// This server's own `tools/call` deadline in seconds, in place of the
    /// session's. Mirrors [`McpServerSpec::with_call_timeout_secs`], and is
    /// range-checked the same way when the sidecar starts.
    pub fn with_call_timeout_secs(mut self, secs: u64) -> Self {
        match &mut self {
            Self::ExecStdio {
                call_timeout_secs: slot,
                ..
            }
            | Self::Entrypoint {
                call_timeout_secs: slot,
                ..
            } => *slot = Some(secs),
        }
        self
    }

    /// This server's own `tools/call` deadline in seconds, if it declares one.
    pub fn call_timeout_secs(&self) -> Option<u64> {
        match self {
            Self::ExecStdio {
                call_timeout_secs, ..
            }
            | Self::Entrypoint {
                call_timeout_secs, ..
            } => *call_timeout_secs,
        }
    }

    /// The argv to exec, or `None` for the entrypoint form.
    pub fn command(&self) -> Option<&[String]> {
        match self {
            Self::ExecStdio { command, .. } => Some(command),
            Self::Entrypoint { .. } => None,
        }
    }

    /// Positional arguments for the entrypoint form. Always empty for
    /// exec-stdio, which carries a full argv already.
    pub fn args(&self) -> &[String] {
        match self {
            Self::ExecStdio { .. } => &[],
            Self::Entrypoint { args, .. } => args,
        }
    }

    /// The declared (still-unresolved) environment.
    pub fn env(&self) -> &BTreeMap<String, EnvValue> {
        match self {
            Self::ExecStdio { env, .. } | Self::Entrypoint { env, .. } => env,
        }
    }

    /// Whether this server is its container's `ENTRYPOINT`.
    pub fn is_entrypoint(&self) -> bool {
        matches!(self, Self::Entrypoint { .. })
    }
}

/// Description of one sidecar container: image (a raw podman ref, used
/// verbatim like [`LaunchSpec::from_image`]), workspace visibility, filesystem
/// view, extra mounts, security policy, and the MCP servers it hosts. Passed
/// to [`Outrig::add_sidecar`] mid-session or declared at launch via
/// [`LaunchSpec::with_sidecar`].
///
/// The fields mirror `[sidecars.<sc>]`, minus `start` and `on-failure`: a
/// library caller starts a sidecar by calling [`Outrig::add_sidecar`], and
/// [`LaunchSpec::with_sidecar`] is abort-only by design. The optional network
/// override is library-only; TOML sidecars inherit the session policy.
///
/// Config-name image resolution (the `[images.<name>]` lookup the CLI
/// performs) is out of facade scope: callers who want a built image run
/// `image::ensure_image` themselves and pass the resulting tag.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SidecarSpec {
    pub name: String,
    pub(crate) image: String,
    pub workspace: SidecarWorkspaceAccess,
    /// Whether the sidecar runs against the primary container's filesystem
    /// view. [`SidecarView::Primary`] is entrypoint-stdio only, mutually
    /// exclusive with `workspace`, and needs the `outrig-enter` helper.
    pub view: SidecarView,
    pub mounts: Vec<MountSpec>,
    /// Names of session resources visible in this sidecar.
    pub resources: Vec<String>,
    pub security: SecuritySpec,
    /// None inherits the session policy. Some replaces it for this container,
    /// including an explicit [`NetworkMode::Default`] to disable interception.
    /// This override is library-only; TOML sidecars inherit the global policy.
    /// Boxed to keep the optional override pointer-sized in sidecar placements.
    pub network: Option<Box<NetworkSpec>>,
    pub servers: BTreeMap<String, SidecarServerSpec>,
}

impl SidecarSpec {
    /// A sidecar named `name` running `image` (a podman ref used verbatim,
    /// no build or pull): no workspace view, its own filesystem view, no
    /// mounts, default security, inherited network policy, no servers.
    pub fn from_image(name: impl Into<String>, image: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            image: image.into(),
            workspace: SidecarWorkspaceAccess::None,
            view: SidecarView::None,
            mounts: Vec::new(),
            resources: Vec::new(),
            security: SecuritySpec::default(),
            network: None,
            servers: BTreeMap::new(),
        }
    }

    fn effective_network<'a>(&'a self, session: &'a NetworkSpec) -> &'a NetworkSpec {
        self.network.as_deref().unwrap_or(session)
    }

    /// How much of the session workspace the sidecar sees (default: none).
    pub fn with_workspace_access(mut self, access: SidecarWorkspaceAccess) -> Self {
        self.workspace = access;
        self
    }

    /// Run the sidecar's server against the primary container's filesystem
    /// view (default: its own image's). [`SidecarView::Primary`] is a real
    /// posture change -- see [`Outrig::add_sidecar`].
    pub fn with_view(mut self, view: SidecarView) -> Self {
        self.view = view;
        self
    }

    pub fn with_mount(mut self, mount: MountSpec) -> Self {
        self.mounts.push(mount);
        self
    }

    pub fn with_mounts(mut self, mounts: impl IntoIterator<Item = MountSpec>) -> Self {
        self.mounts.extend(mounts);
        self
    }

    pub fn with_security(mut self, security: SecuritySpec) -> Self {
        self.security = security;
        self
    }

    /// Override the session's network mode for this sidecar. Filter mode needs
    /// a policy supplied by [`Self::with_network_filter`]; it does not borrow
    /// the session's filter rules. Audit mode allows and records all traffic.
    pub fn with_network_mode(mut self, mode: NetworkMode) -> Self {
        self.network.get_or_insert_with(Box::default).mode = mode;
        self
    }

    /// Filter this sidecar with its own policy, replacing the session's policy.
    pub fn with_network_filter(mut self, policy: NetworkPolicy) -> Self {
        self.network = Some(Box::new(NetworkSpec {
            mode: NetworkMode::Filter,
            policy: Some(policy),
        }));
        self
    }

    /// Host an exec-stdio MCP server named `name` running `command`.
    pub fn with_server(self, name: impl Into<String>, command: Vec<String>) -> Self {
        self.with_server_env(name, command, BTreeMap::new())
    }

    /// [`SidecarSpec::with_server`] plus per-server environment variables.
    pub fn with_server_env(
        self,
        name: impl Into<String>,
        command: Vec<String>,
        env: BTreeMap<String, EnvValue>,
    ) -> Self {
        self.with_server_spec(name, SidecarServerSpec::exec(command).with_env(env))
    }

    /// Host this container's `ENTRYPOINT` as an MCP server named `name`,
    /// handing it `args`. No command is written anywhere: the image supplies
    /// it. Such a sidecar hosts exactly this one server.
    pub fn with_entrypoint_server(
        self,
        name: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.with_server_spec(name, SidecarServerSpec::entrypoint(args))
    }

    /// Host `server` under `name`. The general form the other `with_*server`
    /// methods are shorthands for -- reach for it when a server needs
    /// environment as well as the entrypoint form:
    /// `with_server_spec("fs", SidecarServerSpec::entrypoint(args).with_env(env))`.
    pub fn with_server_spec(mut self, name: impl Into<String>, server: SidecarServerSpec) -> Self {
        self.servers.insert(name.into(), server);
        self
    }
}

/// How [`Outrig::launch`] handles MCP servers declared in an image's
/// `org.outrig.mcp` label.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum EmbeddedMcpPolicy {
    /// Merge image-embedded declarations with the launch spec's MCP map.
    /// Launch-spec entries replace image entries with the same server name,
    /// and a spec built by [`LaunchSpec::from_config`] also keeps an image
    /// entry out of the primary when the config placed a server of that name
    /// in a sidecar.
    #[default]
    Merge,
    /// Ignore image-embedded declarations and use only the launch spec's MCP map.
    Ignore,
}

impl From<&ContainerSecurity> for SecuritySpec {
    fn from(security: &ContainerSecurity) -> Self {
        Self {
            capabilities: CapabilitySpec {
                profile: security.capability_profile,
                cap_drop: security.cap_drop.clone(),
                cap_add: security.cap_add.clone(),
            },
            devices: security.devices.clone(),
            no_new_privileges: security.no_new_privileges,
            unmask: security.unmask.clone(),
        }
    }
}

impl From<&CapabilitySpec> for ContainerCapabilities {
    fn from(capabilities: &CapabilitySpec) -> Self {
        Self {
            profile: capabilities.profile,
            cap_drop: capabilities.cap_drop.clone(),
            cap_add: capabilities.cap_add.clone(),
        }
    }
}

/// The capability third of a `[security]` block, in the shape `podman` wants.
/// Lives here rather than at each call site because both types are
/// `#[non_exhaustive]`: a new capability knob can only be wired through inside
/// this crate, so a caller's own copy of this mapping would keep compiling
/// while silently dropping it.
impl From<&ContainerSecurity> for ContainerCapabilities {
    fn from(security: &ContainerSecurity) -> Self {
        Self {
            profile: security.capability_profile,
            cap_drop: security.cap_drop.clone(),
            cap_add: security.cap_add.clone(),
        }
    }
}

/// The `[network]` block in the shape [`Outrig::launch`] consumes. Lives here
/// for the same reason the `ContainerSecurity` conversions above do: both
/// types are `#[non_exhaustive]`, so a new network key can only be wired
/// through inside this crate, and a caller's own copy of this mapping would
/// keep compiling while silently dropping it.
///
/// Only [`NetworkMode::Filter`] carries a policy. Audit mode gets an
/// allow-everything policy from the interceptor itself, so copying the
/// config's rules in would be dead weight that arms itself the moment a caller
/// assigns to the public `mode` field. No wildcard arm, deliberately: a fourth
/// mode must fail to compile here rather than quietly lower as "no policy".
impl From<&NetworkConfig> for NetworkSpec {
    fn from(network: &NetworkConfig) -> Self {
        let mode = network.mode();
        Self {
            mode,
            policy: match mode {
                NetworkMode::Filter => Some(network.policy()),
                NetworkMode::Default | NetworkMode::Audit => None,
            },
        }
    }
}

/// Description of one container launch: image source, optional workspace
/// mount, MCP servers to start inside, the directory to land per-server
/// stderr in, and the session id the containers are named and labeled for.
#[non_exhaustive]
pub struct LaunchSpec {
    pub(crate) source: LaunchSource,
    pub workspace: Option<WorkspaceSpec>,
    pub mounts: Vec<MountSpec>,
    /// Read-only slots. Launch refuses these until the resource runtime is available.
    pub resources: Vec<crate::resources::ResourceSpec>,
    /// Operator-supplied source authority; no agent roots by default.
    pub resource_policy: crate::config::ResourcePolicy,
    pub security: SecuritySpec,
    pub network: NetworkSpec,
    pub embedded_mcp_policy: EmbeddedMcpPolicy,
    /// The host variables a server the primary image's `org.outrig.mcp` label
    /// declares may reference in its `env` as `${VAR}`, under
    /// [`EmbeddedMcpPolicy::Merge`].
    ///
    /// A label is text the image's author wrote, and a reference in it is read
    /// from this process's environment and handed to the server, so
    /// [`Outrig::launch`] refuses a label entry that names a variable not
    /// listed here ([`OutrigError::EmbeddedMcpEnvRef`]). Empty by default,
    /// which allows no reference, as the global config's `[repo] env-allow`
    /// does; [`LaunchSpec::from_config`] fills it from that list. An entry that
    /// is not a variable name (`^[A-Z_][A-Z0-9_]*$`) allows nothing, since no
    /// reference can match it. Entries in [`mcp`](Self::mcp) are the caller's
    /// own and are not held to it, and neither is a label entry `mcp` replaces
    /// by name. Set it with
    /// [`with_embedded_mcp_env_allow`](Self::with_embedded_mcp_env_allow).
    pub embedded_mcp_env_allow: Vec<String>,
    pub mcp: BTreeMap<String, McpServerSpec>,
    /// Names of the servers the config placed outside the primary: in a
    /// sidecar, including a `start = "manual"` one that `from_config` does not
    /// carry. They are absent from `mcp` either way, so without this a name the
    /// config moved looks like one it never mentioned, and `launch` would
    /// import the primary image's label entry of that name. Set by
    /// `from_config` and empty otherwise. It is derived once: a caller who later
    /// removes the sidecar from `sidecars` loses the server rather than
    /// falling back to the label's.
    placed_elsewhere: BTreeSet<String>,
    /// What a configuration's image block declares of MCP, for a session's
    /// MCP table to start: set by [`container_spec`](crate::harness::container_spec),
    /// which leaves those servers out of the launch itself, so a session given
    /// the spec starts them under its own rules. `None` otherwise, and never
    /// read by [`Outrig::launch`].
    pub(crate) configured_mcp: Option<ConfiguredMcp>,
    pub sidecars: Vec<SidecarSpec>,
    /// The id the session's containers carry. The primary is named
    /// `outrig-<id>` and labeled `org.outrig.session=<id>`; a sidecar is
    /// `outrig-<id>-<name>` with the same label; the event log's `source` is
    /// `/outrig/session/<id>`, and the network audit's session id is `<id>`.
    /// `None` has [`Outrig::launch`] mint one, `yyyymmddTHHMMSS-xxxx` in UTC,
    /// as `outrig run` does. Podman names must match
    /// `[a-zA-Z0-9][a-zA-Z0-9_.-]*`, so an id must be non-empty and use only
    /// ASCII letters, digits, `_`, `.`, and `-`; `launch` refuses any other
    /// before it builds or unpacks anything.
    pub session_id: Option<String>,
    pub log_dir: PathBuf,
    /// Package directories of the session's bindings, and the vendored RPyC
    /// the interpreter reaches them with, bound read-only beside the payload
    /// under OutRig's own root, where no caller's mount may go. A session's
    /// builder fills it.
    pub(crate) packages: Vec<ContainerMount>,
    /// The `tools/call` deadline in seconds for every server, primary or
    /// sidecar, that does not declare its own -- the config's top-level
    /// `mcp-call-timeout-secs`. `None` is
    /// [`DEFAULT_MCP_CALL_TIMEOUT_SECS`](crate::config::DEFAULT_MCP_CALL_TIMEOUT_SECS).
    pub mcp_call_timeout_secs: Option<u64>,
}

impl LaunchSpec {
    /// Build the container's image from a Dockerfile, then launch it.
    /// Caller-supplied `dockerfile` and `context` should be absolute (or
    /// relative to the current directory) -- they are forwarded as-is to
    /// the buildah invocation, except that a leading `~` is the home
    /// directory, as it is in a config file.
    pub fn build(
        dockerfile: PathBuf,
        context: PathBuf,
        build_args: BTreeMap<String, String>,
        workspace: WorkspaceSpec,
        mcp: BTreeMap<String, McpServerSpec>,
        log_dir: PathBuf,
    ) -> Self {
        let build_args = build_args
            .into_iter()
            .map(|(key, value)| (key, EnvValue::Literal(value)))
            .collect();
        Self {
            source: LaunchSource::Build {
                dockerfile,
                context,
                build_args,
            },
            workspace: Some(workspace),
            mounts: Vec::new(),
            resources: Vec::new(),
            resource_policy: Default::default(),
            security: SecuritySpec::default(),
            network: NetworkSpec::default(),
            embedded_mcp_policy: EmbeddedMcpPolicy::default(),
            embedded_mcp_env_allow: Vec::new(),
            mcp,
            placed_elsewhere: BTreeSet::new(),
            configured_mcp: None,
            sidecars: Vec::new(),
            session_id: None,
            log_dir,
            packages: Vec::new(),
            mcp_call_timeout_secs: None,
        }
    }

    /// Use an already-built image tag verbatim. No buildah invocation, no
    /// cache lookup -- the tag is passed straight to `podman run`.
    pub fn from_image(
        image: impl Into<String>,
        mcp: BTreeMap<String, McpServerSpec>,
        log_dir: PathBuf,
    ) -> Self {
        Self {
            source: LaunchSource::Image { tag: image.into() },
            workspace: None,
            mounts: Vec::new(),
            resources: Vec::new(),
            resource_policy: Default::default(),
            security: SecuritySpec::default(),
            network: NetworkSpec::default(),
            embedded_mcp_policy: EmbeddedMcpPolicy::default(),
            embedded_mcp_env_allow: Vec::new(),
            mcp,
            placed_elsewhere: BTreeSet::new(),
            configured_mcp: None,
            sidecars: Vec::new(),
            session_id: None,
            log_dir,
            packages: Vec::new(),
            mcp_call_timeout_secs: None,
        }
    }

    /// Build a `LaunchSpec` from a parsed [`Config`], selecting the primary
    /// image by name. `image_name` must name an `[images.<name>]` block --
    /// raw primary refs are [`LaunchSpec::from_image`]'s job. Repo-relative
    /// paths resolve against `repo_root` so the spec carries absolute paths.
    ///
    /// Unlike a verbatim copy of the image's `[mcp]` map, this resolves MCP
    /// placement into sidecars: top-level `[sidecars.<sc>]` blocks and every
    /// placement-bearing entry -- `sidecar = "<sc>"`, inline `image = "..."`,
    /// entrypoint-stdio, and `view = "primary"` alike -- become [`SidecarSpec`]s
    /// on the returned spec. Named-sidecar and anonymous images resolve like
    /// `--image` (a sibling `[images.<name>]` block first, else a raw local ref)
    /// and are **built/pulled eagerly here**; the primary image is still built
    /// lazily by `launch`.
    ///
    /// The `[workspace]`, `[security]`, and `[network]` blocks are lowered
    /// onto the spec. `[network]` contributes its effective mode, plus the
    /// filter policy when that mode is `filter`; the policy is the merged
    /// global one, since a repo config may choose the mode and never the
    /// rules.
    ///
    /// Scope of the library translation (the CLI path is a strict superset):
    /// - There is no equivalent of the CLI's `--network` override: the mode is
    ///   whatever the config declared. Call [`LaunchSpec::with_network_mode`]
    ///   or [`LaunchSpec::with_network_filter`] on the result to change it.
    /// - `start = "manual"` sidecars are skipped -- neither started nor carried.
    ///   Rebuild a [`SidecarSpec`] and call [`Outrig::add_sidecar`] to start one
    ///   mid-session.
    /// - A server the config places in a sidecar, a `start = "manual"` one
    ///   included, is not also imported from the primary image's
    ///   `org.outrig.mcp` label. Under [`EmbeddedMcpPolicy::Merge`],
    ///   [`Outrig::launch`] skips a label entry of that name, as `outrig run`
    ///   does, and merges the label's other entries as usual.
    /// - `on-failure = "warn"` is not honored: launch-time sidecars are
    ///   abort-only here, per [`LaunchSpec::with_sidecar`].
    /// - A sidecar image's own `org.outrig.mcp` label is not merged; sidecar
    ///   servers come only from the repo config's placement entries.
    /// - The config's `[repo].env-allow` is carried into
    ///   [`LaunchSpec::embedded_mcp_env_allow`], which holds the primary
    ///   image's label entries to it, as `outrig run` does.
    ///
    /// Like `outrig run`, this acquires the primary image before it returns:
    /// an `image-name` is pulled when absent, and a Dockerfile image-config is
    /// built (or found in the cache) under `image_name`, the tag `run` and
    /// `build` share.
    ///
    /// Assumes `config` has passed validation (see [`Config`]); an unvalidated
    /// config can silently drop a server that names a missing sidecar block.
    pub async fn from_config(
        config: &Config,
        image_name: &str,
        repo_root: &Path,
        log_dir: PathBuf,
    ) -> Result<Self> {
        config.refuse_resources("LaunchSpec (resource runtime not yet available)")?;
        let cfg = config.images.get(image_name).ok_or_else(|| {
            OutrigError::Configuration(format!(
                "image-config {image_name:?} does not match any [images.<name>]"
            ))
        })?;

        let ws = WorkspaceSpec::new(
            config.workspace.resolved_host_path(repo_root),
            config.workspace.container_path().to_path_buf(),
        );
        let mounts = config
            .workspace
            .mounts
            .iter()
            .map(|mount| {
                MountSpec::new(
                    mount.resolved_host_path(repo_root),
                    mount.resolved_container_path(repo_root),
                    mount.access(),
                )
            })
            .collect();
        // Ensured under the image-config's name, as `outrig run` does: the
        // pull or build happens here, and `launch` is handed the local tag.
        let tag = image::compute_tag_for(image_name, cfg, repo_root).await?;
        image::ensure_tagged_image_for(image_name, cfg, repo_root, &tag, false, None).await?;
        let source = LaunchSource::Image {
            tag: tag.into_string(),
        };

        let mut plan = sidecar::plan_from_config(config, cfg);
        let mut images = BTreeMap::new();
        let auto: Vec<_> = plan
            .sidecars
            .values()
            .filter(|sc| sc.start == SidecarStart::Auto)
            .map(|sc| sc.name.clone())
            .collect();
        for name in auto {
            let sc = &plan.sidecars[&name];
            let tag =
                resolve_sidecar_image_tag(config, repo_root, &sc.image, &sc.image_declared_by())
                    .await?;
            let labels = image::read_image_labels(&ImageTag::new(&tag), None).await?;
            if let Some(defaults) = embedded::sidecar_defaults_from_labels(&tag, &labels)? {
                sidecar::apply_sidecar_label_defaults(&mut plan, config, &name, &defaults)?;
            }
            images.insert(name, tag);
        }
        let (mcp, mut sidecars) = plan_to_launch_parts(&plan, repo_root);
        for sidecar in &mut sidecars {
            sidecar.image = images.remove(&sidecar.name).expect("auto sidecar resolved");
        }

        Ok(Self {
            source,
            workspace: Some(ws),
            mounts,
            resources: Vec::new(),
            resource_policy: config.resource_policy.clone().unwrap_or_default(),
            security: SecuritySpec::from(cfg.security()),
            network: NetworkSpec::from(&config.network),
            embedded_mcp_policy: EmbeddedMcpPolicy::default(),
            embedded_mcp_env_allow: config.repo.env_allow().to_vec(),
            mcp,
            // Every sidecar-placed name, a manual sidecar's included: the
            // primary map and `sidecars` above leave all of them out.
            placed_elsewhere: plan
                .servers
                .iter()
                .filter(|(_, placed)| placed.placement != Placement::Primary)
                .map(|(name, _)| name.clone())
                .collect(),
            configured_mcp: None,
            sidecars,
            session_id: None,
            log_dir,
            packages: Vec::new(),
            mcp_call_timeout_secs: config.mcp_call_timeout_secs,
        })
    }

    pub fn with_workspace(mut self, workspace: WorkspaceSpec) -> Self {
        self.workspace = Some(workspace);
        self
    }

    pub fn without_workspace(mut self) -> Self {
        self.workspace = None;
        self
    }

    pub fn with_mount(mut self, mount: MountSpec) -> Self {
        self.mounts.push(mount);
        self
    }

    pub fn with_mounts(mut self, mounts: impl IntoIterator<Item = MountSpec>) -> Self {
        self.mounts.extend(mounts);
        self
    }

    pub fn with_security(mut self, security: SecuritySpec) -> Self {
        self.security = security;
        self
    }

    pub fn with_capabilities(mut self, capabilities: CapabilitySpec) -> Self {
        self.security.capabilities = capabilities;
        self
    }

    pub fn with_network_mode(mut self, mode: NetworkMode) -> Self {
        self.network.mode = mode;
        self
    }

    pub fn with_network_filter(mut self, policy: NetworkPolicy) -> Self {
        self.network.mode = NetworkMode::Filter;
        self.network.policy = Some(policy);
        self
    }

    pub fn with_embedded_mcp_policy(mut self, policy: EmbeddedMcpPolicy) -> Self {
        self.embedded_mcp_policy = policy;
        self
    }

    /// Name the session; see [`LaunchSpec::session_id`].
    pub fn with_session_id(mut self, id: impl Into<String>) -> Self {
        self.session_id = Some(id.into());
        self
    }

    /// Set the host variables a server the primary image's label declares may
    /// reference; see [`embedded_mcp_env_allow`](Self::embedded_mcp_env_allow).
    /// Replaces what the spec held, as
    /// [`RepoPolicy::set_env_allow`](crate::config::RepoPolicy::set_env_allow)
    /// does.
    pub fn with_embedded_mcp_env_allow(
        mut self,
        vars: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.embedded_mcp_env_allow = vars.into_iter().map(Into::into).collect();
        self
    }

    /// Declare a sidecar to start with the session. Launch-time sidecars are
    /// abort-only: any sidecar failure fails the launch and tears down
    /// everything already started (a library caller holds the `Result` and
    /// can relaunch without the sidecar; the config-level `on-failure =
    /// "warn"` convenience is a CLI concern).
    pub fn with_sidecar(mut self, sidecar: SidecarSpec) -> Self {
        self.sidecars.push(sidecar);
        self
    }

    /// The `tools/call` deadline in seconds for every server that does not
    /// declare its own: the library's `mcp-call-timeout-secs`. Range-checked
    /// by [`Outrig::launch`].
    pub fn with_mcp_call_timeout_secs(mut self, secs: u64) -> Self {
        self.mcp_call_timeout_secs = Some(secs);
        self
    }
}

/// The id the session's containers carry: the spec's, checked, or one minted
/// in the shape `outrig run` uses.
pub(crate) fn resolve_session_id(spec: &LaunchSpec) -> Result<String> {
    match &spec.session_id {
        Some(id) => {
            check_session_id(id)?;
            Ok(id.clone())
        }
        None => Ok(mint_session_id()),
    }
}

/// Whether `id` can name a container. Podman takes
/// `[a-zA-Z0-9][a-zA-Z0-9_.-]*`, and the `outrig-` prefix supplies the first
/// character, so the id itself may use the rest of the class.
fn check_session_id(id: &str) -> Result<()> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    if id.is_empty() || !id.chars().all(allowed) {
        return Err(OutrigError::Configuration(format!(
            "session id {id:?} cannot name the session's containers: it must be non-empty and \
             use only ASCII letters, digits, `_`, `.`, and `-`, since the primary is named \
             `outrig-<id>`"
        )));
    }
    Ok(())
}

/// The primary's `podman run` inputs for `session_id`: its name,
/// `outrig-<id>`, and its launch spec, carrying the session label and
/// `python`, the payload's mounts, among its mounts.
fn primary_launch(
    spec: &LaunchSpec,
    session_id: &str,
    python: [ContainerMount; 2],
) -> (String, ContainerLaunchSpec) {
    let launch = ContainerLaunchSpec {
        workspace: spec.workspace.as_ref().map(|workspace| {
            ContainerWorkspace::new(
                workspace.host.clone(),
                workspace.container.clone(),
                MountAccess::ReadWrite,
            )
        }),
        mounts: spec
            .mounts
            .iter()
            .map(|mount| {
                ContainerMount::new(mount.host.clone(), mount.container.clone(), mount.access)
            })
            .chain(python)
            .chain(spec.packages.iter().cloned())
            .collect(),
        capabilities: ContainerCapabilities::from(&spec.security.capabilities),
        devices: spec.security.devices.clone(),
        no_new_privileges: spec.security.no_new_privileges,
        unmask: spec.security.unmask.clone(),
        labels: BTreeMap::from([(LABEL_SESSION.to_string(), session_id.to_string())]),
        // The programmatic path never hosts entrypoint-stdio servers, so
        // it never uses the primary-view placement.
        primary_view: None,
    };
    (format!("outrig-{session_id}"), launch)
}

/// Split a planned session into the primary MCP map and the launch-time
/// sidecars. Pure -- no image resolution, so each `SidecarSpec.image` still
/// holds the unresolved config ref for [`LaunchSpec::from_config`] to rewrite.
/// `start = "manual"` sidecars are dropped (their servers, being sidecar-placed,
/// are already absent from the primary map, and nothing here carries them on --
/// `from_config` records their names separately); every other placement lowers,
/// entrypoint-stdio included.
fn plan_to_launch_parts(
    plan: &SessionMcpPlan,
    repo_root: &Path,
) -> (BTreeMap<String, McpServerSpec>, Vec<SidecarSpec>) {
    let mcp = plan
        .servers
        .iter()
        .filter(|(_, placed)| placed.placement == Placement::Primary)
        .map(|(name, placed)| (name.clone(), placed.spec.clone()))
        .collect();

    let mut sidecars = Vec::new();
    for sc in plan.sidecars.values() {
        if sc.start != SidecarStart::Auto {
            continue;
        }
        // Keep every declaration until the primary label has been read: it
        // may shadow a global entrypoint server sharing this sidecar with an
        // image-config exec server. The session checks the surviving union
        // before it places either server, never silently dropping one.
        let servers = plan
            .servers_in(&sc.name)
            .map(|(name, placed)| {
                let server = if placed.spec.is_entrypoint_stdio() {
                    SidecarServerSpec::entrypoint(
                        sidecar::entrypoint_args(&placed.spec, sc).to_vec(),
                    )
                    .with_env(placed.spec.env().clone())
                } else {
                    let (command, env) = placed.spec.normalize();
                    SidecarServerSpec::exec(command).with_env(env)
                };
                (name.clone(), carry_call_timeout(server, &placed.spec))
            })
            .collect();
        let mounts = sc
            .mounts
            .iter()
            .map(|mount| {
                MountSpec::new(
                    mount.resolved_host_path(repo_root),
                    mount.resolved_container_path(repo_root),
                    mount.access(),
                )
            })
            .collect();
        sidecars.push(SidecarSpec {
            name: sc.name.clone(),
            image: sc.image.clone(),
            workspace: sc.workspace,
            view: sc.view,
            mounts,
            resources: sc.resources.clone(),
            security: SecuritySpec::from(&sc.security),
            network: None,
            servers,
        });
    }
    (mcp, sidecars)
}

/// `server` with `declared`'s own `call-timeout-secs`, if it has one. The
/// session default is not copied in: it travels on [`LaunchSpec`] and is
/// resolved per server at connect time.
fn carry_call_timeout(server: SidecarServerSpec, declared: &McpServerSpec) -> SidecarServerSpec {
    match declared.call_timeout_secs() {
        Some(secs) => server.with_call_timeout_secs(secs),
        None => server,
    }
}

/// Resolve a sidecar image ref like `--image`: a sibling `[images.<name>]`
/// config builds/pulls through the content-hash cache; an unmatched name is a
/// raw podman ref that must already be present locally (no pull). Returns the
/// resolved tag used verbatim as [`SidecarSpec::image`]; `declared_by` is what
/// a missing raw ref's error points at. Mirrors the CLI's `ensure_sidecar_image`.
async fn resolve_sidecar_image_tag(
    config: &Config,
    repo_root: &Path,
    image_ref: &str,
    declared_by: &str,
) -> Result<String> {
    match config.images.get(image_ref) {
        Some(image_cfg) => {
            let tag = image::compute_tag_for(image_ref, image_cfg, repo_root).await?;
            image::ensure_tagged_image_for(image_ref, image_cfg, repo_root, &tag, false, None)
                .await?;
            Ok(tag.into_string())
        }
        None => {
            let tag = ImageTag::new(image_ref);
            image::ensure_local_image_requested_by(declared_by, &tag, None).await?;
            Ok(tag.into_string())
        }
    }
}

/// What a configuration's `[images.<name>]` block declares of MCP, lowered
/// for a session's MCP table rather than a launch: the servers its `[mcp]`
/// entries place in the primary, each sidecar its other entries name with its
/// image resolved, and what its sidecars' own `org.outrig.mcp` labels add.
/// The primary image's label is read once the primary runs, by the table.
#[derive(Debug, Clone, Default)]
pub(crate) struct ConfiguredMcp {
    /// Each server placed in the primary.
    pub(crate) primary: BTreeMap<String, McpServerSpec>,
    /// Each `start = "auto"` sidecar a server is placed in, the servers it
    /// hosts among its spec's.
    pub(crate) sidecars: Vec<ConfiguredSidecar>,
    /// Each server placed in a `start = "manual"` sidecar, and that sidecar.
    pub(crate) manual: BTreeMap<String, String>,
    /// Each `url` entry: dialed from the host, in no container.
    pub(crate) urls: BTreeMap<String, ConfiguredUrl>,
    /// Where each server sidecar labels added was declared: its sidecar's
    /// image, not the configuration.
    pub(crate) from_labels: BTreeSet<String>,
    /// Every server name the block declares, in whatever placement: a label
    /// entry of one of them is not added.
    pub(crate) names: BTreeSet<String>,
    /// Global entries that a primary image label may shadow.
    pub(crate) global_names: BTreeSet<String>,
    /// Sidecar labels read for a global entrypoint that the primary label may
    /// shadow. Inert while the entrypoint survives; merged if it does not.
    pub(crate) deferred_sidecar_labels:
        BTreeMap<String, std::result::Result<BTreeMap<String, McpServerSpec>, String>>,
    /// `[repo] env-allow`: the variables a label entry may reference.
    pub(crate) env_allow: Vec<String>,
    /// The top-level `mcp-call-timeout-secs`.
    pub(crate) call_timeout_secs: Option<u64>,
}

/// One `url` entry of a configuration, lowered: its trust anchor resolved
/// against the file that declared it.
#[derive(Debug, Clone)]
pub(crate) struct ConfiguredUrl {
    /// The entry as declared: what is dialed, and what its approval shows and
    /// digests.
    pub(crate) spec: McpServerSpec,
    /// Its `trust-anchor`, resolved against the file that declared it.
    pub(crate) trust_anchor: Option<PathBuf>,
    /// The table that declares it: `images.<image>.mcp.<server>`.
    pub(crate) table: String,
    /// The config file that declared it, when that is recorded.
    pub(crate) declared_in: Option<PathBuf>,
    /// Why it may not start, when it may not: a repository's entry until the
    /// session's start has the user's approval of it -- [`NOT_ASKED`] until
    /// it is asked. A global one may.
    pub(crate) unapproved: Option<String>,
}

/// Why a repository's `url` entry may not start before the session's start
/// has asked about it.
pub(crate) const NOT_ASKED: &str = "the session did not ask about it";

/// One sidecar a configuration's servers run in.
#[derive(Debug, Clone)]
pub(crate) struct ConfiguredSidecar {
    /// The container, its image resolved when it could be, and its servers.
    pub(crate) spec: SidecarSpec,
    /// Why its image could not be resolved, or its label read.
    pub(crate) failed: Option<String>,
}

impl ConfiguredMcp {
    /// What `config`'s block `image_name` declares of MCP, each sidecar's
    /// image built, pulled or found as [`LaunchSpec::from_config`] would, and
    /// each label a sidecar honors merged. A sidecar whose image or label
    /// cannot be had is kept with the reason, for its servers to be reported
    /// misconfigured rather than to fail the session.
    pub(crate) async fn from_config(config: &Config, image_name: &str, repo_root: &Path) -> Self {
        let block = config.images.get(image_name);
        let mut plan = block
            .map(|block| sidecar::plan_from_config(config, block))
            .unwrap_or_default();
        for name in sidecar::merge_global_mcp(&mut plan, config) {
            tracing::warn!(target: "outrig::harness", "global MCP server {name:?} shadowed by image config");
        }
        let names = plan.servers.keys().cloned().collect();
        let global_names: BTreeSet<String> = config
            .mcp
            .keys()
            .filter(|name| !block.is_some_and(|b| b.mcp().contains_key(*name)))
            .cloned()
            .collect();
        let mut deferred_sidecar_labels = BTreeMap::new();
        let mut failed: BTreeMap<String, String> = BTreeMap::new();
        let mut images: BTreeMap<String, String> = BTreeMap::new();
        let auto: Vec<String> = plan
            .sidecars
            .values()
            .filter(|sc| sc.start == SidecarStart::Auto)
            .map(|sc| sc.name.clone())
            .collect();
        // Each sidecar's image at once: a pull or an inspect overlaps another's.
        let resolved = futures_util::future::join_all(auto.iter().map(|name| {
            let sc = &plan.sidecars[name];
            let declared_by = sc.image_declared_by();
            async move {
                let resolved =
                    resolve_sidecar_image_tag(config, repo_root, &sc.image, &declared_by).await;
                (name.clone(), resolved)
            }
        }))
        .await;
        for (name, resolved) in resolved {
            match resolved {
                Ok(tag) => images.insert(name, tag),
                Err(e) => failed.insert(name, e.to_string()),
            };
        }
        for name in &auto {
            let sc = &plan.sidecars[name];
            let honors = plan.sidecar_honors_labels(sc);
            // Read this named host's label even while the global entrypoint
            // makes it inert: the primary label can shadow that entrypoint
            // later, leaving an exec host that must honor its own label.
            // Defer both the entries and a read failure until that choice.
            let conditional = !sc.anonymous
                && plan
                    .entrypoint_server_in(sc)
                    .is_some_and(|(server, _)| global_names.contains(server));
            let Some(tag) = images.get(name) else {
                continue;
            };
            let raw = image::read_image_labels(&ImageTag::new(tag.clone()), None).await;
            let defaults = raw.as_ref().map_err(|e| e.to_string()).and_then(|raw| {
                embedded::sidecar_defaults_from_labels(tag, raw).map_err(|e| e.to_string())
            });
            let defaults = defaults.and_then(|defaults| {
                if let Some(defaults) = defaults {
                    sidecar::apply_sidecar_label_defaults(&mut plan, config, name, &defaults)
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            });
            if let Err(error) = defaults {
                failed.insert(name.clone(), error);
                continue;
            }
            if !honors && !conditional {
                continue;
            }
            let labels = raw.as_ref().map_err(|e| e.to_string()).and_then(|raw| {
                embedded::embedded_mcp_from_labels(tag, raw).map_err(|e| e.to_string())
            });
            if conditional {
                deferred_sidecar_labels.insert(name.clone(), labels);
            } else {
                let merged = labels.and_then(|labels| {
                    sidecar::merge_sidecar_labels(&mut plan, name, labels)
                        .map_err(|e| e.to_string())
                });
                if let Err(e) = merged {
                    failed.insert(name.clone(), e);
                }
            }
        }
        let from_labels = plan
            .servers
            .iter()
            .filter(|(_, placed)| placed.source == McpDeclarationSource::ImageLabel)
            .map(|(name, _)| name.clone())
            .collect();
        let manual = plan
            .servers
            .iter()
            .filter_map(|(server, placed)| {
                let sc = placed.placement.sidecar_name()?;
                (plan.sidecars.get(sc)?.start != SidecarStart::Auto)
                    .then(|| (server.clone(), sc.to_string()))
            })
            .collect();
        let base = block
            .map(|block| block.base_dir(repo_root))
            .unwrap_or(repo_root);
        let urls = plan
            .servers
            .iter()
            .filter(|(_, placed)| placed.placement == Placement::Url)
            .map(|(name, placed)| {
                let spec = &placed.spec;
                let global = !block.is_some_and(|b| b.mcp().contains_key(name))
                    && config.mcp.contains_key(name);
                let declared_in = if global {
                    config.mcp_global_path().map(Path::to_path_buf)
                } else {
                    block.and_then(|b| b.declared_in())
                };
                let base = if global {
                    config
                        .mcp_global_path()
                        .and_then(Path::parent)
                        .unwrap_or(repo_root)
                } else {
                    base
                };
                let entry = ConfiguredUrl {
                    trust_anchor: spec
                        .trust_anchor()
                        .map(|path| crate::config::resolve_against(base, path)),
                    spec: spec.clone(),
                    table: if global {
                        format!("mcp.{name}")
                    } else {
                        format!("images.{image_name}.mcp.{name}")
                    },
                    declared_in,
                    unapproved: (!global && block.is_some_and(|b| b.repo_declared()))
                        .then(|| NOT_ASKED.to_string()),
                };
                (name.clone(), entry)
            })
            .collect();
        let (primary, specs) = plan_to_launch_parts(&plan, repo_root);
        let sidecars = specs
            .into_iter()
            .map(|mut spec| {
                if let Some(tag) = images.get(&spec.name) {
                    spec.image = tag.clone();
                }
                ConfiguredSidecar {
                    failed: failed.remove(&spec.name),
                    spec,
                }
            })
            .collect();
        Self {
            primary,
            sidecars,
            manual,
            urls,
            from_labels,
            names,
            global_names,
            deferred_sidecar_labels,
            env_allow: config.repo.env_allow().to_vec(),
            call_timeout_secs: config.mcp_call_timeout_secs,
        }
    }
}

/// Description of a single tool exposed by one of the running MCP servers.
/// `server` is the local config name (`spec.mcp` key) and `name` is the
/// tool name as advertised by the server (un-namespaced). Everything from
/// `title` down is the server's own descriptor, carried through unchanged.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ToolHandle {
    pub server: String,
    pub name: String,
    /// The server's description, or empty if it declared none.
    pub description: String,
    pub input_schema: Value,
    pub title: Option<String>,
    pub output_schema: Option<Value>,
    pub annotations: Option<McpToolAnnotations>,
    pub icons: Option<Vec<McpIcon>>,
    pub meta: Option<Map<String, Value>>,
}

/// A running container set (one primary plus any sidecars) with MCP servers
/// attached. Construct via [`Outrig::launch`]; grow via
/// [`Outrig::add_sidecar`]; clean up via [`Outrig::shutdown`]. Dropping
/// without `shutdown` still removes every container via a detached
/// `podman rm -f` (plus the panic sweep, if the host runs under
/// [`crate::container::with_panic_sweep`]).
pub struct Outrig {
    /// Containers this session still owns for cleanup only.
    ///
    /// A sidecar that failed to start *and* failed to stop is still running,
    /// so the handle is kept -- but it is not part of the session: it was
    /// never added to `sidecars`, nothing looks for it there, and nothing
    /// places work in it. `shutdown` tries it again, which is the difference
    /// between an orderly retry and `Drop`'s detached best effort.
    abandoned: Vec<Container>,
    // Declared before `container` so field-order `Drop` reaps sidecars
    // before the primary, mirroring orderly shutdown.
    sidecars: BTreeMap<String, Container>,
    container: Container,
    clients: BTreeMap<String, Arc<McpClient>>,
    tools: Vec<ToolHandle>,
    /// Shared with each [`SidecarHost`] taken from the session, so a sidecar
    /// the session's MCP table starts is intercepted as one this starts is.
    network: SharedNetwork,
    network_spec: NetworkSpec,
    log_dir: PathBuf,
    /// [`LaunchSpec::mcp_call_timeout_secs`], kept for the servers
    /// [`Outrig::add_sidecar`] connects after launch.
    mcp_call_timeout_secs: Option<u64>,
}

impl Outrig {
    /// Acquire the image, start the container, bootstrap the runtime user,
    /// resolve MCP config according to `spec.embedded_mcp_policy`, connect every
    /// resolved MCP server, and index their tools.
    /// Returns once every server has answered an initial `tools/list`.
    ///
    /// The container is named `outrig-<id>` and labeled `org.outrig.session=<id>`
    /// for the spec's session id, or for one minted here when the spec names
    /// none; see [`LaunchSpec::session_id`].
    ///
    /// The container gets OutRig's static CPython read-only at
    /// `/outrig/python`, whatever the image holds, and OutRig's own Python
    /// package at `/outrig/lib`. Both are embedded in this build; the first
    /// launch on a machine writes them under the user's cache directory.
    /// Before any image build, this fails if the workspace or a mount is placed
    /// at or under `/outrig`, which OutRig reserves, if the session id cannot
    /// name a container, if an MCP `tools/call` deadline is out of range, or if
    /// the build could not embed the payload.
    ///
    /// Under [`NetworkMode::Audit`] or [`NetworkMode::Filter`] the interceptor
    /// attaches to the primary before its process runs, so the traffic of an
    /// image's `ENTRYPOINT` is recorded and filtered like any other's. See
    /// [`Container::start_named_held`].
    ///
    /// Under [`EmbeddedMcpPolicy::Merge`], a server the image's
    /// `org.outrig.mcp` label declares is held to
    /// [`spec.embedded_mcp_env_allow`](LaunchSpec::embedded_mcp_env_allow)
    /// before any server connects: a `${VAR}` in its `env` that the list omits
    /// fails the launch with [`OutrigError::EmbeddedMcpEnvRef`], and nothing is
    /// read from this process's environment on its account.
    pub async fn launch(spec: &LaunchSpec) -> Result<Self> {
        Self::launch_with_container_progress(spec, |_| {}).await
    }

    /// The harness uses this narrower boundary for slow-start diagnostics.
    pub(crate) async fn launch_with_container_progress(
        spec: &LaunchSpec,
        mut progress: impl FnMut(ContainerStartProgress),
    ) -> Result<Self> {
        crate::resources::refuse_launch(&spec.resources)?;
        for sidecar in &spec.sidecars {
            refuse_sidecar_resources(sidecar)?;
        }
        let workspace = spec.workspace.iter().map(|workspace| &workspace.container);
        let mounts = spec.mounts.iter().map(|mount| &mount.container);
        for destination in workspace.chain(mounts) {
            payload::reject_reserved(destination)?;
        }
        // Before the payload is unpacked and before any image build, for the
        // reason `reject_reserved` is: an id podman cannot name costs nothing
        // to refuse here and a build to refuse at `podman run`.
        let session_id = resolve_session_id(spec)?;
        // Likewise: a deadline out of range is a spec error, not a server that
        // fails every call once the session is up.
        if let Some(value) = spec.mcp_call_timeout_secs {
            check_mcp_call_timeout_secs("LaunchSpec mcp-call-timeout-secs", value)?;
        }
        for (name, server) in &spec.mcp {
            if let Some(value) = server.call_timeout_secs() {
                check_mcp_call_timeout_secs(
                    &format!("mcp server {name:?} call-timeout-secs"),
                    value,
                )?;
            }
        }
        let primary_policy = spec.network.attachment_policy()?;
        for sidecar in &spec.sidecars {
            sidecar
                .effective_network(&spec.network)
                .attachment_policy()?;
        }
        let python = payload::mounts().await?;

        let image_tag = match &spec.source {
            LaunchSource::Build {
                dockerfile,
                context,
                build_args,
            } => {
                // Reuse `ensure_image` by wrapping the raw inputs in a
                // `ImageConfig`. The config records no `ConfigSource`, so the
                // empty `repo_root` fallback leaves the spec's paths as given,
                // apart from expanding a leading `~`.
                let mut cfg = ImageConfig::from_dockerfile(dockerfile.clone(), context.clone());
                *cfg.build_args_mut() = build_args.clone();
                image::ensure_image(&cfg, Path::new(""), false).await?.tag
            }
            LaunchSource::Image { tag } => ImageTag::new(tag.clone()),
        };

        let (name, launch) = primary_launch(spec, &session_id, python);
        // Under interception the primary's process is held until the
        // interceptor is in its network namespace; see `start_named_held`.
        let intercepting = spec.network.mode != NetworkMode::Default;
        progress(ContainerStartProgress::Starting);
        let started = if intercepting {
            Container::start_named_held(&image_tag, launch, name, None).await
        } else {
            Container::start_named(&image_tag, launch, name, None).await
        };
        progress(ContainerStartProgress::Ended);
        let mut container = started?;

        let mut network = SessionNetwork::new(&spec.log_dir, container.session_suffix());
        if let Some(policy) = primary_policy {
            network.attach(&container, policy).await?;
        }
        if intercepting {
            container.release().await?;
        }
        // A diagnostic must not turn an emulated image that works into a
        // refused launch. Use the actual image id, including an implicit pull.
        let architecture_check = async {
            let id = container.image_id().await?;
            image::warn_python_image_architecture(&id).await
        }
        .await;
        if let Err(e) = architecture_check {
            tracing::warn!(target: "outrig::image", "could not check the primary image's architecture: {e}");
        }
        container.bootstrap_user().await?;

        let mcp = match spec.embedded_mcp_policy {
            EmbeddedMcpPolicy::Merge => {
                let mut merged = embedded::merged_mcp_with_source(
                    &container,
                    &spec.mcp,
                    McpDeclarationSource::LaunchSpec,
                )
                .await?;
                // The config's placement replaces the image's entry of the
                // same name, so an entry the config put in a sidecar is not
                // the primary's. Only the image's entries go: one in
                // `spec.mcp` is the caller's own.
                merged.retain(|name, server| {
                    server.source != McpDeclarationSource::ImageLabel
                        || !spec.placed_elsewhere.contains(name)
                });
                merged
            }
            EmbeddedMcpPolicy::Ignore => {
                embedded::mcp_with_source(&spec.mcp, McpDeclarationSource::LaunchSpec)
            }
        };

        // The label is its author's text, and a reference in it is resolved
        // from this process's environment when the server connects, so what
        // the image declared is held to the list first. `spec.mcp` is the
        // caller's own. Past the policy match, so an entry the config placed
        // in a sidecar is already gone, and whatever puts a label entry in the
        // map is held.
        for (name, server) in &mcp {
            if server.source == McpDeclarationSource::ImageLabel {
                embedded::check_label_server_env(
                    image_tag.as_str(),
                    name,
                    &server.spec,
                    &spec.embedded_mcp_env_allow,
                )?;
            }
        }

        // The effective MCP map runs in the primary; a placement-bearing
        // entry would silently run there otherwise. `LaunchSpec::from_config`
        // translates config placement into `SidecarSpec`s, so this guards
        // hand-built specs -- the library route for sidecar-hosted servers is
        // a `SidecarSpec`, which carries its own servers.
        for (name, server) in &mcp {
            if server.spec.sidecar().is_some() || server.spec.image().is_some() {
                return Err(OutrigError::Configuration(format!(
                    "mcp server {name:?} declares a sidecar placement; the library API \
                     hosts sidecar servers via LaunchSpec::with_sidecar / \
                     Outrig::add_sidecar -- declare a SidecarSpec instead"
                )));
            }
        }

        let mut clients: BTreeMap<String, Arc<McpClient>> = BTreeMap::new();
        let mut tools: Vec<ToolHandle> = Vec::new();
        for (name, server) in &mcp {
            let client = McpClient::connect_via_podman_exec_with_source(
                &container,
                &server.spec,
                name,
                server.source,
                &spec.log_dir,
                &BTreeMap::new(),
            )
            .await?
            .with_call_timeout(effective_mcp_call_timeout(
                server.spec.call_timeout_secs(),
                spec.mcp_call_timeout_secs,
            ));
            tools.extend(tool_handles(name, client.list_tools().await?));
            clients.insert(name.clone(), Arc::new(client));
        }

        let mut outrig = Self {
            abandoned: Vec::new(),
            sidecars: BTreeMap::new(),
            container,
            clients,
            tools,
            network: Arc::new(tokio::sync::Mutex::new(Some(network))),
            network_spec: spec.network.clone(),
            log_dir: spec.log_dir.clone(),
            mcp_call_timeout_secs: spec.mcp_call_timeout_secs,
        };
        for sidecar in &spec.sidecars {
            if let Err(e) = outrig.add_sidecar(sidecar.clone()).await {
                let _ = outrig.shutdown().await;
                return Err(e);
            }
        }
        Ok(outrig)
    }

    /// Start a sidecar container mid-session: labels, keep-id, conditional
    /// user bootstrap, network-interceptor attachment (when its effective
    /// policy needs one), and one MCP connection per server in the spec. On
    /// success the new servers' tools are appended to [`Outrig::tools`] and
    /// returned. On failure everything started by this call is torn down
    /// (clients, interceptor attachment, container) and the session is left
    /// exactly as it was -- errors reach only the caller.
    ///
    /// Both sidecar transports are supported. An **exec-stdio** sidecar is
    /// started and its servers are `podman exec`'d into it, so the container
    /// outlives any one server. An **entrypoint-stdio** sidecar (a spec built
    /// with [`SidecarSpec::with_entrypoint_server`]) is created with its
    /// server's environment baked in and only starts when the server does:
    /// container lifetime *is* server lifetime, so the server exiting removes
    /// the container, surfacing like any mid-session sidecar death.
    ///
    /// With [`SidecarView::Primary`] the sidecar additionally joins the
    /// primary's mount namespace through the `outrig-enter` helper, which is
    /// materialized into the session's log directory. That is a real posture
    /// change -- the sidecar's launcher holds `CAP_SYS_ADMIN` and
    /// `CAP_SYS_PTRACE` in the primary's user namespace, and its server can
    /// read the primary's whole filesystem. The server itself runs as the
    /// session's uid/gid under `no_new_privs`, which the launcher sets, so what
    /// the launcher holds is not passed on. A build without the helper fails
    /// here rather than emitting a broken container, and so does a spec the
    /// launcher cannot run under or that asks of it what it will not do --
    /// `ConfigValidationError::SidecarViewDropsCaps`, `SidecarViewCapDrop` and
    /// `SidecarViewNoNewPrivsOff` say which.
    pub async fn add_sidecar(&mut self, spec: SidecarSpec) -> Result<Vec<ToolHandle>> {
        refuse_sidecar_resources(&spec)?;
        validate_sidecar_spec(&spec, &self.clients, &self.sidecars, enter::is_available())?;
        let host = self.sidecar_host().await?;
        // Validation guarantees an entrypoint host serves exactly one server,
        // so the first is the only one.
        let entrypoint = match spec
            .servers
            .iter()
            .find(|(_, server)| server.is_entrypoint())
        {
            Some((name, server)) => Some((
                server,
                crate::mcp::resolve_mcp_env(name, server.env().clone(), &BTreeMap::new())?,
            )),
            None => None,
        };
        let container = host
            .prepare(
                &spec,
                host.container_name(&spec.name),
                entrypoint,
                &mut self.abandoned,
            )
            .await?;

        // A no-op when the session has no interceptor. Armed across the connect
        // because that is where a caller's timeout or `select!` drops this
        // future, and the container's own `Drop` removes only the container.
        let attachment = host.uncommitted(container.name());
        let connected =
            connect_sidecar_servers(&container, &spec, &self.log_dir, self.mcp_call_timeout_secs)
                .await;
        // Both arms below see to the attachment themselves: the failure detaches
        // it in order, and the commit keeps it for the session.
        attachment.disarm();
        match connected {
            Ok((clients, tools)) => {
                self.sidecars.insert(spec.name.clone(), container);
                self.clients
                    .extend(clients.into_iter().map(|(name, c)| (name, Arc::new(c))));
                self.tools.extend(tools.iter().cloned());
                Ok(tools)
            }
            Err(e) => Err(host
                .unwind(&spec.name, e, container, &mut self.abandoned)
                .await),
        }
    }

    /// What a sidecar of this session needs of it, held apart from it: see
    /// [`SidecarHost`].
    pub(crate) async fn sidecar_host(&self) -> Result<SidecarHost> {
        Ok(SidecarHost {
            selector: self.container.selector().to_string(),
            session_suffix: self.container.session_suffix().to_string(),
            host_workspace: self.container.host_workspace().to_path_buf(),
            container_workspace: self.container.container_workspace().to_path_buf(),
            uid: self.container.uid(),
            gid: self.container.gid(),
            home: self.container.home_dir(),
            // Read when the user was bootstrapped at launch, so this is the
            // cached answer.
            pid: self.container.pid().await?,
            log_dir: self.log_dir.clone(),
            network: Some(self.network.clone()),
            network_spec: self.network_spec.clone(),
        })
    }

    /// Tools advertised by every connected MCP server: launch-time servers in
    /// `(server, name)` order matching the effective MCP map's `BTreeMap`
    /// iteration followed by each server's advertised order, then each
    /// [`Outrig::add_sidecar`]'s tools in call order.
    pub fn tools(&self) -> &[ToolHandle] {
        &self.tools
    }

    /// Run `argv` in the **primary** container as the session's runtime user,
    /// with all three stdio streams piped back to the caller. See
    /// [`ExecOptions`] for the environment and working directory it runs
    /// under.
    ///
    /// This is the supported way to reach the primary: the `Container` itself
    /// stays private, because the session owns it and will stop it at
    /// [`Outrig::shutdown`]. For a command you just want the output of, use
    /// [`Outrig::exec_capture`].
    ///
    /// # The returned child is yours, and it is kill-on-drop
    ///
    /// Hold the handle and `wait()` for the command's own exit, or `kill()`
    /// then `wait()` to stop it and see it stop. Dropping the handle instead
    /// SIGKILLs the `podman exec` client without leaving anything to wait on,
    /// which is the fallback rather than the way to cancel. Killing the client
    /// does not stop the command: that runs in the container and outlives its
    /// client, so stopping the workload means stopping the session. See
    /// [`Container::exec_stdio`] for the whole of it.
    pub async fn exec_stdio(&self, argv: &[String], options: &ExecOptions) -> Result<Child> {
        self.container.exec_stdio(argv, options).await
    }

    /// [`Outrig::exec_stdio`], driven to completion: stdout and stderr are
    /// drained concurrently and returned with the exit status. A non-zero
    /// exit is data on the returned [`Output`], not an error. Its stdin is
    /// empty -- it reads end-of-file at once -- so a command that needs input
    /// goes through [`Outrig::exec_stdio`].
    pub async fn exec_capture(&self, argv: &[String], options: &ExecOptions) -> Result<Output> {
        self.container.exec_capture(argv, options).await
    }

    /// The primary container, for the crate's own drivers of it -- the agent
    /// loop starts the session's interpreter here, the one container `launch`
    /// mounted the payload into. Crate-private for the reason above.
    pub(crate) fn primary(&self) -> &Container {
        &self.container
    }

    /// Dispatch an MCP `tools/call` to the named server. `server` must
    /// match a key in the effective MCP map; `tool` is the
    /// un-namespaced tool name as it appeared in [`Outrig::tools`].
    pub async fn call_tool(&self, server: &str, tool: &str, args: Value) -> Result<McpToolResult> {
        let client = self
            .clients
            .get(server)
            .ok_or_else(|| OutrigError::Configuration(format!("no mcp server named {server:?}")))?;
        client.call_tool(tool, args).await
    }

    /// Shut down every MCP server (close-stdin -> 2 s grace -> SIGKILL),
    /// then detach the network interceptor from every container, stop the
    /// sidecars, and finally stop the primary. Errors during MCP, network
    /// and sidecar shutdown are logged and swallowed so a single misbehaving
    /// server or sidecar can't strand the rest; the primary `stop` error, if
    /// any, propagates.
    pub async fn shutdown(self) -> Result<()> {
        self.stop_all().await.0
    }

    /// [`Outrig::shutdown`], saying why each container that may not have
    /// stopped -- the primary, a sidecar, one an earlier failure left -- was
    /// not confirmed stopped. Empty when every one was.
    pub(crate) async fn stop(self) -> Vec<String> {
        let (primary, mut failed) = self.stop_all().await;
        if let Err(e) = primary {
            failed.push(format!("the primary container: {e}"));
        }
        failed
    }

    /// The primary's stop, and why each other container's failed.
    async fn stop_all(self) -> (Result<()>, Vec<String>) {
        let Self {
            abandoned,
            sidecars,
            container,
            clients,
            network,
            ..
        } = self;
        for (name, arc) in clients {
            match Arc::try_unwrap(arc) {
                Ok(client) => {
                    if let Err(e) = client.shutdown().await {
                        tracing::warn!(
                            target: "outrig::outrig",
                            "mcp shutdown for {name:?} failed: {e}"
                        );
                    }
                }
                Err(_) => {
                    tracing::warn!(
                        target: "outrig::outrig",
                        "mcp client {name:?} still has outstanding refs at \
                         shutdown; relying on Drop"
                    );
                }
            }
        }
        // Taken out of its lock, so a `SidecarHost` the session's MCP table
        // still holds finds nothing left to attach to.
        let network = network.lock().await.take();
        if let Some(network) = network
            && let Err(e) = network.shutdown().await
        {
            tracing::warn!(target: "outrig::outrig", "network shutdown: {e}");
        }
        let mut failed = Vec::new();
        // Cleanup-only containers first: they are the ones already known not
        // to have stopped, and this is the orderly retry they were kept for.
        for abandoned in abandoned {
            if let Err(e) = abandoned.stop(SHUTDOWN_GRACE).await {
                tracing::warn!(
                    target: "outrig::outrig",
                    "abandoned sidecar stop failed: {e}"
                );
                failed.push(format!("an abandoned sidecar: {e}"));
            }
        }
        for (name, sidecar) in sidecars {
            if let Err(e) = sidecar.stop(SHUTDOWN_GRACE).await {
                tracing::warn!(
                    target: "outrig::outrig",
                    "sidecar {name:?} stop failed: {e}"
                );
                failed.push(format!("sidecar {name:?}: {e}"));
            }
        }
        (container.stop(SHUTDOWN_GRACE).await, failed)
    }
}

/// Reject a [`SidecarSpec`] that could not start or would corrupt the
/// session's flat server namespace. Pure checks, no podman. Generic over
/// the map values so the checks are testable with plain name maps.
///
/// The name-shape, image-ref, and placement rules run through
/// `config::validate`, so a hand-built spec is refused by the same code, with
/// the same text, as the equivalent `[sidecars.<sc>]` block. Where those
/// messages name an image-config, this path supplies its podman image ref
/// instead -- a library spec has no image-config to name.
///
/// `helper_available` is [`enter::is_available`]'s answer, threaded in rather
/// than read here so the missing-`outrig-enter` rejection is testable on a
/// host that does have the helper.
/// Whether `spec` is one [`Outrig::add_sidecar`] would start, apart from
/// what the session already runs: for the session's MCP table, which starts
/// its sidecars apart from the [`Outrig`]'s.
pub(crate) fn validate_sidecar(spec: &SidecarSpec) -> Result<()> {
    let none = BTreeMap::<String, ()>::new();
    validate_sidecar_spec(spec, &none, &none, enter::is_available())
}

fn validate_sidecar_spec<C, S>(
    spec: &SidecarSpec,
    existing_clients: &BTreeMap<String, C>,
    existing_sidecars: &BTreeMap<String, S>,
    helper_available: bool,
) -> Result<()> {
    check_sidecar_name(&spec.name)?;
    if existing_sidecars.contains_key(&spec.name) {
        return Err(OutrigError::Configuration(format!(
            "sidecar {:?} is already running",
            spec.name
        )));
    }
    check_sidecar_image(&spec.name, &spec.image)?;
    if let Some(network) = &spec.network {
        network.attachment_policy()?;
    }

    for (name, server) in &spec.servers {
        if !is_valid_mcp_server_name(name) {
            return Err(OutrigError::Configuration(format!(
                "sidecar {:?}: invalid mcp server name {name:?}",
                spec.name
            )));
        }
        if name == crate::tool_name::RESERVED_SERVER {
            return Err(OutrigError::Configuration(format!(
                "sidecar {:?}: mcp server name {name:?} is reserved for OutRig's \
                 built-in tools; its tools would collide with `{name}__*`",
                spec.name
            )));
        }
        if server.command().is_some_and(<[String]>::is_empty) {
            return Err(OutrigError::Configuration(format!(
                "sidecar {:?}: mcp server {name:?} has an empty command",
                spec.name
            )));
        }
        if let Some(value) = server.call_timeout_secs() {
            check_mcp_call_timeout_secs(
                &format!(
                    "sidecar {:?} mcp server {name:?} call-timeout-secs",
                    spec.name
                ),
                value,
            )?;
        }
        if existing_clients.contains_key(name) {
            return Err(OutrigError::Configuration(format!(
                "sidecar {:?}: mcp server name {name:?} is already connected in this \
                 session (the per-session server namespace is flat)",
                spec.name
            )));
        }
    }

    check_view_exclusions(
        &spec.name,
        spec.view,
        spec.workspace,
        spec.security.capabilities.profile,
        &spec.security.capabilities.cap_drop,
        spec.security.no_new_privileges,
    )?;
    let hosted: Vec<(&str, bool)> = spec
        .servers
        .iter()
        .map(|(name, server)| (name.as_str(), server.is_entrypoint()))
        .collect();
    check_entrypoint_hosting(&spec.image, &spec.name, spec.view, &hosted)?;

    // Checked after the placement rules so a spec that is wrong on its own
    // terms says so, rather than blaming a missing helper it would not have
    // used anyway.
    if spec.view == SidecarView::Primary && !helper_available {
        return Err(OutrigError::FilesystemHelperUnavailable);
    }
    Ok(())
}

/// A session's network interceptor, shared between the [`Outrig`] that
/// launched it and each [`SidecarHost`] taken from it. Locked only to attach,
/// detach or retire one container, never across a server's handshake. The
/// shutdown takes it out, whoever else holds the `Arc`: an attach, detach or
/// retire after that finds nothing to do.
pub(crate) type SharedNetwork = Arc<tokio::sync::Mutex<Option<SessionNetwork>>>;

/// Created even for a Default-mode session, but opens no audit file and checks
/// no tooling until its first intercepted container. The outer shared Option
/// distinguishes this dormant state from a session that has shut down.
pub(crate) struct SessionNetwork {
    interceptor: Option<NetworkInterceptor>,
    log_dir: PathBuf,
    session_id: String,
}

impl SessionNetwork {
    fn new(log_dir: &Path, session_id: &str) -> Self {
        Self {
            interceptor: None,
            log_dir: log_dir.into(),
            session_id: session_id.into(),
        }
    }

    async fn attach(&mut self, container: &Container, policy: NetworkPolicy) -> Result<()> {
        if self.interceptor.is_none() {
            self.interceptor = Some(
                NetworkInterceptor::new(
                    &self.log_dir,
                    &self.session_id,
                    NetworkPolicy::allow_all(),
                )
                .await?,
            );
        }
        self.interceptor
            .as_mut()
            .expect("initialized")
            .attach_with_policy(container, policy)
            .await
    }

    async fn detach(&mut self, name: &str) -> Result<()> {
        if let Some(interceptor) = &mut self.interceptor
            && interceptor.is_attached(name)
        {
            interceptor.detach(name).await?;
        }
        Ok(())
    }

    fn retire_attachment(&mut self, name: &str) {
        if let Some(interceptor) = &mut self.interceptor {
            interceptor.retire_attachment(name);
        }
    }

    async fn shutdown(self) -> Result<()> {
        if let Some(interceptor) = self.interceptor {
            interceptor.shutdown().await?;
        }
        Ok(())
    }
}

/// What a sidecar needs of the session it joins, held apart from the
/// [`Outrig`] that launched the session: the facts of the primary a sidecar
/// reads -- its workspace, its user, its namespaces for a primary view -- where
/// the session's logs go, and the session's interceptor. [`Outrig::add_sidecar`]
/// starts its sidecars through one, and so does a session's MCP table, which
/// holds one for its life and needs no borrow of the session's [`Outrig`].
#[derive(Clone)]
pub(crate) struct SidecarHost {
    selector: String,
    session_suffix: String,
    host_workspace: PathBuf,
    container_workspace: PathBuf,
    uid: u32,
    gid: u32,
    home: Option<String>,
    pid: u32,
    log_dir: PathBuf,
    network: Option<SharedNetwork>,
    network_spec: NetworkSpec,
}

impl std::fmt::Debug for SidecarHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarHost")
            .field("session_suffix", &self.session_suffix)
            .finish_non_exhaustive()
    }
}

impl SidecarHost {
    /// A host with no primary behind it, whose interceptor is `network`: for a
    /// test of what a placement stops and detaches.
    #[cfg(test)]
    pub(crate) fn bare(network: Option<SharedNetwork>) -> Self {
        Self {
            selector: String::new(),
            session_suffix: "test".to_string(),
            host_workspace: PathBuf::new(),
            container_workspace: PathBuf::new(),
            uid: 0,
            gid: 0,
            home: None,
            pid: 0,
            log_dir: std::env::temp_dir(),
            network,
            network_spec: NetworkSpec::default(),
        }
    }

    /// The container name a sidecar named `sidecar` gets in this session.
    pub(crate) fn container_name(&self, sidecar: &str) -> String {
        crate::container::sidecar_container_name(&self.session_suffix, sidecar)
    }

    /// Where the session's logs go: each server's stderr among them.
    pub(crate) fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// The sidecar `spec` describes, as `container_name`: created and
    /// initialized with `entrypoint`'s environment baked in when it hosts that
    /// entrypoint server, which then starts only when it is connected, or else
    /// started; its user bootstrapped where identity matters; and attached to
    /// the session's interceptor. Not connected. A failure stops what was
    /// started, keeping a container that would not stop in `abandoned`.
    pub(crate) async fn prepare(
        &self,
        spec: &SidecarSpec,
        container_name: String,
        entrypoint: Option<(&SidecarServerSpec, BTreeMap<String, ResolvedEnvValue>)>,
        abandoned: &mut Vec<Container>,
    ) -> Result<Container> {
        // MCP placements also reach this boundary directly, without add_sidecar.
        refuse_sidecar_resources(spec)?;
        let policy = spec
            .effective_network(&self.network_spec)
            .attachment_policy()?;
        let workspace_access = spec.workspace.mount_access();
        if workspace_access.is_some() && self.host_workspace.as_os_str().is_empty() {
            return Err(OutrigError::Configuration(format!(
                "sidecar {:?} requests workspace access but the session has no workspace",
                spec.name
            )));
        }
        let launch = ContainerLaunchSpec {
            workspace: workspace_access.map(|access| {
                ContainerWorkspace::new(&self.host_workspace, &self.container_workspace, access)
            }),
            mounts: spec
                .mounts
                .iter()
                .map(|mount| {
                    ContainerMount::new(mount.host.clone(), mount.container.clone(), mount.access)
                })
                .collect(),
            capabilities: ContainerCapabilities::from(&spec.security.capabilities),
            devices: spec.security.devices.clone(),
            no_new_privileges: spec.security.no_new_privileges,
            unmask: spec.security.unmask.clone(),
            labels: BTreeMap::from([
                (LABEL_SESSION.to_string(), self.session_suffix.clone()),
                (LABEL_SIDECAR.to_string(), spec.name.clone()),
            ]),
            // Set by `create_entrypoint` for a `view = "primary"` sidecar;
            // every other placement leaves it `None`.
            primary_view: None,
        };
        let image = ImageTag::new(spec.image.clone());
        let hosts_entrypoint = entrypoint.is_some();
        let container = match entrypoint {
            Some((server, env)) => {
                self.create_entrypoint(spec, server, env, launch, image, container_name)
                    .await?
            }
            None if policy.is_some() => {
                Container::start_named_held(&image, launch, container_name, None).await?
            }
            None => Container::start_named(&image, launch, container_name, None).await?,
        };

        // Bootstrap only where identity matters; `bootstrap_needed` owns the
        // entrypoint-host exemption, so both paths get it from one place.
        let needs_bootstrap = sidecar::bootstrap_needed(
            hosts_entrypoint,
            !spec.servers.is_empty(),
            spec.workspace,
            !spec.mounts.is_empty(),
        );
        // Every failure from here on has a live container behind it, so every
        // one reports what stopping it could not do. A sidecar that was
        // created and could not be stopped was never added to the session and
        // has no orderly owner left, which is not a detail to fold into the
        // error that started it.
        //
        // Held from here until it is handed over, so a preparation dropped
        // part-way -- a start cut off at its budget, or cancelled -- leaves the
        // container in `abandoned` for a stop to find.
        let mut held = Unowned::new(container, abandoned);
        let attachment = self.uncommitted(held.get().name());
        let intercepting = policy.is_some();
        if let Some(policy) = policy {
            let attached = match &self.network {
                Some(network) => match network.lock().await.as_mut() {
                    Some(network) => network.attach(held.get(), policy).await,
                    None => Err(OutrigError::Configuration(
                        "the session's network interceptor has shut down".into(),
                    )),
                },
                None => Err(OutrigError::Configuration(
                    "the session has no network owner".into(),
                )),
            };
            if let Err(e) = attached {
                return Err(unwound(&spec.name, e, Vec::new(), held, SHUTDOWN_GRACE).await);
            }
        }
        let ready = async {
            if intercepting && !hosts_entrypoint {
                held.get_mut().release().await?;
            }
            if needs_bootstrap {
                held.get_mut().bootstrap_user().await?;
            }
            Ok::<_, OutrigError>(())
        }
        .await;
        if let Err(e) = ready {
            let mut residue = Vec::new();
            if let Err(e) = self.detach(held.get().name()).await {
                residue.push(e);
            }
            return Err(unwound(&spec.name, e, residue, held, SHUTDOWN_GRACE).await);
        }
        attachment.disarm();
        Ok(held.into_inner())
    }

    /// `podman create` + `podman init` an entrypoint-stdio sidecar without
    /// running its ENTRYPOINT: the interceptor attaches to the initialized
    /// network namespace first, and the `podman start --attach` that finally
    /// runs the server happens when it is connected. The server's environment,
    /// `env`, is baked in here because `podman start` carries no `--env`.
    ///
    /// A `view = "primary"` sidecar additionally takes the primary's
    /// namespaces and materializes the `outrig-enter` launcher *before*
    /// anything is created, so a missing helper fails without leaving a
    /// container behind.
    async fn create_entrypoint(
        &self,
        spec: &SidecarSpec,
        server: &SidecarServerSpec,
        env: BTreeMap<String, ResolvedEnvValue>,
        mut launch: ContainerLaunchSpec,
        image: ImageTag,
        container_name: String,
    ) -> Result<Container> {
        let (image_entrypoint, image_cmd) = if spec.view == SidecarView::Primary {
            // The log dir is otherwise created lazily by the first MCP
            // connection, which for an entrypoint server happens after the
            // helper is already needed.
            tokio::fs::create_dir_all(&self.log_dir)
                .await
                .path_ctx("create directory", &self.log_dir)?;
            let payload = image::read_image_entrypoint_cmd(&image, None).await?;
            // `home` is `Some` here: the session's primary is bootstrapped at
            // launch, and a sidecar joins a launched session.
            let payload_home = self.home.clone().ok_or_else(|| {
                OutrigError::Configuration(
                    "a view = \"primary\" sidecar needs the primary's user, which has not been \
                     bootstrapped"
                        .to_string(),
                )
            })?;
            launch.primary_view = Some(PrimaryView::new(
                &self.selector,
                self.pid,
                enter::materialize(&self.log_dir)?,
                payload_home,
            ));
            payload
        } else {
            (Vec::new(), Vec::new())
        };

        let options = ContainerCreateOptions::new(image, launch, container_name)
            .with_resolved_env(env)
            .with_intercept_dns(
                spec.effective_network(&self.network_spec).mode != NetworkMode::Default,
            )
            .with_args(sidecar::entrypoint_create_args(
                spec.view,
                &image_entrypoint,
                &image_cmd,
                server.args(),
                &self.container_workspace,
                Some((self.uid, self.gid)),
            ));
        Container::create_initialized(options).await
    }

    /// A sidecar whose servers did not connect, `failed`: detached from the
    /// interceptor and stopped, the failure reported with whatever either of
    /// those could not do. A container that would not stop is kept in
    /// `abandoned`.
    pub(crate) async fn unwind(
        &self,
        sidecar: &str,
        failed: OutrigError,
        container: Container,
        abandoned: &mut Vec<Container>,
    ) -> OutrigError {
        // Both compensations are attempted, and what either of them could not
        // do travels with the failure rather than being dropped. A detach that
        // failed means the sidecar is still carrying interception no
        // attachment owns, and there is no later retry path once this returns
        // -- so the caller has to be told, not just the reason its servers
        // would not start.
        let held = Unowned::new(container, abandoned);
        let mut residue = Vec::new();
        if let Err(detached) = self.detach(held.get().name()).await {
            residue.push(detached);
        }
        unwound(sidecar, failed, residue, held, SHUTDOWN_GRACE).await
    }

    /// Detach the container named `name` from the session's interceptor, when
    /// the session has one.
    pub(crate) async fn detach(&self, name: &str) -> Result<()> {
        match &self.network {
            Some(network) => match network.lock().await.as_mut() {
                Some(network) => network.detach(name).await,
                None => Ok(()),
            },
            None => Ok(()),
        }
    }

    /// An attachment for the container named `name`, to be retired if it is
    /// dropped before [`UncommittedAttachment::disarm`].
    pub(crate) fn uncommitted(&self, name: &str) -> UncommittedAttachment {
        UncommittedAttachment::arm(self.network.clone(), name)
    }
}

/// A sidecar's interceptor attachment between a successful `attach` and the
/// point where [`Outrig::add_sidecar`] either commits it or detaches it in
/// order.
///
/// Dropped while still armed -- the add's future dropped mid-connect, by a
/// timeout or a `select!` -- it retires the attachment. That frees the name,
/// which a retried add of the same sidecar needs: it gets the same container
/// name, and would be refused as already attached until `shutdown`. It does
/// not end the interception, because the sidecar's own `Drop` only *requests*
/// the container's removal in the background and nothing here can tell when it
/// lands. A server that withheld `initialize` stays filtered, and its audit
/// records are still written, until `shutdown` tears the attachment down in
/// order.
pub(crate) struct UncommittedAttachment {
    network: Option<SharedNetwork>,
    container: String,
}

impl UncommittedAttachment {
    fn arm(network: Option<SharedNetwork>, container: &str) -> Self {
        Self {
            network,
            container: container.to_string(),
        }
    }

    /// The add reached a path that sees to the attachment itself.
    pub(crate) fn disarm(mut self) {
        self.network = None;
    }
}

impl Drop for UncommittedAttachment {
    fn drop(&mut self) {
        let Some(network) = self.network.take() else {
            return;
        };
        // Retired at once when nothing holds the interceptor; otherwise on a
        // task of its own once it is free, since `Drop` cannot wait -- and
        // with no runtime left to run that task, nothing is left to attach the
        // name again either.
        if let Ok(mut held) = network.try_lock() {
            if let Some(held) = held.as_mut() {
                held.retire_attachment(&self.container);
            }
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let container = std::mem::take(&mut self.container);
        runtime.spawn(async move {
            if let Some(network) = network.lock().await.as_mut() {
                network.retire_attachment(&container);
            }
        });
    }
}

/// Stop `container` and report `source` with whatever stopping it could not
/// do. The pre-connect shape of [`unwound`], where there is no attachment to
/// detach yet.
/// A container on its way to an owner, held so that if what holds it is
/// dropped first -- a start cut off at its budget, or cancelled -- it lands in
/// `abandoned` for a later stop to find and prove, rather than with `Drop`'s
/// detached removal, which reports nothing.
pub(crate) struct Unowned<'a> {
    container: Option<Container>,
    abandoned: &'a mut Vec<Container>,
}

impl<'a> Unowned<'a> {
    pub(crate) fn new(container: Container, abandoned: &'a mut Vec<Container>) -> Self {
        Self {
            container: Some(container),
            abandoned,
        }
    }

    pub(crate) fn get(&self) -> &Container {
        self.container.as_ref().expect("held until handed over")
    }

    fn get_mut(&mut self) -> &mut Container {
        self.container.as_mut().expect("held until handed over")
    }

    /// Handed over to its owner: no longer kept.
    pub(crate) fn into_inner(mut self) -> Container {
        self.container.take().expect("held until handed over")
    }

    /// Stop it, in place: gone once that worked, and still held if not.
    pub(crate) async fn stop(&mut self, grace: Duration) -> Result<()> {
        self.get_mut().stop_in_place(grace).await?;
        self.container = None;
        Ok(())
    }
}

impl Drop for Unowned<'_> {
    fn drop(&mut self) {
        if let Some(container) = self.container.take() {
            self.abandoned.push(container);
        }
    }
}

/// Stop the container `held`, add that to `residue`, and report the lot.
///
/// A clean unwind returns the failure that started it and nothing else: the
/// machine is as it was, and the call can be tried again. Anything left over
/// is a different thing to be told, because the sidecar is running and no
/// longer has an owner.
async fn unwound(
    sidecar: &str,
    source: OutrigError,
    mut residue: Vec<OutrigError>,
    mut held: Unowned<'_>,
    grace: Duration,
) -> OutrigError {
    // The handle stays if it did not stop -- or if this is dropped while it
    // stops: a sidecar left running with nothing holding it has only `Drop`'s
    // detached removal, which reports nothing and which `shutdown` cannot
    // retry.
    let Err(stopped) = held.stop(grace).await else {
        // Stopping it worked, so the container is gone and its namespaces with
        // it -- including the interception a failed detach could not undo, and
        // the rules and resolver it would have undone. `SidecarNotUnwound` is
        // a claim that something is still running and unowned, and nothing is;
        // the failure that started the unwind is the whole story. What detach
        // could not do is logged rather than reported, because it no longer
        // describes anything a caller could act on.
        for superseded in residue {
            tracing::warn!(
                target: "outrig::outrig",
                sidecar,
                "unwinding {sidecar:?} left this ({superseded}); stopping the \
                 container afterwards worked, so nothing is left behind"
            );
        }
        // The same rule one level in: if what started the unwind was itself an
        // attach that could not be undone, the container it was worried about
        // is the one just confirmed gone.
        return crate::error::superseded_by_a_confirmed_stop(source, sidecar);
    };
    residue.push(stopped);
    // Kept in `abandoned` as `held` goes.
    drop(held);
    OutrigError::SidecarNotUnwound(Box::new(SidecarUnwindFailure {
        sidecar: sidecar.to_string(),
        source: Box::new(source),
        residue,
    }))
}

/// Connect every server in `spec` against the started sidecar and index its
/// tools. On failure every client connected so far (including the failing
/// one, when it got that far) is shut down before the error propagates.
/// `session_call_timeout_secs` is the session's `tools/call` deadline for a
/// server that declares none of its own.
async fn connect_sidecar_servers(
    container: &Container,
    spec: &SidecarSpec,
    log_dir: &Path,
    session_call_timeout_secs: Option<u64>,
) -> Result<(BTreeMap<String, McpClient>, Vec<ToolHandle>)> {
    let mut clients: BTreeMap<String, McpClient> = BTreeMap::new();
    let mut tools: Vec<ToolHandle> = Vec::new();
    for (name, server) in &spec.servers {
        // An entrypoint server's container was created with its env and args
        // baked in; `podman start --attach` here is what finally runs it.
        let connected = match server.command() {
            Some(command) => {
                // Through the constructor rather than a `Full` literal, so a
                // field added to that variant is still filled in exactly one
                // place. Placement is already settled -- this server's
                // container is the one we were handed.
                let mcp_spec = McpServerSpec::exec(command).with_env(server.env().clone());
                McpClient::connect_via_podman_exec_with_source(
                    container,
                    &mcp_spec,
                    name,
                    McpDeclarationSource::LaunchSpec,
                    log_dir,
                    &BTreeMap::new(),
                )
                .await
            }
            None => {
                McpClient::connect_via_podman_start(
                    container,
                    name,
                    McpDeclarationSource::LaunchSpec,
                    log_dir,
                )
                .await
            }
        };
        let client = match connected {
            Ok(client) => client.with_call_timeout(effective_mcp_call_timeout(
                server.call_timeout_secs(),
                session_call_timeout_secs,
            )),
            Err(e) => {
                shutdown_partial_clients(clients).await;
                return Err(e);
            }
        };
        match client.list_tools().await {
            Ok(listed) => {
                tools.extend(tool_handles(name, listed));
                clients.insert(name.clone(), client);
            }
            Err(e) => {
                let _ = client.shutdown().await;
                shutdown_partial_clients(clients).await;
                return Err(e);
            }
        }
    }
    Ok((clients, tools))
}

/// Unwind helper for a failed [`Outrig::add_sidecar`].
async fn shutdown_partial_clients(clients: BTreeMap<String, McpClient>) {
    for (_, client) in clients {
        let _ = client.shutdown().await;
    }
}

/// Index one server's advertised tools as [`ToolHandle`]s.
fn tool_handles(server: &str, listed: Vec<McpTool>) -> Vec<ToolHandle> {
    listed
        .into_iter()
        .map(|t| ToolHandle {
            server: server.to_string(),
            name: t.name,
            description: t.description.unwrap_or_default(),
            input_schema: t.input_schema,
            title: t.title,
            output_schema: t.output_schema,
            annotations: t.annotations,
            icons: t.icons,
            meta: t.meta,
        })
        .collect()
}

pub(crate) fn refuse_sidecar_resources(spec: &SidecarSpec) -> Result<()> {
    if !spec.resources.is_empty() {
        return Err(OutrigError::Configuration(
            "sidecar resources require the resource runtime, which is not yet available".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_sidecar_preparation_refuses_resources_for_both_start_modes() {
        let host = SidecarHost::bare(None);
        let mut spec = SidecarSpec::from_image("reader", "localhost/never-resource-reader");
        spec.resources.push("context".into());
        let server = SidecarServerSpec::entrypoint(Vec::<String>::new());
        for entrypoint in [false, true] {
            let mut abandoned = Vec::new();
            let error = host
                .prepare(
                    &spec,
                    "never-resource-reader".into(),
                    entrypoint.then(|| (&server, BTreeMap::new())),
                    &mut abandoned,
                )
                .await
                .expect_err("resources must be refused")
                .to_string();
            assert!(
                error.contains("sidecar resources require the resource runtime"),
                "{error}"
            );
            assert!(abandoned.is_empty());
        }
    }

    #[test]
    fn shared_host_keeps_both_servers_until_primary_label_precedence_is_known() {
        let cfg = Config::load_from_str(
            r#"
[sidecars.tools]
image = "busybox"
[images.work]
image-name = "busybox"
[images.work.mcp]
local = { command = ["serve"], sidecar = "tools" }
[mcp.remote]
sidecar = "tools"
"#,
        )
        .unwrap();
        cfg.validate(None).unwrap();
        let mut plan = sidecar::plan_from_config(&cfg, &cfg.images["work"]);
        sidecar::merge_global_mcp(&mut plan, &cfg);
        let (_, sidecars) = plan_to_launch_parts(&plan, Path::new("/repo"));
        assert_eq!(
            sidecars[0]
                .servers
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["local", "remote"]
        );
        assert!(sidecars[0].servers["remote"].is_entrypoint());
    }

    /// A block's servers lower for the session's MCP table: each in the primary as declared, one
    /// in a `start = "manual"` sidecar kept aside by name, and every name the block declares
    /// remembered, so a label entry of one is not added. No sidecar starts automatically here, so
    /// nothing is built or pulled.
    #[tokio::test]
    async fn a_blocks_servers_lower_for_the_mcp_table() {
        let config = Config::load_from_str(
            r#"
[images.x]
image-name = "docker.io/library/alpine:latest"

[sidecars.later]
image = "x"
start = "manual"

[images.x.mcp]
fs    = { command = ["fs-server"] }
my-fs = { command = ["my-fs-server"], call-timeout-secs = 30 }
held  = { command = ["held-server"], sidecar = "later" }
"#,
        )
        .expect("config parses");
        let repo = tempfile::tempdir().expect("a repo");
        let configured = ConfiguredMcp::from_config(&config, "x", repo.path()).await;
        assert_eq!(
            configured.primary.keys().collect::<Vec<_>>(),
            ["fs", "my-fs"]
        );
        assert_eq!(configured.primary["my-fs"].call_timeout_secs(), Some(30));
        assert!(configured.sidecars.is_empty());
        assert_eq!(
            configured.manual,
            BTreeMap::from([("held".to_string(), "later".to_string())])
        );
        assert_eq!(
            configured.names.iter().collect::<Vec<_>>(),
            ["fs", "held", "my-fs"]
        );
        assert!(
            ConfiguredMcp::from_config(&config, "absent", repo.path())
                .await
                .primary
                .is_empty()
        );
    }

    fn log_dir() -> PathBuf {
        PathBuf::from("logs")
    }

    /// A sidecar that could not be unwound is reported as such *and* its
    /// container is kept. Reporting alone leaves a running sidecar with
    /// nothing holding it, so `shutdown` has nothing to retry and the caller
    /// is told about a container no one can do anything about.
    #[tokio::test]
    async fn a_sidecar_that_would_not_stop_is_kept_for_teardown() {
        // Reaches `stop_inner`, and so `try_capture_logged_until`'s callsites,
        // with no subscriber installed. See `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let mut abandoned = Vec::new();

        let reported = unwound(
            "tools",
            OutrigError::Configuration("the sidecar never came up".to_string()),
            Vec::new(),
            Unowned::new(Container::unstoppable(), &mut abandoned),
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(
            abandoned.len(),
            1,
            "a container that would not stop has to stay owned: {reported}"
        );
        let OutrigError::SidecarNotUnwound(failure) = &reported else {
            panic!("a stop that failed is not a clean unwind: {reported:#?}");
        };
        assert_eq!(failure.sidecar, "tools");
        assert_eq!(
            failure.residue.len(),
            1,
            "and what stopping could not do is reported: {failure:#?}"
        );
        assert!(
            failure.source.to_string().contains("never came up"),
            "alongside the failure that started the unwind: {failure:#?}"
        );
    }

    /// A stop that worked settles the question a failed detach left open. The
    /// container is gone and its namespaces with it, so the interception the
    /// detach could not undo is gone too -- reporting residue would send a
    /// caller looking for something that no longer exists.
    #[tokio::test]
    async fn a_stop_that_worked_supersedes_a_detach_that_did_not() {
        // Reaches `stop_inner`, and so `try_capture_logged_until`'s callsites,
        // with no subscriber installed. See `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let mut abandoned = Vec::new();

        let reported = unwound(
            "tools",
            OutrigError::Configuration("the servers never connected".to_string()),
            vec![OutrigError::Configuration(
                "detaching the interceptor failed".to_string(),
            )],
            // A borrowed container: stopping it is a no-op that cannot fail.
            Unowned::new(Container::stops_cleanly(), &mut abandoned),
            Duration::from_secs(1),
        )
        .await;

        assert!(abandoned.is_empty(), "nothing was left to own");
        assert!(
            matches!(
                reported,
                OutrigError::Configuration(ref why) if why.contains("never connected")
            ),
            "a container that is gone is not residue: {reported:#?}"
        );
    }

    /// A confirmed stop settles what the *attach* left open too. An
    /// `attach` that could not be fully undone says the container may still
    /// be carrying interception nothing owns -- true until the container is
    /// gone, and handing it to a caller afterwards reports obligations
    /// against something that no longer exists, next to "session unaffected".
    #[tokio::test]
    async fn a_confirmed_stop_supersedes_an_attach_that_could_not_be_undone() {
        // Reaches `stop_inner`, and so `try_capture_logged_until`'s callsites,
        // with no subscriber installed. See `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let mut abandoned = Vec::new();

        let reported = unwound(
            "tools",
            OutrigError::NetworkAttachNotUndone(Box::new(crate::error::NetworkAttachFailure {
                container: "outrig-tools".to_string(),
                source: Box::new(OutrigError::Configuration(
                    "the nft apply failed".to_string(),
                )),
                residue: vec![OutrigError::Configuration(
                    "and the resolver did not go back".to_string(),
                )],
            })),
            Vec::new(),
            Unowned::new(Container::stops_cleanly(), &mut abandoned),
            Duration::from_secs(1),
        )
        .await;

        assert!(abandoned.is_empty());
        assert!(
            matches!(reported, OutrigError::Configuration(ref why) if why.contains("nft apply")),
            "what stopped the attach is what is left to tell: {reported:#?}"
        );
        assert!(
            !reported.to_string().contains("obligation"),
            "and not obligations against a container that is gone: {reported}"
        );
    }

    /// The other half of the same rule: an unwind that worked reports only
    /// what started it, and keeps nothing. A caller branches on this to say
    /// the session is unaffected.
    #[tokio::test]
    async fn an_unwind_that_worked_keeps_nothing() {
        // Reaches `stop_inner`, and so `try_capture_logged_until`'s callsites,
        // with no subscriber installed. See `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let mut abandoned = Vec::new();
        let reported = unwound(
            "tools",
            OutrigError::Configuration("the sidecar never came up".to_string()),
            Vec::new(),
            // Nothing to stop: a borrowed container is one outrig never
            // started, and stopping it is a no-op that cannot fail.
            Unowned::new(Container::stops_cleanly(), &mut abandoned),
            Duration::from_secs(1),
        )
        .await;

        assert!(abandoned.is_empty(), "nothing was left to own");
        assert!(
            matches!(reported, OutrigError::Configuration(_)),
            "a clean unwind reports what started it and nothing else: {reported:#?}"
        );
    }

    /// A container on its way to an owner is kept for teardown when what
    /// holds it is dropped -- a start cut off at its budget, or cancelled --
    /// and when a stop through it is dropped part-way; handed over, or
    /// stopped, it is not.
    #[tokio::test]
    async fn a_container_dropped_on_its_way_is_kept_for_teardown() {
        // Reaches `stop_inner`'s callsites with no subscriber installed. See
        // `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let mut abandoned = Vec::new();
        drop(Unowned::new(Container::unstoppable(), &mut abandoned));
        assert_eq!(abandoned.len(), 1, "dropped while held");

        let mut abandoned = Vec::new();
        let mut held = Unowned::new(Container::slow_to_stop(), &mut abandoned);
        let stopping = tokio::time::timeout(Duration::from_millis(200), held.stop(SHUTDOWN_GRACE));
        assert!(stopping.await.is_err(), "the stop is cut off");
        drop(held);
        assert_eq!(abandoned.len(), 1, "dropped while it stopped");

        let mut abandoned = Vec::new();
        let handed = Unowned::new(Container::stops_cleanly(), &mut abandoned).into_inner();
        let mut held = Unowned::new(Container::stops_cleanly(), &mut abandoned);
        held.stop(SHUTDOWN_GRACE)
            .await
            .expect("a borrowed container stops");
        drop(held);
        assert!(abandoned.is_empty(), "handed over, or stopped");
        drop(handed);
    }

    #[test]
    fn sidecar_network_overrides_replace_rather_than_merge_the_session_policy() {
        let session_policy = NetworkPolicy::builder()
            .allow_host("session.example")
            .build()
            .unwrap();
        let session = NetworkSpec {
            mode: NetworkMode::Filter,
            policy: Some(session_policy.clone()),
        };
        let sidecar = SidecarSpec::from_image("web", "image");
        assert_eq!(
            std::mem::size_of_val(&sidecar.network),
            std::mem::size_of::<usize>(),
            "the optional override must not inflate every sidecar placement",
        );
        assert!(sidecar.network.is_none());
        assert_eq!(
            sidecar
                .effective_network(&session)
                .attachment_policy()
                .unwrap(),
            Some(session_policy)
        );
        assert!(
            sidecar
                .effective_network(&NetworkSpec::default())
                .attachment_policy()
                .unwrap()
                .is_none()
        );

        let own = NetworkPolicy::builder()
            .allow_host("sidecar.example")
            .build()
            .unwrap();
        let sidecar = sidecar.with_network_filter(own.clone());
        assert_eq!(
            sidecar
                .effective_network(&session)
                .attachment_policy()
                .unwrap(),
            Some(own.clone())
        );
        let sidecar = sidecar.with_network_mode(NetworkMode::Audit);
        assert_eq!(
            sidecar
                .effective_network(&session)
                .attachment_policy()
                .unwrap(),
            Some(NetworkPolicy::allow_all())
        );
        let sidecar = sidecar.with_network_mode(NetworkMode::Default);
        assert!(
            sidecar
                .effective_network(&session)
                .attachment_policy()
                .unwrap()
                .is_none()
        );
        let sidecar = sidecar.with_network_mode(NetworkMode::Filter);
        assert_eq!(
            sidecar
                .effective_network(&session)
                .attachment_policy()
                .unwrap(),
            Some(own)
        );
    }

    #[test]
    fn sidecar_filter_mode_requires_its_own_valid_policy() {
        let session = NetworkSpec {
            mode: NetworkMode::Filter,
            policy: Some(NetworkPolicy::allow_all()),
        };
        let sidecar =
            SidecarSpec::from_image("web", "image").with_network_mode(NetworkMode::Filter);
        let error = sidecar
            .effective_network(&session)
            .attachment_policy()
            .unwrap_err();
        assert!(error.to_string().contains("with_network_filter"));
        assert!(validate_sidecar(&sidecar).is_err());
        // Even a manually assigned policy must pass filter-mode validation.
        let sidecar = sidecar.with_network_filter(NetworkPolicy::default());
        assert!(
            sidecar
                .effective_network(&session)
                .attachment_policy()
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_dormant_session_network_needs_no_tools_or_audit_directory() {
        const CHILD: &str = "OUTRIG_TEST_DORMANT_NETWORK";
        if std::env::var_os(CHILD).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let log_dir = dir.path().join("not-created");
            let mut network = SessionNetwork::new(&log_dir, "dormant");
            network.detach("default-sidecar").await.unwrap();
            network.retire_attachment("default-sidecar");
            network.shutdown().await.unwrap();
            assert!(!log_dir.exists());
            return;
        }
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "outrig_::tests::a_dormant_session_network_needs_no_tools_or_audit_directory",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("PATH", "")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn from_image_defaults_to_merge_embedded_mcp() {
        let spec = LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir());

        assert_eq!(spec.embedded_mcp_policy, EmbeddedMcpPolicy::Merge);
    }

    #[test]
    fn builder_can_ignore_embedded_mcp() {
        let spec = LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir())
            .with_embedded_mcp_policy(EmbeddedMcpPolicy::Ignore);

        assert_eq!(spec.embedded_mcp_policy, EmbeddedMcpPolicy::Ignore);
    }

    #[test]
    fn builder_names_the_session() {
        let spec =
            LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir()).with_session_id("abc");

        assert_eq!(spec.session_id.as_deref(), Some("abc"));
    }

    /// OutRig's payload mounts as `payload::mounts()` hands them over, without
    /// unpacking anything.
    fn python_stand_in() -> [ContainerMount; 2] {
        [
            ContainerMount::shared_read_only("/host/python", "/outrig/python"),
            ContainerMount::shared_read_only("/host/package", "/outrig/lib"),
        ]
    }

    #[test]
    fn a_chosen_session_id_names_and_labels_the_primary() {
        let spec =
            LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir()).with_session_id("abc");

        let id = resolve_session_id(&spec).expect("a valid id");
        let (name, launch) = primary_launch(&spec, &id, python_stand_in());

        assert_eq!(name, "outrig-abc");
        assert_eq!(
            launch.labels,
            BTreeMap::from([(LABEL_SESSION.to_string(), "abc".to_string())])
        );
    }

    #[test]
    fn a_minted_session_id_has_the_cli_shape_and_labels_the_primary() {
        let spec = LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir());
        assert_eq!(spec.session_id, None, "the constructors choose no id");

        let id = resolve_session_id(&spec).expect("minted");
        let shape = regex::Regex::new(r"^\d{8}T\d{6}-[0-9a-f]{8}$").expect("a regex");
        assert!(shape.is_match(&id), "{id}");

        let (name, launch) = primary_launch(&spec, &id, python_stand_in());
        assert_eq!(name.strip_prefix("outrig-"), Some(id.as_str()));
        assert_eq!(
            launch.labels[LABEL_SESSION], id,
            "the label is the name's suffix"
        );
    }

    #[test]
    fn a_session_id_podman_cannot_name_is_refused_as_configuration() {
        for bad in ["", "a b", "a/b", "sid\u{e9}"] {
            let spec = LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir())
                .with_session_id(bad);
            match resolve_session_id(&spec) {
                Err(OutrigError::Configuration(msg)) => {
                    assert!(msg.contains(&format!("{bad:?}")), "{msg}");
                }
                Ok(id) => panic!("{bad:?} was accepted as {id:?}"),
                Err(other) => panic!("{bad:?} was refused as {other:?}"),
            }
        }
    }

    /// Through the public entry: refused before the payload is unpacked or
    /// podman is asked for anything, as the image that is never pulled shows.
    #[tokio::test]
    async fn launch_refuses_a_bad_session_id_before_starting_anything() {
        let spec = LaunchSpec::from_image("localhost/never-pulled", BTreeMap::new(), log_dir())
            .with_session_id("a b");

        let err = Outrig::launch(&spec).await.err().expect("refused");
        assert!(matches!(err, OutrigError::Configuration(_)), "{err}");
    }

    /// The same boundary surrounds run and create/init, and ends even on an
    /// engine failure. Inspection/interception/bootstrap must see it ended.
    #[tokio::test]
    async fn container_start_progress_brackets_only_engine_start() {
        use std::os::unix::fs::PermissionsExt;

        const ROOT: &str = "OUTRIG_TEST_START_PROGRESS_ROOT";
        const MODE: &str = "OUTRIG_TEST_START_PROGRESS_MODE";
        const TEST: &str = "outrig_::tests::container_start_progress_brackets_only_engine_start";
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let mode = std::env::var(MODE).unwrap();
            let mut spec =
                LaunchSpec::from_image("test:latest", BTreeMap::new(), root.join("logs"));
            if mode.starts_with("held") {
                spec.network.mode = NetworkMode::Audit;
            }
            let mut events = Vec::new();
            let result = Outrig::launch_with_container_progress(&spec, |progress| {
                let phase = match progress {
                    ContainerStartProgress::Starting => "starting",
                    ContainerStartProgress::Ended => "ended",
                };
                events.push(phase);
                std::fs::write(root.join("phase"), phase).unwrap();
            })
            .await;
            let error = result
                .err()
                .expect("the fake refuses post-start work or the start itself");
            assert_eq!(events, ["starting", "ended"]);
            assert!(
                !root.join("violation").exists(),
                "an engine call ran outside its boundary"
            );
            let calls = std::fs::read_to_string(root.join("calls")).unwrap();
            if mode == "failure" {
                assert_eq!(calls, "run\n");
            } else if mode == "held-empty-resolvers" {
                // Both files are ours: an empty fixture cannot fall back to
                // whatever resolvers the host happens to have.
                assert_eq!(calls, "create\ninit\n");
                let message = error.to_string();
                assert!(message.contains("no DNS resolver"), "{message}");
                for file in ["resolv.conf", "systemd-resolv.conf"] {
                    assert!(
                        message.contains(root.join(file).to_str().unwrap()),
                        "{message}"
                    );
                }
            } else {
                assert!(calls.contains("inspect\n"), "{calls}");
                assert!(
                    calls.starts_with(if mode.starts_with("held") {
                        "create\ninit\n"
                    } else {
                        "run\n"
                    }),
                    "{calls}"
                );
            }
            return;
        }

        const PODMAN: &str = r#"#!/bin/sh
set -eu
root="$OUTRIG_TEST_START_PROGRESS_ROOT"
case "$1" in
  run|create|init) expected=starting ;;
  inspect) expected=ended ;;
  rm|stop|ps) exit 0 ;;
  # Reading the image's entrypoint and id is not engine start work: it
  # happens before `starting`, and only describes the image.
  image)
    [ "$2" = inspect ] || { echo "$1 $2" > "$root/violation"; exit 42; }
    printf '{"Id":"%064d","Entrypoint":null}\n' 0
    exit 0 ;;
  *) echo "$1" > "$root/violation"; exit 42 ;;
esac
printf '%s\n' "$1" >> "$root/calls"
if [ "$(/bin/cat "$root/phase")" != "$expected" ]; then
  echo "$1" > "$root/violation"
  exit 42
fi
case "$1" in
  run|create)
    [ "$OUTRIG_TEST_START_PROGRESS_MODE" != failure ] || exit 42
    printf '%064d\n' 0 ;;
  init) exit 0 ;;
  inspect) exit 42 ;;
esac
"#;
        for mode in ["running", "held", "held-empty-resolvers", "failure"] {
            let root = tempfile::tempdir().unwrap();
            let podman = root.path().join("podman");
            std::fs::write(&podman, PODMAN).unwrap();
            std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
            // Interception checks that these exist before inspecting the PID.
            // The fake inspect fails before either tool can enter a namespace.
            for tool in ["nft", "nsenter"] {
                let path = root.path().join(tool);
                std::fs::write(&path, "#!/bin/sh\nexit 42\n").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            // Use a documentation-only address. No DNS traffic is sent: the
            // fake inspect fails before sockets are opened. Supply the fallback
            // too so neither a DNS-free nor a configured host affects the test.
            let resolvers = if mode == "held-empty-resolvers" {
                "# no nameserver\n"
            } else {
                "nameserver 192.0.2.53\n"
            };
            std::fs::write(root.path().join("resolv.conf"), resolvers).unwrap();
            std::fs::write(root.path().join("systemd-resolv.conf"), "# no fallback\n").unwrap();
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(ROOT, root.path())
                .env(MODE, mode)
                .env(crate::network::HOST_RESOLVERS_TEST_DIR, root.path())
                .env("PATH", root.path())
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// A spec nobody listed anything on allows a label no reference, as the
    /// global config's `[repo] env-allow` does by default.
    #[test]
    fn a_hand_built_spec_lists_no_variable_a_label_may_reference() {
        let from_image = LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir());
        let built = LaunchSpec::build(
            PathBuf::from("Dockerfile"),
            PathBuf::from("."),
            BTreeMap::new(),
            WorkspaceSpec::new("/host", "/workspace"),
            BTreeMap::new(),
            log_dir(),
        );

        assert!(from_image.embedded_mcp_env_allow.is_empty());
        assert!(built.embedded_mcp_env_allow.is_empty());
    }

    #[test]
    fn builder_sets_the_variables_a_label_may_reference() {
        let spec = LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir())
            .with_embedded_mcp_env_allow(["GITHUB_TOKEN", "HTTPS_PROXY"])
            .with_embedded_mcp_env_allow(["GITHUB_TOKEN"]);

        assert_eq!(
            spec.embedded_mcp_env_allow,
            vec!["GITHUB_TOKEN".to_string()],
            "the second call replaces the first"
        );
    }

    fn tools_sidecar() -> SidecarSpec {
        SidecarSpec::from_image("tools", "ghcr.io/example/mcp-tools:1")
            .with_server("fs", vec!["mcp-fs".to_string(), "/workspace".to_string()])
    }

    #[test]
    fn sidecar_spec_builder_sets_fields() {
        let spec = tools_sidecar()
            .with_workspace_access(SidecarWorkspaceAccess::Ro)
            .with_mount(MountSpec::new(
                "/host/cache",
                "/cache",
                MountAccess::ReadWrite,
            ));

        assert_eq!(spec.name, "tools");
        assert_eq!(spec.image, "ghcr.io/example/mcp-tools:1");
        assert_eq!(spec.workspace, SidecarWorkspaceAccess::Ro);
        assert_eq!(spec.view, SidecarView::None);
        assert_eq!(spec.mounts.len(), 1);
        assert_eq!(
            spec.servers["fs"].command().expect("exec server")[0],
            "mcp-fs"
        );
    }

    #[test]
    fn sidecar_spec_builder_hosts_an_entrypoint_server() {
        let spec = SidecarSpec::from_image("fs", "docker.io/mcp/filesystem:latest")
            .with_entrypoint_server("fs", ["/workspace"])
            .with_view(SidecarView::Primary);

        assert_eq!(spec.view, SidecarView::Primary);
        let server = &spec.servers["fs"];
        assert!(server.is_entrypoint());
        assert_eq!(server.command(), None, "the image supplies the command");
        assert_eq!(server.args(), ["/workspace"]);
    }

    #[test]
    fn launch_spec_accumulates_sidecars() {
        let spec = LaunchSpec::from_image("img:latest", BTreeMap::new(), log_dir())
            .with_sidecar(tools_sidecar())
            .with_sidecar(SidecarSpec::from_image("grep", "img-grep:1"));

        let names: Vec<&str> = spec.sidecars.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["tools", "grep"]);
    }

    fn no_existing() -> (BTreeMap<String, ()>, BTreeMap<String, ()>) {
        (BTreeMap::new(), BTreeMap::new())
    }

    /// `validate_sidecar_spec` against an otherwise-empty session, on a host
    /// where `outrig-enter` is present.
    fn validate_alone(spec: &SidecarSpec) -> Result<()> {
        let (clients, sidecars) = no_existing();
        validate_sidecar_spec(spec, &clients, &sidecars, true)
    }

    /// The message the equivalent `[sidecars.<sc>]` block would produce, so
    /// the parity assertions below compare against the config path's own text
    /// rather than a hand-copied literal.
    fn config_error(toml_src: &str) -> String {
        let config: Config = toml::from_str(toml_src).expect("parse config");
        config
            .validate(None)
            .expect_err("config must fail validation")
            .to_string()
    }

    #[test]
    fn validate_accepts_a_plain_spec() {
        validate_alone(&tools_sidecar()).expect("spec is valid");
    }

    #[test]
    fn validate_rejects_bad_sidecar_name() {
        let err = validate_alone(&SidecarSpec::from_image("bad name!", "img:1"))
            .expect_err("space in name must fail");
        assert!(err.to_string().contains("invalid sidecar name"), "{err}");
    }

    #[test]
    fn validate_rejects_empty_image() {
        let err =
            validate_alone(&SidecarSpec::from_image("t", "  ")).expect_err("blank image must fail");
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    #[test]
    fn validate_rejects_empty_server_command() {
        let spec = SidecarSpec::from_image("t", "img:1").with_server("fs", Vec::new());
        let err = validate_alone(&spec).expect_err("empty command must fail");
        assert!(err.to_string().contains("empty command"), "{err}");
    }

    #[test]
    fn validate_rejects_invalid_server_name() {
        let spec =
            SidecarSpec::from_image("t", "img:1").with_server("1bad", vec!["mcp-fs".to_string()]);
        let err = validate_alone(&spec).expect_err("digit-leading server name must fail");
        assert!(err.to_string().contains("invalid mcp server name"), "{err}");
    }

    #[test]
    fn validate_rejects_the_reserved_server_name() {
        let spec = SidecarSpec::from_image("t", "img:1")
            .with_server(crate::RESERVED_SERVER, vec!["mcp-fs".to_string()]);
        let err = validate_alone(&spec).expect_err("the built-in tool namespace is reserved");
        assert!(err.to_string().contains("reserved"), "{err}");
    }

    #[test]
    fn validate_rejects_server_name_collision() {
        let (mut clients, sidecars) = no_existing();
        clients.insert("fs".to_string(), ());
        let err = validate_sidecar_spec(&tools_sidecar(), &clients, &sidecars, true)
            .expect_err("flat namespace collision must fail");
        assert!(err.to_string().contains("already connected"), "{err}");
    }

    #[test]
    fn validate_rejects_running_sidecar_name() {
        let (clients, mut sidecars) = no_existing();
        sidecars.insert("tools".to_string(), ());
        let err = validate_sidecar_spec(&tools_sidecar(), &clients, &sidecars, true)
            .expect_err("duplicate sidecar name must fail");
        assert!(err.to_string().contains("already running"), "{err}");
    }

    fn view_sidecar() -> SidecarSpec {
        SidecarSpec::from_image("fs", "docker.io/mcp/filesystem:latest")
            .with_view(SidecarView::Primary)
            .with_entrypoint_server("fs", ["/"])
    }

    /// [`view_sidecar`] with `cap_drop` entries, spelled as given.
    fn view_sidecar_dropping(entries: &[&str]) -> SidecarSpec {
        view_sidecar().with_security(SecuritySpec {
            capabilities: CapabilitySpec {
                cap_drop: entries.iter().map(|entry| entry.to_string()).collect(),
                ..CapabilitySpec::default()
            },
            ..SecuritySpec::default()
        })
    }

    #[test]
    fn validate_accepts_a_primary_view_entrypoint_spec() {
        validate_alone(&view_sidecar()).expect("spec is valid");
    }

    /// [`config_error`] for the `[sidecars.fs]` block [`view_sidecar`] mirrors,
    /// with `tail` appended -- so each parity test below shows only the key
    /// that makes its case.
    fn view_config_error(tail: &str) -> String {
        config_error(&format!(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
ws = {{ sidecar = "fs" }}
[sidecars.fs]
image = "docker.io/mcp/filesystem:latest"
view = "primary"
{tail}
"#
        ))
    }

    #[test]
    fn validate_rejects_primary_view_with_workspace() {
        let err = validate_alone(&view_sidecar().with_workspace_access(SidecarWorkspaceAccess::Ro))
            .expect_err("view + workspace are mutually exclusive");
        assert_eq!(
            err.to_string(),
            view_config_error(r#"workspace = "ro""#),
            "the two paths must produce the same text from the same code"
        );
    }

    #[test]
    fn validate_rejects_primary_view_with_dropped_caps() {
        let spec = view_sidecar().with_security(SecuritySpec {
            capabilities: CapabilitySpec::new(CapabilityProfile::DropAll),
            ..SecuritySpec::default()
        });
        let err = validate_alone(&spec).expect_err("the view needs SYS_ADMIN / SYS_PTRACE");
        assert_eq!(
            err.to_string(),
            view_config_error("[sidecars.fs.security]\ncapability-profile = \"drop-all\""),
            "the two paths must produce the same text from the same code"
        );
    }

    /// A hand-built spec skips the config path's normalizer, and podman reads
    /// `cap_sys_chroot` and `CAP_SYS_CHROOT` as the one capability -- so the
    /// check has to, or the spelling decides whether the refusal happens.
    #[test]
    fn validate_rejects_primary_view_dropping_a_launcher_capability() {
        for entry in [
            "SYS_CHROOT",
            "sys_chroot",
            "CAP_SYS_CHROOT",
            "cap_sys_chroot",
        ] {
            let err = validate_alone(&view_sidecar_dropping(&[entry]))
                .expect_err("setns(CLONE_NEWNS) needs SYS_CHROOT");
            assert!(
                matches!(
                    err,
                    OutrigError::ConfigValidation(
                        crate::config::ConfigValidationError::SidecarViewCapDrop { .. }
                    )
                ),
                "cap_drop = [{entry:?}]: got {err:?}"
            );
            assert_eq!(
                err.to_string(),
                view_config_error("[sidecars.fs.security]\ncap-drop = [\"SYS_CHROOT\"]"),
                "cap_drop = [{entry:?}]: the two paths must produce the same text from the same code"
            );
        }
    }

    #[test]
    fn validate_rejects_primary_view_without_no_new_privileges() {
        let spec = view_sidecar().with_security(SecuritySpec {
            no_new_privileges: false,
            ..SecuritySpec::default()
        });
        let err = validate_alone(&spec).expect_err("the launcher sets no_new_privs regardless");
        assert_eq!(
            err.to_string(),
            view_config_error("[sidecars.fs.security]\nno-new-privileges = false"),
            "the two paths must produce the same text from the same code"
        );
    }

    #[test]
    fn validate_accepts_primary_view_dropping_what_the_launcher_does_not_need() {
        validate_alone(&view_sidecar_dropping(&["MKNOD"]))
            .expect("an unrelated drop is the sidecar's to make");
    }

    #[test]
    fn validate_rejects_entrypoint_host_with_a_second_server() {
        let spec = SidecarSpec::from_image("fs", "img:1")
            .with_entrypoint_server("fs", ["/"])
            .with_server("extra", vec!["mcp-extra".to_string()]);
        let err = validate_alone(&spec).expect_err("an entrypoint host serves exactly one");
        assert!(
            err.to_string().contains(
                "the container process is the server, so an entrypoint host serves \
                           exactly one"
            ),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_primary_view_over_an_exec_server() {
        let spec = SidecarSpec::from_image("fs", "img:1")
            .with_view(SidecarView::Primary)
            .with_server("fs", vec!["mcp-fs".to_string()]);
        let err = validate_alone(&spec).expect_err("the view is entrypoint-stdio only");
        assert!(
            err.to_string().contains("it is entrypoint-stdio only"),
            "{err}"
        );
    }

    /// A hand-built sidecar server gets the range a config entry does: a `0`
    /// would fail every call the moment the sidecar was up.
    #[test]
    fn validate_rejects_an_out_of_range_call_timeout() {
        for secs in [0, 3601] {
            let spec = SidecarSpec::from_image("tools", "img:1").with_server_spec(
                "lint",
                SidecarServerSpec::exec(["mcp-lint"]).with_call_timeout_secs(secs),
            );
            let err = validate_alone(&spec).expect_err("out of range");
            assert!(
                err.to_string().contains("call-timeout-secs"),
                "{secs}: {err}"
            );
        }
        let spec = SidecarSpec::from_image("tools", "img:1").with_server_spec(
            "lint",
            SidecarServerSpec::exec(["mcp-lint"]).with_call_timeout_secs(3600),
        );
        validate_alone(&spec).expect("the ceiling itself is in range");
    }

    /// A build that embeds no launcher -- no musl build, and no static
    /// fallback either -- has to fail a `view = "primary"` spec before any
    /// container exists, naming the artifact rather than surfacing an opaque
    /// podman error.
    #[test]
    fn validate_rejects_primary_view_without_the_helper() {
        let (clients, sidecars) = no_existing();
        let err = validate_sidecar_spec(&view_sidecar(), &clients, &sidecars, false)
            .expect_err("no launcher, no view");
        let msg = err.to_string();
        assert!(msg.contains("filesystem-view helper"), "{msg}");
        assert!(msg.contains("unknown-linux-musl"), "{msg}");
    }

    /// The helper check runs after the placement rules, so a spec that is
    /// wrong on its own terms says so rather than blaming the toolchain.
    #[test]
    fn placement_errors_outrank_a_missing_helper() {
        let (clients, sidecars) = no_existing();
        let spec = view_sidecar().with_workspace_access(SidecarWorkspaceAccess::Ro);
        let err = validate_sidecar_spec(&spec, &clients, &sidecars, false)
            .expect_err("spec is invalid either way");
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
    }

    /// Translate the `[images.primary]` block of `toml_src` the way
    /// `from_config` does, minus the async image resolution -- so sidecar
    /// images stay their unresolved config refs.
    fn launch_parts(toml_src: &str) -> (BTreeMap<String, McpServerSpec>, Vec<SidecarSpec>) {
        let config: Config = toml::from_str(toml_src).expect("parse config");
        let cfg = config.images.get("primary").expect("primary image-config");
        plan_to_launch_parts(&sidecar::plan_from_config(&config, cfg), Path::new("/repo"))
    }

    #[test]
    fn from_config_keeps_primary_servers_in_mcp() {
        let (mcp, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
fs = { command = ["mcp-fs", "/workspace"] }
shell = ["bash", "-lc", "sh"]
"#,
        );

        let names: Vec<&str> = mcp.keys().map(|k| k.as_str()).collect();
        assert_eq!(names, ["fs", "shell"]);
        assert!(sidecars.is_empty(), "no placement -> no sidecars");
    }

    /// Each server's own `call-timeout-secs` survives the lowering into
    /// whichever spec carries it -- the primary map, a named sidecar's exec
    /// server, an anonymous exec sidecar, an entrypoint host. The rebuilt
    /// `SidecarServerSpec`s are the place it could silently drop.
    #[test]
    fn from_config_carries_each_servers_call_timeout() {
        let (mcp, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
fs    = { command = ["mcp-fs"], call-timeout-secs = 30 }
lint  = { command = ["mcp-lint"], sidecar = "tools", call-timeout-secs = 60 }
plain = { command = ["mcp-plain"], sidecar = "tools" }
anon  = { command = ["mcp-anon"], image = "anon-img", call-timeout-secs = 90 }
gh    = { image = "gh-mcp", call-timeout-secs = 120 }
[sidecars.tools]
image = "mcp-tools"
"#,
        );

        assert_eq!(mcp["fs"].call_timeout_secs(), Some(30));
        let server = |name: &str| {
            sidecars
                .iter()
                .find_map(|sc| sc.servers.get(name))
                .unwrap_or_else(|| panic!("{name} lowers into some sidecar: {sidecars:?}"))
        };
        assert_eq!(server("lint").call_timeout_secs(), Some(60));
        assert_eq!(server("plain").call_timeout_secs(), None);
        assert_eq!(server("anon").call_timeout_secs(), Some(90));
        assert!(server("gh").is_entrypoint());
        assert_eq!(server("gh").call_timeout_secs(), Some(120));
    }

    #[test]
    fn from_config_translates_named_sidecar() {
        let (mcp, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
fs = { command = ["mcp-fs"] }
lint = { command = ["mcp-lint", "--stdio"], sidecar = "tools", env = { LINT = "1" } }
[sidecars.tools]
image = "mcp-tools"
workspace = "ro"
[[sidecars.tools.mounts]]
host-path = "cache"
container-path = "/cache"
access = "read-write"
[sidecars.tools.security]
capability-profile = "no-net-raw"
"#,
        );

        let primary: Vec<&str> = mcp.keys().map(|k| k.as_str()).collect();
        assert_eq!(primary, ["fs"], "placed server left the primary map");

        assert_eq!(sidecars.len(), 1);
        let tools = &sidecars[0];
        assert!(
            tools.network.is_none(),
            "TOML sidecars inherit the session policy"
        );
        assert_eq!(tools.name, "tools");
        assert_eq!(
            tools.image, "mcp-tools",
            "image ref stays unresolved for the caller"
        );
        assert_eq!(tools.workspace, SidecarWorkspaceAccess::Ro);
        assert_eq!(tools.mounts.len(), 1);
        assert_eq!(tools.mounts[0].host, PathBuf::from("/repo/cache"));
        assert_eq!(
            tools.security.capabilities.profile,
            CapabilityProfile::NoNetRaw
        );
        let lint = &tools.servers["lint"];
        assert_eq!(
            lint.command(),
            Some(&["mcp-lint".into(), "--stdio".into()][..])
        );
        assert!(lint.env().contains_key("LINT"));
    }

    #[test]
    fn from_config_translates_anonymous_exec_sidecar() {
        let (mcp, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
grep = { command = ["mcp-grep"], image = "ghcr.io/example/mcp-grep:1" }
"#,
        );

        assert!(mcp.is_empty(), "anonymous server is sidecar-placed");
        assert_eq!(sidecars.len(), 1);
        assert_eq!(sidecars[0].name, "grep");
        assert_eq!(sidecars[0].image, "ghcr.io/example/mcp-grep:1");
        assert_eq!(
            sidecars[0].servers["grep"].command(),
            Some(&["mcp-grep".into()][..])
        );
    }

    #[test]
    fn from_config_skips_manual_sidecars() {
        let (mcp, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
lint = { command = ["mcp-lint"], sidecar = "tools" }
[sidecars.tools]
image = "mcp-tools"
start = "manual"
"#,
        );

        assert!(
            mcp.is_empty(),
            "manual sidecar's server is not primary-hosted"
        );
        assert!(
            sidecars.is_empty(),
            "manual sidecar is not started at launch"
        );
    }

    #[test]
    fn from_config_lowers_inline_entrypoint_stdio() {
        let (mcp, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
fetch = { image = "ghcr.io/example/mcp-fetch:2", args = ["/workspace"], env = { TOKEN = "abc" } }
"#,
        );

        assert!(mcp.is_empty(), "entrypoint server is sidecar-placed");
        assert_eq!(sidecars.len(), 1);
        let fetch = &sidecars[0];
        assert_eq!(
            fetch.name, "fetch",
            "anonymous sidecar takes its server's name"
        );
        assert_eq!(fetch.image, "ghcr.io/example/mcp-fetch:2");
        assert_eq!(fetch.view, SidecarView::None);

        let server = &fetch.servers["fetch"];
        assert!(
            server.is_entrypoint(),
            "no command -> the ENTRYPOINT is the server"
        );
        assert_eq!(server.command(), None);
        assert_eq!(server.args(), ["/workspace"]);
        assert!(server.env().contains_key("TOKEN"));
    }

    /// `args` on the `[sidecars.<sc>]` block reaches the spec just as an
    /// entry's own does -- `entrypoint_args` picks between them at the
    /// lowering boundary, so the spec carries one unambiguous slot.
    #[test]
    fn from_config_lowers_block_args_for_named_entrypoint_host() {
        let (_, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
ws = { sidecar = "served" }
[sidecars.served]
image = "entry:1"
workspace = "ro"
args = ["/workspace"]
"#,
        );

        let served = &sidecars[0];
        assert_eq!(served.workspace, SidecarWorkspaceAccess::Ro);
        assert_eq!(served.servers["ws"].args(), ["/workspace"]);
    }

    /// A config-declared entrypoint sidecar and the hand-built spec a library
    /// caller would write for it lower to the same thing, which is what makes
    /// the two paths produce the same containers, argv, and labels downstream:
    /// everything after this point -- `sidecar_container_name`, the label map,
    /// `entrypoint_create_args` -- reads only these fields.
    #[test]
    fn config_and_hand_built_entrypoint_specs_agree() {
        let (_, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
ws = { sidecar = "served" }
[sidecars.served]
image = "entry:1"
workspace = "ro"
args = ["/workspace"]
"#,
        );
        let lowered = &sidecars[0];
        let hand_built = SidecarSpec::from_image("served", "entry:1")
            .with_workspace_access(SidecarWorkspaceAccess::Ro)
            .with_entrypoint_server("ws", ["/workspace"]);

        assert_eq!(lowered.name, hand_built.name);
        assert_eq!(lowered.image, hand_built.image);
        assert_eq!(lowered.workspace, hand_built.workspace);
        assert_eq!(lowered.view, hand_built.view);
        assert_eq!(lowered.mounts.len(), hand_built.mounts.len());
        assert_eq!(
            lowered.servers.keys().collect::<Vec<_>>(),
            hand_built.servers.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            lowered.servers["ws"].args(),
            hand_built.servers["ws"].args()
        );
        assert_eq!(
            lowered.servers["ws"].command(),
            hand_built.servers["ws"].command()
        );
    }

    #[test]
    fn from_config_lowers_primary_view() {
        let (_, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
fs = { image = "docker.io/mcp/filesystem:latest", view = "primary", args = ["/"] }
"#,
        );

        assert_eq!(sidecars[0].view, SidecarView::Primary);
        assert_eq!(sidecars[0].servers["fs"].args(), ["/"]);
    }

    #[test]
    fn from_config_partitions_mixed_placements() {
        let (mcp, sidecars) = launch_parts(
            r#"
[images.primary]
image-name = "primary:latest"
[images.primary.mcp]
fs = { command = ["mcp-fs"] }
lint = { command = ["mcp-lint"], sidecar = "tools" }
grep = { command = ["mcp-grep"], image = "grep:1" }
slow = { command = ["mcp-slow"], sidecar = "later" }
[sidecars.tools]
image = "mcp-tools"
[sidecars.later]
image = "mcp-later"
start = "manual"
"#,
        );

        let primary: Vec<&str> = mcp.keys().map(|k| k.as_str()).collect();
        assert_eq!(primary, ["fs"], "only the unplaced server stays primary");
        let names: Vec<&str> = sidecars.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["grep", "tools"],
            "manual `later` dropped; BTreeMap name order"
        );
    }
}
