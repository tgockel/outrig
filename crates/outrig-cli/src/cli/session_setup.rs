//! Shared bootstrap for `outrig run` and (future) `outrig mcp`. Lifts the
//! sequence of "load + merge config -> resolve container -> ensure image ->
//! start + bootstrap container -> session row + log dir" out of [`run`]
//! so both subcommands hit the same code path.
//!
//! Three pieces:
//!
//! - [`setup`] -- everything from config-load through "container started +
//!   bootstrapped + session row + log dir created", returning a populated
//!   [`SessionSetup`]. Stops *before* MCP children connect.
//! - [`connect_mcp_clients`] -- reads any image-embedded MCP
//!   config, applies repo-config overrides, and spawns one [`McpClient`] per
//!   merged backing MCP in `BTreeMap` (key-sorted, deterministic) iteration
//!   order. Adapter construction stays in the caller because only the REPL
//!   path consumes adapters.
//! - [`teardown`] -- mirror of the cleanup tail: graceful MCP shutdowns
//!   (drop adapters first so [`Arc::try_unwrap`] succeeds), then stop the
//!   container, then finalize the session row. Errors are logged and never
//!   override the caller's outcome.
//!
//! The MCP children are `podman exec` processes whose stdio rides through
//! the container; tearing the container down before shutting them down
//! races their pipes, so the order in [`teardown`] is load-bearing.
//!
//! [`run`]: crate::cli::run

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use crate::cli::eprint_best_effort;
use crate::builtin_image;
use crate::cli::env_arg::CliEnvEntries;
use crate::cli::run_new_only_keys;
use crate::cli::signals::{self, Signals};
use crate::cli::volume_arg::CliVolume;
use crate::cli::watcher::{LABEL_INSTANCE, SessionWatcher, SidecarRef};
use crate::error::{CliError, OutrigError, Result};
use crate::llm;
use crate::paths::{
    PinnedMount, RepoConfig, default_session_root, pin_default_workspace,
    pin_repo_declared_mounts, pinned_mounts_for_sidecar, warn_if_global_config_is_hard_linked,
    recheck_pinned_mounts, refuse_mount_field_separators, refuse_workspace_field_separator,
    repo_config_path,
};
use crate::session::{self, Session, SessionId, SessionLock, SessionStore};
use outrig::config::{
    Config, ImageConfig, McpServerSpec, MountConfig, NetworkMode, SidecarOnFailure, SidecarStart,
    SidecarView,
};
use outrig::container::{
    Container, ContainerCreateOptions, ContainerLaunchSpec, ContainerMount, ContainerWorkspace,
    LABEL_SESSION, LABEL_SIDECAR, PrimaryView, embedded, enter,
    sidecar::{self, Placement, SessionMcpPlan, SidecarPlan},
};
use outrig::error::IoPathExt;
use outrig::image::{self, BuildOutput, ImageBuildOutcome, ImageTag};
use outrig::network::NetworkInterceptor;
use outrig::{McpClient, Transcript};

pub(crate) const STOP_GRACE: Duration = Duration::from_secs(2);

/// Where a command that has a writer of its own wants its progress lines: each
/// is handed over, without its line ending.
pub(crate) type Say = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) struct ProgressSpan {
    started: Instant,
    say: Option<Say>,
    label: String,
    heartbeat: Option<ContainerHeartbeat>,
}

impl ProgressSpan {
    pub(crate) fn start(label: impl Into<String>) -> Self {
        Self::begin(None, label.into())
    }

    /// [`ProgressSpan::start`], with the lines handed to `say` and not written
    /// to stderr here, for a caller whose task must not wait on stderr.
    pub(crate) fn start_saying(say: &Say, label: impl Into<String>) -> Self {
        Self::begin(Some(say.clone()), label.into())
    }

    fn begin(say: Option<Say>, label: String) -> Self {
        let span = Self {
            started: Instant::now(),
            say,
            label,
            heartbeat: None,
        };
        span.line(format_args!("[outrig] {}", span.label));
        span
    }

    /// Opt in only around container creation/start, not image builds or other
    /// setup steps. Start the clock here: the outer span may include preparation.
    /// Inherited keep-id mappings can require layer copies too.
    pub(crate) fn with_container_heartbeat(mut self) -> Self {
        self.heartbeat = Some(ContainerHeartbeat::start(
            Instant::now(),
            self.say.clone(),
            self.label.clone(),
        ));
        self
    }

    /// Stop before bootstrap or network setup, even if the ready line comes
    /// later. Dropping the span on failure/cancellation also stops reporting.
    pub(crate) fn stop_heartbeat(&mut self) {
        self.heartbeat.take();
    }

    pub(crate) fn done(mut self, message: impl AsRef<str>) {
        self.stop_heartbeat();
        self.line(format_args!(
            "[outrig] {} ({})",
            message.as_ref(),
            format_elapsed(self.started.elapsed())
        ));
    }

    fn line(&self, line: std::fmt::Arguments<'_>) {
        match &self.say {
            Some(say) => say(&line.to_string()),
            None => eprint_best_effort(format_args!("{line}\n")),
        }
    }
}

// This is a notification interval, never a deadline for the podman operation.
const CONTAINER_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

struct ContainerHeartbeat {
    task: tokio::task::JoinHandle<()>,
    active: Arc<std::sync::Mutex<bool>>,
}

impl ContainerHeartbeat {
    fn start(started: Instant, say: Option<Say>, label: String) -> Self {
        let active = Arc::new(std::sync::Mutex::new(true));
        let reporting = active.clone();
        let task = tokio::spawn(async move {
            let mut ticks = tokio::time::interval_at(
                started + CONTAINER_HEARTBEAT_INTERVAL,
                CONTAINER_HEARTBEAT_INTERVAL,
            );
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut explain = true;
            loop {
                ticks.tick().await;
                // Serialize emission with Drop: abort alone could leave a tick
                // already running on another worker writing after the ready line.
                let active = reporting.lock().unwrap_or_else(|e| e.into_inner());
                if !*active {
                    return;
                }
                let line = |text: String| match &say {
                    Some(say) => say(&text),
                    None => eprint_best_effort(format_args!("{text}\n")),
                };
                if explain {
                    line(format!(
                        "[outrig] {label}: on a rootless host, the first run of an image may be \
                         copying its layers for --userns=keep-id or an inherited mapping. \
                         This can take minutes; interrupting starts the copy over. \
                         The copy is cached for later runs."
                    ));
                    explain = false;
                }
                line(format!(
                    "[outrig] still {label} ({} elapsed)",
                    format_elapsed(started.elapsed())
                ));
            }
        });
        Self { task, active }
    }
}

impl Drop for ContainerHeartbeat {
    fn drop(&mut self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.task.abort();
    }
}

pub(crate) fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

fn format_elapsed(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        return format!("{millis}ms");
    }
    let secs = duration.as_secs();
    if secs < 60 {
        return format!("{:.1}s", duration.as_secs_f64());
    }
    format!("{}m{:02}s", secs / 60, secs % 60)
}

/// The parenthetical an `image ready` line carries: how the image came to
/// exist. One function so the primary's and a sidecar's lines cannot drift.
fn cache_status(raw_local_image: bool, outcome: &ImageBuildOutcome) -> &'static str {
    if raw_local_image {
        "local image"
    } else if outcome.cache_hit {
        "cache hit"
    } else {
        "built"
    }
}

/// Inputs to [`setup`]. Borrowed to keep the call site cheap; the lifetime
/// is the caller's stack frame.
pub struct SessionSetupArgs<'a> {
    pub repo: &'a RepoConfig,
    /// The global config, `None` when there is no default location for one.
    pub global_cfg_path: Option<&'a Path>,
    pub session_root_flag: Option<&'a Path>,
    pub image_flag: Option<&'a str>,
    /// Existing session id or podman container name to attach to instead of
    /// starting a fresh container. Used by `outrig mcp --attach`.
    pub attach_target: Option<&'a str>,
    /// Raw `--agent` flag. Read only when `llm_session = true`; ignored
    /// otherwise (and `outrig mcp` always passes `None`).
    pub agent_flag: Option<&'a str>,
    /// Raw `--model` flag. Read only when `llm_session = true`; ignored
    /// otherwise (and `outrig mcp` always passes `None`).
    pub model_override: Option<&'a str>,
    /// `true` for `outrig run`, the one command that drives an LLM loop:
    /// [`setup`] resolves the model wiring from
    /// `agent_flag.or(cfg.default_agent)` and lets `agent.image` participate
    /// in the container fallback. Naming no agent is fine -- the session then
    /// runs with no preamble and [`Session::agent_name`] stays `None` -- but
    /// a model must still resolve from `--model` or `default-model`.
    /// `false` for `outrig mcp`: no LLM at all -- `llm::resolve_agent` is
    /// not called, `cfg.default_agent` is not consulted, and the container
    /// cascade is `image_flag -> default_image` only.
    pub llm_session: bool,
    pub explicit_session_dir: Option<&'a Path>,
    pub network_mode_override: Option<NetworkMode>,
    /// Extra `--volume HOST:CONTAINER[:ro|rw]` mounts appended to the
    /// container's workspace mounts. Rejected with `--attach`.
    pub volumes: &'a [CliVolume],
    /// Start `start = "auto"` sidecars declared by the image config. `true`
    /// for `outrig run` and `outrig mcp` serving; `false` for
    /// `outrig mcp show-merged`, which plans placement (including sidecar
    /// label merges) without launching sidecar containers.
    pub start_sidecars: bool,
    /// CLI `--env` overlay entries. Setup rejects a `SERVER:` prefix the
    /// merged plan does not declare, and resolves the overlay only for
    /// entrypoint-stdio sidecars, whose env must be resolved at container
    /// create time (`podman start` carries no `--env`); exec-stdio servers
    /// keep resolving at connect time in [`connect_mcp_clients`].
    pub cli_env: &'a CliEnvEntries,
    pub verbose: u8,
}

/// Every container the session owns, sidecars keyed by config name.
/// `sidecars` is declared before `primary` so field-order `Drop` reaps
/// sidecars first, mirroring orderly teardown.
pub struct SessionContainers {
    /// Containers the session still owns for cleanup only.
    ///
    /// A sidecar that failed to attach *and* failed to stop is still running,
    /// so the handle must be kept -- but it is no longer part of the session:
    /// [`container_for`](Self::container_for) does not look here, so nothing
    /// starts an MCP server in a container the session has warned it is
    /// skipping. In filter mode that is the difference between a skipped
    /// sidecar and one serving MCP with no interception on it.
    pub abandoned: Vec<Container>,
    pub sidecars: BTreeMap<String, Container>,
    /// Random per session, and half of every sidecar's `org.outrig.instance`
    /// value: the label reads `<salt>-<config name>`, which is unique across
    /// every container on the machine because the salt is and unique within
    /// the session because the config name is.
    ///
    /// A salt plus a derivation rather than a stored nonce per container, so
    /// there is no second map to be populated deep in the start path and kept
    /// in step with `sidecars`.
    pub instance_salt: String,
    pub primary: Container,
}

impl SessionContainers {
    /// The container hosting `placement`, or `None` for a sidecar that was
    /// skipped (warn'd, manual, or reaped).
    pub fn container_for(&self, placement: &Placement) -> Option<&Container> {
        match placement {
            Placement::Primary => Some(&self.primary),
            Placement::Sidecar(name) => self.sidecars.get(name),
            // `Placement` is `#[non_exhaustive]`, so this build may not know
            // how to host a placement a newer library planned. That is not
            // the same as the skipped sidecar the `None` above means, and the
            // caller drops the server either way -- so log rather than let it
            // vanish.
            other => {
                tracing::warn!(
                    target: "outrig::cli::session",
                    "no container for placement {}: unsupported by this build",
                    other.description()
                );
                None
            }
        }
    }

    /// Started sidecar container names, the shape the session store records.
    pub fn sidecar_names(&self) -> Vec<String> {
        self.sidecars
            .values()
            .map(|container| container.name().to_string())
            .collect()
    }

    /// One started sidecar as the watcher wants it: the container name beside
    /// the selector its reap filters on. `None` for a sidecar this session did
    /// not start (warn'd, manual, or reaped).
    pub fn sidecar_ref(&self, config_name: &str) -> Option<SidecarRef> {
        let container = self.sidecars.get(config_name)?;
        Some(SidecarRef::new(
            container.name().to_string(),
            instance_label_value(&self.instance_salt, config_name),
        ))
    }

    /// Every started sidecar, in the same shape.
    pub fn sidecar_refs(&self) -> Vec<SidecarRef> {
        self.sidecars
            .keys()
            .filter_map(|config_name| self.sidecar_ref(config_name))
            .collect()
    }
}

/// The mutable session state that lives from setup to [`teardown`] and
/// that `/sidecar add` grows mid-session. Assembled by each command after
/// destructuring [`SessionSetup`] (`mcp_arcs` starts empty and fills as
/// clients connect). Field order mirrors teardown order (watcher disarm ->
/// MCP shutdown -> interceptor -> containers) so an implicit `Drop` on an
/// abort path stays orderly.
pub struct SessionRuntime {
    pub watcher: Option<SessionWatcher>,
    pub mcp_arcs: Vec<Arc<McpClient>>,
    pub network: Option<NetworkInterceptor>,
    pub containers: SessionContainers,
    /// This launch's claim on the record as a live session, from
    /// [`SessionStore::create`]. Out of teardown order deliberately:
    /// [`teardown`] takes it out before the stops and drops it only after the
    /// record is finalized, so nothing can remove the record while the
    /// session is being torn down (#366). `None` when the claim could not be
    /// taken -- see [`session::claim_owner`].
    pub session_lock: Option<SessionLock>,
}

impl SessionRuntime {
    /// Assemble a runtime from freshly set-up session pieces; `mcp_arcs`
    /// starts empty and fills as clients connect.
    pub fn new(
        watcher: Option<SessionWatcher>,
        network: Option<NetworkInterceptor>,
        containers: SessionContainers,
        session_lock: Option<SessionLock>,
    ) -> Self {
        Self {
            watcher,
            mcp_arcs: Vec::new(),
            network,
            containers,
            session_lock,
        }
    }
}

/// Output of [`setup`]: every long-lived value the post-setup pipeline
/// needs (REPL build, MCP children, teardown). The containers are already
/// started + bootstrapped; the session row is already on disk.
pub struct SessionSetup {
    pub cfg: Config,
    /// Config files captured at load time for the startup banner.
    pub(crate) config_banner: String,
    pub image_cfg_name: String,
    pub image_tag: ImageTag,
    pub containers: SessionContainers,
    pub sid: SessionId,
    pub session: Session,
    pub log_dir: PathBuf,
    pub store: SessionStore,
    /// The repo the session runs against; mid-session sidecar starts resolve
    /// mount paths without a declaring file against it.
    pub repo_root: PathBuf,
    /// What the guards pinned, kept past setup for `/sidecar add`: a sidecar
    /// started mid-session binds its own entries minutes after the primary's
    /// were checked, and looks at them again then (#732). `pub(crate)` because
    /// [`PinnedMount`] is the CLI's own and nothing outside assembles a
    /// [`SessionSetup`].
    pub(crate) pinned_mounts: Vec<PinnedMount>,
    pub attached: bool,
    /// The session fell through to outrig's built-in default image-config.
    /// Drives the banner's `(built-in default)` marker and, for `outrig run`,
    /// whether the `outrig__*` self-documentation tools are offered.
    pub used_builtin_default: bool,
    pub network: Option<NetworkInterceptor>,
    /// Full placement plan (config + label merges), including servers in
    /// skipped sidecars. `show-merged` renders from this;
    /// [`connect_mcp_clients`] connects the subset whose container runs.
    pub mcp_plan: SessionMcpPlan,
    /// Present only when sidecars started; orderly teardown disarms it
    /// before stopping containers.
    pub watcher: Option<SessionWatcher>,
    /// Installed before the record was written, so no signal since has been
    /// at its default disposition. The command races its own slow steps
    /// against these, as setup did.
    pub signals: Signals,
    /// The claim that says this session is live, taken as the record was
    /// written. The command hands it to [`SessionRuntime::new`], which hands
    /// it to [`teardown`]; dropping it early would expose the record to
    /// `clean` and `discard` while the session still runs (#366).
    pub session_lock: Option<SessionLock>,
}

#[derive(Debug)]
struct AttachResolution {
    container_name: String,
    image_cfg_name: String,
}

/// Run the shared bootstrap. Returns once the container is up, the runtime
/// user is bootstrapped, and the session directory + log dir exist.
pub async fn setup(args: SessionSetupArgs<'_>) -> Result<SessionSetup> {
    let repo_root = args.repo.root.clone();
    let span = ProgressSpan::start("loading config");
    let mut cfg = if args.llm_session {
        args.repo
            .load_for_run(args.global_cfg_path, args.agent_flag, args.model_override)?
    } else {
        args.repo.load(args.global_cfg_path)?
    };
    cfg.refuse_resources("outrig run, run-legacy and mcp (including --attach)")?;
    let config_banner = super::startup_banner::config_row(args.repo, args.global_cfg_path)?;
    // Named before anything runs, so a config picked up from somewhere
    // unexpected is on screen before it mounts or starts anything. A
    // `--config` file was checked to exist when it was resolved.
    let own_config = repo_config_path(&repo_root).is_file();
    if own_config || args.repo.file.is_some() {
        span.done(format!("config loaded: {}", args.repo.config_path().display()));
    } else {
        span.done("config loaded");
    }

    let session_root =
        session::resolve_session_root(args.session_root_flag, &cfg, &default_session_root());
    let store = SessionStore::new(session_root.clone());
    let attach = match args.attach_target {
        Some(target) if args.llm_session => {
            return Err(OutrigError::Configuration(format!(
                "--attach {target:?} is only supported by `outrig mcp`"
            ))
            .into());
        }
        Some(target) => Some(resolve_attach_target(target, args.image_flag, &store)?),
        None => None,
    };
    // A workspace no config declared is outrig's pick, and outrig never picks
    // the home directory or one above it, nor one that contains the global
    // config. An attached session mounts nothing.
    let mut pinned_mounts = Vec::new();
    if attach.is_none() {
        // The guards below compare pathnames, which a hard link to the global
        // config inside the workspace slips past (#622).
        warn_if_global_config_is_hard_linked(args.global_cfg_path);
        // Spelled without the default `.` it joins to the root.
        let workspace: PathBuf = cfg
            .workspace
            .resolved_host_path(&repo_root)
            .components()
            .collect();
        let declared = cfg.workspace.declared_host_path().is_some();
        // The guards judge the canonical path, and that path is what gets
        // mounted: Podman would resolve the spelled one again at start, after
        // image work that can take minutes (#621).
        let pinned_default = if declared {
            None
        } else {
            Some(pin_default_workspace(
                &workspace,
                &repo_root,
                args.global_cfg_path,
            )?)
        };
        // A `:` in a path *as written* is a config error, refused when the
        // config was read. These two ask the other question, which only a
        // launch that mounts can answer: whether what a clean path resolves
        // through carries one. Attaching is excluded above -- it borrows a
        // container and serializes no `-v` -- so a session started from a
        // directory with a `:` in its name can still be attached to (#365).
        refuse_workspace_field_separator(
            pinned_default.as_ref().map_or(&workspace, |p| p.host()),
            &cfg.workspace,
            &repo_root,
        )?;
        refuse_mount_field_separators(&cfg, &repo_root)?;
        // `run` and `mcp` start no bindings.
        pinned_mounts =
            pin_repo_declared_mounts(&mut cfg, &repo_root, args.global_cfg_path, false)?;
        if let Some(pinned) = pinned_default {
            cfg.workspace.set_host_path(pinned.host());
            pinned_mounts.push(pinned);
        }
        // No config of its own at the root, and no declared host path, means
        // the working directory by default, whether or not `--config`
        // supplied the settings.
        if declared || own_config {
            eprint_best_effort(format_args!("[outrig] workspace: {}\n", workspace.display()));
        } else {
            eprint_best_effort(format_args!(
                "[outrig] no repo config found; using current directory as workspace ({})\n",
                workspace.display()
            ));
        }
    }
    if !cfg.mcp.is_empty() {
        eprint_best_effort(format_args!(
            "[outrig] top-level [mcp] is ignored by outrig run and outrig mcp\n"
        ));
    }
    let network_mode = args.network_mode_override.unwrap_or(cfg.network.mode());
    if attach.is_some() && matches!(network_mode, NetworkMode::Audit | NetworkMode::Filter) {
        return Err(OutrigError::Configuration(
            "`--network audit` and `--network filter` cannot be used with \
             `outrig mcp --attach`; start a fresh session to install network monitoring"
                .to_string(),
        )
        .into());
    }
    if network_mode == NetworkMode::Filter && !cfg.network.has_policy_entries() {
        return Err(OutrigError::Configuration(
            "network filter mode requires at least one global [network] allow or deny entry"
                .to_string(),
        )
        .into());
    }

    // Extra `--volume` mounts append to the workspace mounts and are validated
    // with the same rules as config `[workspace.mounts]`. A borrowed container
    // (`--attach`) has fixed mounts, so reject `--volume` there.
    if !args.volumes.is_empty() {
        if attach.is_some() {
            return Err(OutrigError::Configuration(
                "--volume cannot be combined with --attach; a borrowed container's \
                 mounts are fixed when it is created"
                    .to_string(),
            )
            .into());
        }
        // Against the working directory, not `repo_root`: the flag was typed
        // at a shell, which reads a relative path from where it was typed,
        // and a `--volume` is declared in no config file (#367). Resolved
        // before validation so the existence check and any diagnostic speak
        // of the directory the user meant.
        let cwd = crate::paths::current_dir()?;
        for vol in args.volumes {
            cfg.workspace.mounts.push(vol.to_mount(&cwd));
        }
        cfg.validate_workspace_mounts(Some(&repo_root))?;
    }

    // Model wiring is resolved before any container work so the failure mode
    // is identical for `outrig run` regardless of which container would have
    // been picked. Naming no agent is not a failure: the resolution just runs
    // against an empty agent, and only a missing *model* stops it. `outrig
    // mcp` opts out via `llm_session = false` -- it has no LLM at all, so
    // `agent_flag` and `cfg.default_agent` are not consulted.
    let span = ProgressSpan::start("resolving agent and container");
    let (session_agent_name, agent_image) = if attach.is_some() {
        (None, None)
    } else if args.llm_session {
        let resolved = llm::resolve_agent_with_overrides(
            &cfg,
            args.agent_flag.or(cfg.default_agent.as_deref()),
            args.model_override,
        )?;
        // Keys only `run-new` reads; delete with `run_new_only_keys` once `run`
        // is retargeted at the Python loop.
        let models = resolved.candidates.iter().map(|c| c.model_name.as_str());
        for line in run_new_only_keys::warnings(
            &cfg,
            resolved.agent_name.as_deref(),
            resolved.alias_name.as_deref(),
            models,
        ) {
            eprintln!("{line}");
        }
        (resolved.agent_name.clone(), resolved.image.clone())
    } else {
        (None, None)
    };

    // Injection is lazy throughout: a repo that names its own image pays none
    // of it, and the notes only exist on the paths that can act on them.
    let mut used_builtin_default = false;
    let mut fall_back_to_builtin = |cfg: &mut Config, announce: bool| {
        let injection = builtin_image::inject(cfg);
        used_builtin_default = injection.applied;
        if injection.applied && announce {
            eprint_best_effort(format_args!(
                "[outrig] no --image, agent image, or default-image configured; \
                 using outrig's built-in default\n"
            ));
        }
        for note in &injection.notes {
            eprint_best_effort(format_args!("[outrig] {note}\n"));
        }
        injection.resolved
    };

    let (image_cfg_name, allow_raw_image) = match &attach {
        Some(attach) => (attach.image_cfg_name.clone(), true),
        None => match args.image_flag {
            // An explicit name that is one of the built-in's own resolves to
            // the built-in, so `--image outrig-default` means here what it
            // means to `outrig build`. Without this it would fall through to
            // the raw-local-ref rule and fail at podman instead.
            Some(image)
                if builtin_image::is_reserved(image) && !cfg.images.contains_key(image) =>
            {
                // A veto surfaces below as the name not resolving, after the
                // note naming the block -- accurate, since they typed it.
                let _ = fall_back_to_builtin(&mut cfg, false);
                (image.to_string(), false)
            }
            Some(image) => (image.to_string(), true),
            // Computed here rather than hoisted so the immutable borrow of
            // `cfg` ends before the fall-through arm needs it mutably.
            None => match agent_image
                .as_deref()
                .or(cfg.default_image.as_deref())
                .map(str::to_string)
            {
                Some(image) => {
                    if builtin_image::is_reserved(&image) && !cfg.images.contains_key(&image) {
                        let _ = fall_back_to_builtin(&mut cfg, false);
                    }
                    (image, false)
                }
                None => match fall_back_to_builtin(&mut cfg, true) {
                    Ok(name) => (name.to_string(), false),
                    // A reserved name other than `[images.outrig-default]` is
                    // declared, so injection was vetoed and there is nothing to
                    // fall back to. Name the block that did it -- the one the
                    // note above names -- rather than one the user never wrote.
                    Err(block) => {
                        return Err(OutrigError::Configuration(format!(
                            "no --image or default-image configured, and {block} shadows \
                             outrig's built-in default, leaving no [images.outrig-default] \
                             to fall back to"
                        ))
                        .into());
                    }
                },
            },
        },
    };
    let (image_cfg, raw_local_image) =
        resolve_image_config(&cfg, &image_cfg_name, allow_raw_image)?;
    let declares_sidecars = image_cfg.mcp().values().any(|spec| spec.is_placed());
    if attach.is_some() && declares_sidecars {
        return Err(OutrigError::Configuration(
            "sidecars cannot be used with `outrig mcp --attach`; an attached session \
             borrows its container and cannot own sidecar containers"
                .to_string(),
        )
        .into());
    }
    if let Some(attach) = &attach {
        span.done(format!(
            "attach target resolved: container {}, image-config {}",
            attach.container_name, image_cfg_name
        ));
    } else if let Some(agent) = &session_agent_name {
        span.done(format!(
            "agent/container resolved: agent {agent}, container {image_cfg_name}"
        ));
    } else {
        span.done(format!("container resolved: {image_cfg_name}"));
    }

    let host_workspace = cfg.workspace.resolved_host_path(&repo_root);
    let container_workspace = cfg.workspace.container_path().to_path_buf();
    let mut launch =
        ContainerLaunchSpec::workspace(host_workspace.clone(), container_workspace.clone());
    launch.mounts = container_mounts(&repo_root, &cfg.workspace.mounts);
    let security = image_cfg.security();
    launch.capabilities = security.into();
    launch.devices = security.devices.clone();
    launch.no_new_privileges = security.no_new_privileges;
    launch.unmask = security.unmask.clone();

    // The record is the first thing a signal could orphan. From here on, none
    // ends the process without the session torn down: each slow step below
    // is raced against these, and a signal takes that step's bail-out.
    let mut signals = Signals::install()?;
    // `session_lock` is this launch's claim on the record as a live one, held
    // from here to `teardown`'s finalize. Without it `clean` and `discard`
    // decide liveness by the recorded container, which does not exist until
    // the image is built and started below -- minutes, for a cold build
    // (#366). An id already taken under the root is drawn again, and the
    // record rebuilt for the new one (#382).
    //
    // This inlines `SessionStore::create_fresh`'s own draw-and-retry loop
    // rather than calling it, so each draw's exact directory -- not the
    // session root above it -- can be checked before `store.create` claims
    // it: a fresh session writes `session.json`, `logs/`, and (with `-v`) a
    // live transcript into its directory, and a build whose context holds
    // that directory unignored is refused only after it finishes, every
    // time, once those writes land in what gets hashed (#909). The root
    // itself is not necessarily that directory -- an ignore rule can exclude
    // every `<sid>` under it without excluding the root, e.g. `sessions/*`
    // -- so only the draw's own directory answers the question. Attaching
    // builds nothing, so it is not asked. The check itself shells out to
    // `git`, so it is raced against `signals` like every other step below
    // that can stall: unraced, a `git` that hung would leave a `SIGTERM` or
    // `SIGHUP` queued (`Signals::install` has already turned the default
    // disposition off) rather than ending the wait.
    //
    // An explicit directory is held to the store's rules before any of that:
    // one at or inside the root, or one containing it, is refused (#429,
    // #910), and refused here rather than once the image is keyed, so the
    // preparation below never makes a directory for a launch that cannot
    // start.
    if attach.is_none()
        && let Some(explicit) = args.explicit_session_dir
    {
        store.check_explicit_dir(explicit)?;
    }
    let mut draws = 1;
    let (mut session, session_dir, session_lock, image_tag) = loop {
        let sid = SessionId::new();
        if attach.is_none() {
            let candidate = args
                .explicit_session_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(|| session_root.join(&sid.0));
            let (candidate_logical, _) = session::canonicalize_prefix(&candidate)?;
            signals
                .race(image::refuse_session_dir_in_build_context(
                    &image_cfg_name,
                    &image_cfg,
                    &repo_root,
                    &candidate,
                    &candidate_logical,
                ))
                .await?;
            if args.explicit_session_dir.is_some() {
                // The explicit directory is also registered by a symlink under
                // the root. Check the entry itself, not its external target or
                // the root (whose ignore status can differ from a child's).
                let entry = session_root.join(&sid.0);
                let (root_logical, _) = session::canonicalize_prefix(&session_root)?;
                signals
                    .race(image::refuse_session_registry_entry_in_build_context(
                        &image_cfg_name,
                        &image_cfg,
                        &repo_root,
                        &entry,
                        &root_logical.join(&sid.0),
                    ))
                    .await?;
            }
            // `store.create` makes the explicit directory and the registry
            // root after keying. An ignored explicit child can have an absent,
            // unignored parent: make that parent now, but leave the child for
            // the store's emptiness and exclusive-claim checks.
            if let Some(parent) = args
                .explicit_session_dir
                .and_then(Path::parent)
                .filter(|p| !p.as_os_str().is_empty())
            {
                signals
                    .race(async {
                        tokio::fs::create_dir_all(parent)
                            .await
                            .path_ctx("create directory", parent)
                    })
                    .await?;
            }
            // The root (or an ancestor) can also be an unignored input, so it
            // must exist before keying. It is never inside an explicit
            // directory, which was refused above if it held it.
            signals
                .race(async {
                    tokio::fs::create_dir_all(&session_root)
                        .await
                        .path_ctx("create directory", &session_root)
                })
                .await?;
        }
        // All session writes must be checked before even keying the build.
        let image_tag = signals
            .race(async {
                let image_tag = if let Some(attach) = &attach {
                    let span = ProgressSpan::start(format!(
                        "inspecting attached container {}",
                        attach.container_name
                    ));
                    let inspect = Container::inspect_existing(&attach.container_name, None).await?;
                    if !inspect.running {
                        return Err(OutrigError::Configuration(format!(
                            "attached container {:?} is not running",
                            attach.container_name
                        ))
                        .into());
                    }
                    span.done(format!(
                        "attached container ready: {}",
                        attach.container_name
                    ));
                    inspect.image_tag
                } else {
                    let span = ProgressSpan::start("computing image tag");
                    let image_tag = if raw_local_image {
                        ImageTag::new(image_cfg_name.clone())
                    } else {
                        image::compute_tag_for(&image_cfg_name, &image_cfg, &repo_root).await?
                    };
                    span.done(format!("image tag computed: {image_tag}"));
                    image_tag
                };
                Ok::<_, CliError>(image_tag)
            })
            .await?;
        let mut session = Session {
            id: sid.clone(),
            started_at: SystemTime::now(),
            ended_at: None,
            container_name: attach
                .as_ref()
                .map(|attach| attach.container_name.clone())
                .unwrap_or_else(|| format!("outrig-{sid}")),
            sidecar_container_names: Vec::new(),
            image_tag: image_tag.to_string(),
            image_config_name: Some(image_cfg_name.clone()),
            agent_name: session_agent_name.clone(),
            working_dir: repo_root.clone(),
            session_dir: PathBuf::new(), // set by `create`
            exit_code: None,
            link_target: None,
        };
        match store.create(&sid, args.explicit_session_dir, &mut session) {
            Err(CliError::SessionIdTaken(_)) if draws < session::SESSION_ID_DRAWS => {
                draws += 1;
            }
            created => break created.map(|(dir, lock)| (session, dir, lock, image_tag))?,
        }
    };
    // Set after the claim, so the label carries the id the record has.
    let sid = session.id.clone();
    let container_name = session.container_name.clone();
    launch.labels = BTreeMap::from([(LABEL_SESSION.to_string(), sid.0.clone())]);
    // Every bail-out before there are containers to stop: end the record with
    // the exit code `e` carries, and pass `e` on. `session_lock` is still a
    // local here, so it outlives the finalize and is dropped as the `?`
    // returns -- the order `teardown` spells out.
    let fail = |e: CliError| {
        let _ = store.finalize(&sid, SystemTime::now(), e.exit_code());
        e
    };
    let log_dir = session_dir.join(session::LOGS_DIR);
    tokio::fs::create_dir_all(&log_dir)
        .await
        .path_ctx("create directory", &log_dir)
        .map_err(|e| fail(e.into()))?;

    let transcript = if args.verbose > 0 {
        let transcript = Transcript::create(&log_dir.join("container.log"), true).await;
        Some(transcript.map_err(|e| fail(e.into()))?)
    } else {
        None
    };

    // With an interceptor to attach, the primary's process is held until it is
    // (see `Container::start_named_held`). `None` for the default mode, and
    // for `--attach`, which refuses the others.
    let interception = match network_mode {
        NetworkMode::Default => None,
        mode => Some(Interception {
            mode,
            cfg: &cfg,
            log_dir: &log_dir,
            sid: &sid,
        }),
    };
    let (container, primary_span) = if let Some(attach) = &attach {
        let span = ProgressSpan::start(format!("attaching to container {}", attach.container_name));
        // Raced like every step after the record: a stalled podman must not
        // leave a signal with nothing to answer it.
        match signals
            .race(Container::is_running(&attach.container_name))
            .await
        {
            Ok(true) => {
                span.done(format!("attached to container: {}", attach.container_name));
                let container = Container::attach(
                    attach.container_name.clone(),
                    image_tag.clone(),
                    Some((&host_workspace, &container_workspace)),
                    transcript.clone(),
                );
                (container, None)
            }
            Ok(false) => {
                return Err(fail(
                    OutrigError::Configuration(format!(
                        "attached container {:?} is not running",
                        attach.container_name
                    ))
                    .into(),
                ));
            }
            Err(e) => return Err(fail(e)),
        }
    } else {
        let span = ProgressSpan::start(format!("ensuring image {image_tag}"));
        // A cache miss shows its build as it runs: `ensuring image` followed by
        // minutes of nothing reads as a hang, and the Ctrl-C that answers one
        // throws the partial build away. The `-v` transcript, when there is
        // one, already mirrors to stderr and is left to do it.
        //
        // Settled rather than raced, like the sidecar phase, which builds
        // sidecar images: a signal must not end the process under a build
        // that is still removing its working containers.
        let ensure = async {
            if raw_local_image {
                image::ensure_local_image_requested_by("--image", &image_tag, transcript.as_ref())
                    .await
            } else {
                image::ensure_tagged_image_for_with_output(
                    &image_cfg_name,
                    &image_cfg,
                    &repo_root,
                    &image_tag,
                    false,
                    transcript.as_ref(),
                    BuildOutput::Stderr,
                )
                .await
            }
        };
        let image_outcome = signals.race_settled(ensure).await.map_err(fail)?;
        span.done(format!(
            "image ready: {} ({})",
            image_outcome.tag,
            cache_status(raw_local_image, &image_outcome)
        ));

        // The image work above can take minutes, and the repo is writable by
        // a concurrent session: look again at what the guard validated (#604).
        recheck_pinned_mounts(&pinned_mounts).map_err(|e| fail(e.into()))?;
        let mut span = ProgressSpan::start(format!("starting container {container_name}"))
            .with_container_heartbeat();
        let start = async {
            if interception.is_some() {
                Container::start_named_held(&image_tag, launch, container_name, transcript.clone())
                    .await
            } else {
                Container::start_named(&image_tag, launch, container_name, transcript.clone())
                    .await
            }
        };
        let container = signals.race(start).await.map_err(fail)?;
        span.stop_heartbeat();
        // Done once it is running, which for a held one is after the release.
        (container, Some(span))
    };

    // In a local as well as in `containers`, because the sidecar phase takes
    // the container set by `&mut` and cannot also hold a borrow into it.
    let instance_salt = instance_salt();
    let mut containers = SessionContainers {
        abandoned: Vec::new(),
        sidecars: BTreeMap::new(),
        instance_salt: instance_salt.clone(),
        primary: container,
    };

    // Owned here rather than by the sidecar phase, so a bail-out from any later
    // step drops it on the way out.
    let mut network = None;
    if let Some(interception) = &interception {
        // The attach is what the primary was held for. Failing it aborts the
        // container set like any step after the primary exists.
        let attach_and_release = async {
            let interceptor = interception.start(&containers.primary).await?;
            containers.primary.release().await?;
            Ok::<_, CliError>(interceptor)
        };
        match signals.race(attach_and_release).await {
            Ok(interceptor) => network = Some(interceptor),
            Err(e) => {
                return Err(abort_containers(containers, &store, &sid, session_lock, e).await);
            }
        }
    }
    if let Some(span) = primary_span {
        span.done(format!("container ready: {}", containers.primary.name()));
    }

    let span = ProgressSpan::start("bootstrapping container user");
    if let Err(e) = signals.race(containers.primary.bootstrap_user()).await {
        return Err(abort_containers(containers, &store, &sid, session_lock, e).await);
    }
    span.done("container user ready");

    // Placement plan, sidecar starts, and network interception. Any error
    // propagated out of the phase aborts the whole container set.
    let phase = SidecarPhaseArgs {
        instance_salt: &instance_salt,
        cfg: &cfg,
        repo_root: &repo_root,
        pinned_mounts: &pinned_mounts,
        image_cfg_name: &image_cfg_name,
        image_cfg: &image_cfg,
        sid: &sid,
        host_workspace: &host_workspace,
        container_workspace: &container_workspace,
        session_dir: &session_dir,
        intercept_dns: network.is_some(),
        start_sidecars: args.start_sidecars,
        proxy_urls: !args.llm_session,
        cli_env: args.cli_env,
        transcript: transcript.as_ref(),
    };
    let sidecars = setup_sidecars(phase, &mut containers, &mut network);
    let mcp_plan = match signals.race_settled(sidecars).await {
        Ok(plan) => plan,
        Err(e) => return Err(abort_containers(containers, &store, &sid, session_lock, e).await),
    };

    if !containers.sidecars.is_empty() {
        let names = containers.sidecar_names();
        if let Err(e) = store.set_sidecar_containers(&sid, &names) {
            return Err(abort_containers(containers, &store, &sid, session_lock, e).await);
        }
        session.sidecar_container_names = names;
    }

    // The watcher exists to reap sidecars when the primary dies out from
    // under outrig; a session declaring no sidecars keeps today's behavior.
    // Declared-but-manual sidecars arm it too (possibly with an empty list)
    // so its primary-death token is already wired into the REPL select
    // before a `/sidecar add` starts anything.
    let watcher = if args.start_sidecars && !mcp_plan.sidecars.is_empty() {
        Some(SessionWatcher::spawn(
            containers.primary.name().to_string(),
            containers.sidecar_refs(),
            sid.0.clone(),
            session.started_at,
        ))
    } else {
        None
    };

    Ok(SessionSetup {
        cfg,
        config_banner,
        image_cfg_name,
        image_tag,
        containers,
        sid,
        session,
        log_dir,
        store,
        repo_root,
        pinned_mounts,
        attached: attach.is_some(),
        used_builtin_default,
        network,
        mcp_plan,
        watcher,
        signals,
        session_lock,
    })
}

/// Borrowed inputs threaded from [`setup`] into
/// [`setup_sidecars`]; grouped so the phase reads as one call.
struct SidecarPhaseArgs<'a> {
    cfg: &'a Config,
    repo_root: &'a Path,
    /// See [`SidecarStartCtx::pinned_mounts`].
    pinned_mounts: &'a [PinnedMount],
    /// See [`SessionContainers::instance_salt`].
    instance_salt: &'a str,
    image_cfg_name: &'a str,
    image_cfg: &'a ImageConfig,
    sid: &'a SessionId,
    host_workspace: &'a Path,
    container_workspace: &'a Path,
    /// Session directory; a `view = "primary"` sidecar materializes the
    /// `outrig-enter` launcher here for its read-only bind.
    session_dir: &'a Path,
    /// Whether the session has an interceptor, whose resolver an
    /// entrypoint-stdio sidecar has to have baked in at create.
    intercept_dns: bool,
    start_sidecars: bool,
    /// External MCP clients may proxy approved host-dialed URL entries.
    proxy_urls: bool,
    cli_env: &'a CliEnvEntries,
    transcript: Option<&'a Transcript>,
}

impl<'a> SidecarPhaseArgs<'a> {
    fn start_ctx(&self) -> SidecarStartCtx<'a> {
        SidecarStartCtx {
            cfg: self.cfg,
            repo_root: self.repo_root,
            pinned_mounts: self.pinned_mounts,
            sid: self.sid.as_str(),
            instance_salt: self.instance_salt,
            host_workspace: self.host_workspace,
            container_workspace: self.container_workspace,
            transcript: self.transcript,
        }
    }
}

/// Inputs shared by session-start sidecar launches and mid-session
/// (`/sidecar add`) ones -- the subset of [`SidecarPhaseArgs`] the start
/// sequence actually reads.
pub(crate) struct SidecarStartCtx<'a> {
    pub cfg: &'a Config,
    pub repo_root: &'a Path,
    /// The mounts the guards pinned at setup, rechecked for this sidecar
    /// right before its container is created (#732).
    pub pinned_mounts: &'a [PinnedMount],
    /// Container-name suffix: sidecars are named `outrig-<sid>-<sc>`.
    pub sid: &'a str,
    /// This session's half of every sidecar's `org.outrig.instance` label.
    pub instance_salt: &'a str,
    pub host_workspace: &'a Path,
    pub container_workspace: &'a Path,
    pub transcript: Option<&'a Transcript>,
}

/// Full start sequence for one config-declared exec-stdio sidecar: ensure
/// its image (`--image` semantics) -> start the container (labels, keep-id)
/// -> bootstrap the user when identity matters. Session start uses the same
/// pieces inline (it interleaves label merges between ensure and start);
/// `/sidecar add` calls this composition mid-session.
///
/// **Exec-stdio only.** This is the `podman run <image> sleep infinity` path,
/// and its caller execs servers into the result -- neither is right for an
/// entrypoint host, whose container process *is* the server. The two never
/// meet because validation rejects an entrypoint host that is not
/// `start = "auto"` (`SidecarEntrypointNotAuto`), and only `start = "manual"`
/// sidecars reach `/sidecar add`. Relaxing that rule means routing this
/// through the same `entrypoint_server_in` fork `start_auto_sidecars` uses.
pub(crate) async fn launch_declared_sidecar(
    ctx: &SidecarStartCtx<'_>,
    plan: &SessionMcpPlan,
    sc: &SidecarPlan,
    abandoned: &mut Vec<Container>,
) -> Result<Container> {
    let tag = ensure_sidecar_image(
        ctx.cfg,
        ctx.repo_root,
        &sc.image,
        &sc.image_declared_by(),
        ctx.transcript,
    )
    .await?;
    start_one_sidecar(
        ctx,
        &tag,
        sc,
        plan.sidecar_needs_bootstrap(sc),
        abandoned,
    )
    .await
}

/// Build the placement plan (config + primary and sidecar label merges),
/// check `--env SERVER:` names against it, start `start = "auto"` sidecars,
/// and attach the session's network interceptor, if it has one, to each of
/// them. The primary is already attached: `setup` does that before its process
/// runs.
///
/// Building the plan is a step of its own on stderr, so a failure in it prints
/// under that step's line rather than under `container user ready`.
///
/// Failure routing: image-ensure / start / bootstrap / interceptor-attach
/// failures on a sidecar follow its `on-failure` (`warn` logs, drops the
/// sidecar, and continues; `abort` propagates). Label-merge collisions,
/// malformed labels, and a label entry whose `env` references a host variable
/// `[repo] env-allow` does not list are startup errors regardless of
/// `on-failure`, as are all primary-container failures.
async fn setup_sidecars(
    args: SidecarPhaseArgs<'_>,
    containers: &mut SessionContainers,
    network: &mut Option<NetworkInterceptor>,
) -> Result<SessionMcpPlan> {
    let span = ProgressSpan::start("reading and merging MCP configuration");
    let mut plan = sidecar::plan_from_config(args.cfg, args.image_cfg);
    // Off the image the primary is *running*, by the engine's id for it,
    // rather than off whatever its tag names now. The two differ when a pull
    // moved the tag between the container starting and this read -- a wide
    // window with `--attach`, which borrows a container someone else started
    // from an `image-name` ref, and a narrow one for a fresh session, whose
    // image was ensured a moment ago. Either way the servers merged here are
    // the ones this container can actually run.
    let image_mcp = embedded::read_embedded_mcp_of(&containers.primary).await?;
    sidecar::merge_primary_labels(&mut plan, image_mcp);

    // Phase A -- ensure each distinct sidecar image (and read its labels when a
    // label-honoring sidecar needs them). Sidecars are independent, so their
    // podman-heavy label inspects overlap; the ensures run one at a time so a
    // cache miss's shown build is not interleaved with another's. The results
    // are consumed below in deterministic name order.
    let resolutions =
        resolve_sidecar_images(&plan, args.cfg, args.repo_root, args.transcript).await;

    // Phase B -- merge sidecar labels and decide which sidecars start, serially
    // in name order. Keeping this ordered preserves the deterministic
    // label-collision errors that the concurrent Phase A must not perturb.
    let mut to_start: Vec<(String, ImageTag, SidecarPlan)> = Vec::new();
    for name in plan.sidecars.keys().cloned().collect::<Vec<_>>() {
        let sc = plan.sidecars[&name].clone();
        let resolution = &resolutions[&sc.image];

        let tag = match &resolution.tag {
            Ok(tag) => tag.clone(),
            Err(message) => {
                warn_or_bail(&plan, &sc, shared_image_error(message))?;
                continue;
            }
        };

        match &resolution.sidecar {
            Ok(Some(defaults)) => {
                sidecar::apply_sidecar_label_defaults(&mut plan, args.cfg, &name, defaults)?
            }
            Ok(None) => {}
            Err(message) => return Err(shared_image_error(message)),
        }
        let sc = plan.sidecars[&name].clone();

        if plan.sidecar_honors_labels(&sc) {
            let label_mcp = match resolution
                .labels
                .as_ref()
                .expect("a label-honoring sidecar image is label-read in Phase A")
            {
                Ok(label_mcp) => label_mcp.clone(),
                Err(message) => return Err(shared_image_error(message)),
            };
            sidecar::merge_sidecar_labels(&mut plan, &name, label_mcp)?;
        }

        if !args.start_sidecars || sc.start != SidecarStart::Auto {
            if args.start_sidecars && plan.servers_in(&name).next().is_some() {
                eprint_best_effort(format_args!(
                    "[outrig] sidecar {name} is start = \"manual\"; skipping its MCP servers\n"
                ));
            }
            continue;
        }

        to_start.push((name, tag, sc));
    }

    // A URL still shadows a label of its name even on the legacy run path, which
    // cannot dial it. The external-client proxy keeps it for its own connector.
    if !args.proxy_urls {
        skip_url_servers(&mut plan);
    }

    // The plan is complete. Checked here rather than after `setup` returns so
    // a refusal -- an undeclared name, a label reference no list allows --
    // takes `setup`'s abort path, which stops the containers and finalizes the
    // session record, and before Phase C starts a sidecar on the strength of a
    // label that is about to be refused.
    check_env_servers(args.cli_env, &plan, args.image_cfg_name)?;
    check_label_env_refs(&plan, args.image_cfg_name, args.cfg.repo.env_allow())?;
    let server_count = plan.servers.len();
    let server_word = plural(server_count, "server", "servers");
    span.done(format!(
        "MCP configuration ready: {server_count} {server_word}"
    ));

    // Phase C -- start the auto sidecars concurrently, inserting in name order.
    start_auto_sidecars(&plan, &args, to_start, containers).await?;

    if let Some(interceptor) = network {
        attach_sidecars(interceptor, &plan, containers).await?;
    }

    Ok(plan)
}

/// One distinct sidecar image resolved once and shared by every sidecar that
/// references it (Phase A of [`setup_sidecars`]). `tag` is the
/// image-ensure result; `labels` is the `org.outrig.mcp` read, present only
/// when some sidecar using the image honors labels (see
/// [`SessionMcpPlan::sidecar_honors_labels`]) -- otherwise it is never
/// decoded as MCP; run defaults are read for every sidecar, including
/// entrypoint hosts. A failure
/// is kept as its `Display` text -- one image feeds many sidecars but
/// [`CliError`] is not `Clone` -- and [`shared_image_error`] re-wraps it
/// verbatim per consumer.
struct ImageResolution {
    tag: std::result::Result<ImageTag, String>,
    labels: Option<std::result::Result<BTreeMap<String, McpServerSpec>, String>>,
    sidecar: std::result::Result<Option<outrig::config::SidecarDefaults>, String>,
}

/// Ensure every distinct sidecar image (and read its labels when needed),
/// deduped by image ref so two sidecars sharing an image run the tag compute,
/// the ensure, and the label inspect once. `join_all` runs the futures on the
/// current task, so the borrowed inputs need no `'static` and nothing is
/// cloned beyond the image key.
///
/// The ensures take turns; the label reads overlap. An ensure that misses the
/// cache shows its `buildah build` as it runs, and two of those at once would
/// interleave their `[buildah]` lines and split each one's progress pair --
/// the reason `outrig build --all` builds serially too. The turn also covers
/// the tag hash and the cache probe, which is what a warm start pays for it:
/// one probe after another instead of all at once, tens of milliseconds each.
async fn resolve_sidecar_images(
    plan: &SessionMcpPlan,
    cfg: &Config,
    repo_root: &Path,
    transcript: Option<&Transcript>,
) -> HashMap<String, ImageResolution> {
    // Distinct images, each flagged for a label read iff some sidecar using
    // it honors MCP labels (anonymous and entrypoint hosts still read run
    // defaults), and carrying where every sidecar using it wrote it:
    // one ensure serves them all, so a miss names them all.
    let mut images: BTreeMap<&str, (bool, Vec<String>)> = BTreeMap::new();
    for sc in plan.sidecars.values() {
        let (read_labels, declared_by) = images.entry(sc.image.as_str()).or_default();
        *read_labels |= plan.sidecar_honors_labels(sc);
        declared_by.push(sc.image_declared_by());
    }

    let one_ensure_at_a_time = tokio::sync::Mutex::new(());
    let one_ensure_at_a_time = &one_ensure_at_a_time;
    futures_util::future::join_all(images.into_iter().map(|(image, wanted)| async move {
        let (read_labels, declared_by) = wanted;
        let ensured = {
            let _turn = one_ensure_at_a_time.lock().await;
            ensure_sidecar_image(
                cfg,
                repo_root,
                image,
                &declared_by.join(" and "),
                transcript,
            )
            .await
        };
        let resolution = match ensured {
            Ok(tag) => {
                let raw = image::read_image_labels(&tag, transcript).await;
                let sidecar = raw.as_ref().map_err(|e| e.to_string()).and_then(|raw| {
                    embedded::sidecar_defaults_from_labels(tag.as_str(), raw)
                        .map_err(|e| e.to_string())
                });
                let labels = if read_labels {
                    Some(raw.as_ref().map_err(|e| e.to_string()).and_then(|raw| {
                        embedded::embedded_mcp_from_labels(tag.as_str(), raw)
                            .map_err(|e| e.to_string())
                    }))
                } else {
                    None
                };
                ImageResolution {
                    tag: Ok(tag),
                    labels,
                    sidecar,
                }
            }
            Err(e) => ImageResolution {
                tag: Err(e.to_string()),
                labels: None,
                sidecar: Ok(None),
            },
        };
        (image.to_string(), resolution)
    }))
    .await
    .into_iter()
    .collect()
}

/// Reject an `--env SERVER:KEY=VALUE` naming a server the full merged plan
/// does not declare. A server in a sidecar the session does not start still
/// counts: a manual sidecar's servers get the overlay from `/sidecar add`.
fn check_env_servers(
    cli_env: &CliEnvEntries,
    plan: &SessionMcpPlan,
    image_cfg_name: &str,
) -> Result<()> {
    for name in cli_env.per_server_names() {
        if !plan.servers.contains_key(name) {
            return Err(OutrigError::Configuration(format!(
                "--env {name}:...: image '{image_cfg_name}' has no MCP server '{name}'"
            ))
            .into());
        }
    }
    Ok(())
}

/// Leave `plan`'s `url` entries out, saying once which: this path runs every
/// server in a container, and a `url` entry runs in none -- `run-new` and a
/// host program's session dial it from the host.
fn skip_url_servers(plan: &mut SessionMcpPlan) {
    let dialed: Vec<&str> = plan
        .servers
        .iter()
        .filter(|(_, placed)| placed.placement == Placement::Url)
        .map(|(name, _)| name.as_str())
        .collect();
    if dialed.is_empty() {
        return;
    }
    eprintln!(
        "[outrig] warning: not starting MCP server(s) {}: a `url` entry is started by \
         `outrig mcp`, `outrig run-new` and a host program's session, not here",
        dialed.join(", ")
    );
    plan.servers
        .retain(|_, placed| placed.placement != Placement::Url);
}

/// Hold every server an image's label declared to `env_allow`, the global
/// config's `[repo] env-allow` (#624): a `${VAR}` in its `env` that the list
/// omits is refused, naming the image the label came from -- the primary's as
/// the operator wrote it, a sidecar's as `[sidecars.<sc>]` did. A server the
/// config declared by name replaced the label's at the merge, so it is no
/// longer label-sourced and is not held here; that is what lets a repo-built
/// image through, whose label carries a stamped copy of every config entry.
fn check_label_env_refs(
    plan: &SessionMcpPlan,
    image_cfg_name: &str,
    env_allow: &[String],
) -> Result<()> {
    for (name, placed) in &plan.servers {
        if placed.source == embedded::McpDeclarationSource::ImageLabel {
            let image = match placed.placement.sidecar_name() {
                Some(sidecar) => plan.sidecars[sidecar].image.as_str(),
                None => image_cfg_name,
            };
            embedded::check_label_server_env(image, name, &placed.spec, env_allow)?;
        }
    }
    Ok(())
}

/// Start the `start = "auto"` sidecars concurrently, then insert them into
/// `containers` in name order. The container starts (and any bootstrap) are
/// independent; only the ordered insert and `warn`/`abort` routing run after
/// the join, so a `warn` sidecar drops exactly as it did serially.
async fn start_auto_sidecars(
    plan: &SessionMcpPlan,
    args: &SidecarPhaseArgs<'_>,
    to_start: Vec<(String, ImageTag, SidecarPlan)>,
    containers: &mut SessionContainers,
) -> Result<()> {
    // A `view = "primary"` sidecar joins the primary's namespaces, so it needs
    // the primary's PID and the launcher materialized into the session dir.
    // Resolve both once, up front, only when such a sidecar is starting -- the
    // primary is already running and bootstrapped by Phase C. `materialize`
    // fails here (helper not built) rather than emitting a broken container.
    let (primary_view, session_ids) = if to_start
        .iter()
        .any(|(_, _, sc)| sc.view == SidecarView::Primary)
    {
        let helper_host = enter::materialize(args.session_dir)?;
        // `home_dir` is `Some` by Phase C, which bootstraps the primary's user;
        // the payload's `HOME` has to name a directory *it* can write, not the
        // one its own image expects to run as.
        let payload_home = containers.primary.home_dir().ok_or_else(|| {
            OutrigError::Configuration(
                "a view = \"primary\" sidecar needs the primary's user, which has not been \
                 bootstrapped"
                    .to_string(),
            )
        })?;
        (
            Some(PrimaryView::new(
                containers.primary.selector(),
                containers.primary.pid().await?,
                helper_host,
                payload_home,
            )),
            Some((containers.primary.uid(), containers.primary.gid())),
        )
    } else {
        (None, None)
    };
    let primary_view = primary_view.as_ref();

    let started =
        futures_util::future::join_all(to_start.into_iter().map(|(name, tag, sc)| async move {
            // Per task, since these run concurrently and nothing may hold a
            // mutable borrow of the session's list across them.
            let mut abandoned: Vec<Container> = Vec::new();
            let result = match plan.entrypoint_server_in(&sc) {
                Some((server_name, placed)) => {
                    create_one_entrypoint_sidecar(
                        args,
                        &tag,
                        &sc,
                        server_name,
                        &placed.spec,
                        primary_view,
                        session_ids,
                    )
                    .await
                }
                None => {
                    let needs_bootstrap = plan.sidecar_needs_bootstrap(&sc);
                    start_one_sidecar(
                        &args.start_ctx(),
                        &tag,
                        &sc,
                        needs_bootstrap,
                        &mut abandoned,
                    )
                    .await
                }
            };
            (name, sc, result, abandoned)
        }))
        .await;

    for (name, sc, result, abandoned) in started {
        // Whatever could not be stopped comes back regardless of what the
        // start returned: it is running, and the session has to keep a handle
        // on it even when the sidecar it was for is being warned away.
        containers.abandoned.extend(abandoned);
        match result {
            Ok(container) => {
                containers.sidecars.insert(name, container);
            }
            Err(e) => warn_or_bail(plan, &sc, e)?,
        }
    }
    Ok(())
}

/// Rebuild an owned error from an [`ImageResolution`]'s shared failure text.
/// Only the error's `Display` reaches the user (`app.rs` prints `error: {e}` and
/// always exits 1), so preserving the exact message -- not the original variant
/// -- is what keeps this observably identical to the serial path. `io::Error`
/// displays its payload verbatim (`OutrigError::Io` and `CliError::Outrig` are
/// both transparent); `OutrigError::Configuration` would instead prepend
/// "configuration: ". Revisit if exit codes ever become variant-dependent.
fn shared_image_error(message: &str) -> CliError {
    CliError::from(std::io::Error::other(message.to_string()))
}

/// What it takes to start the session's network interceptor, for a session
/// whose mode is not the default.
struct Interception<'a> {
    mode: NetworkMode,
    cfg: &'a Config,
    log_dir: &'a Path,
    sid: &'a SessionId,
}

impl Interception<'_> {
    /// Start the interceptor and attach it to `primary`, which is held: the
    /// image's process has not run.
    async fn start(&self, primary: &Container) -> Result<NetworkInterceptor> {
        let policy = match self.mode {
            NetworkMode::Audit => None,
            NetworkMode::Filter => Some(self.cfg.network.policy()),
            // `NetworkMode` is `#[non_exhaustive]`. Refusing beats falling back to
            // no interception, which would silently drop the monitoring the mode
            // was asking for.
            mode => {
                return Err(OutrigError::Configuration(format!(
                    "network mode {mode} is not supported by this build"
                ))
                .into());
            }
        };
        let mode = self.mode;
        let span = ProgressSpan::start(format!("starting network {mode} interceptor"));
        let session_id = self.sid.as_str();
        let interceptor = match policy {
            None => NetworkInterceptor::start(primary, self.log_dir, session_id).await?,
            Some(policy) => {
                NetworkInterceptor::start_with_policy(primary, self.log_dir, session_id, policy)
                    .await?
            }
        };
        span.done(format!("network {mode} interceptor ready"));
        Ok(interceptor)
    }
}

/// Attach every running sidecar to the session's interceptor, which already
/// covers the primary. A sidecar attach failure follows its `on-failure`;
/// `warn` stops and drops that sidecar.
async fn attach_sidecars(
    interceptor: &mut NetworkInterceptor,
    plan: &SessionMcpPlan,
    containers: &mut SessionContainers,
) -> Result<()> {
    for name in containers.sidecars.keys().cloned().collect::<Vec<_>>() {
        // Entrypoint-stdio sidecars are created+initialized but not yet
        // started here; attaching now -- before `podman start` in
        // connect_mcp_clients -- is what puts policy ahead of the
        // entrypoint's first packet.
        if let Err(e) = interceptor.attach(&containers.sidecars[&name]).await {
            let attached = e.to_string();
            warn_or_bail(plan, &plan.sidecars[&name], e.into())?;
            // Dropped from the session's containers only once it is actually
            // stopped. One that would not stop is still running, and taking it
            // off the map is what removes the session's last chance to try
            // again at teardown -- so it stays, and the failure is said out
            // loud rather than discarded with the handle.
            // Out of the session either way: nothing may treat a container
            // the session just warned it was skipping as somewhere to start
            // an MCP server. Taking it out first is safe because the stop
            // hands it back if it did not work, which is what keeps a
            // still-running sidecar owned by something teardown will retry.
            let kept = match containers.sidecars.remove(&name) {
                Some(container) => container.stop_or_keep(STOP_GRACE).await,
                None => None,
            };
            if let Some((stopped, kept)) = kept {
                tracing::warn!(
                    target: "outrig::cli::session_setup",
                    sidecar = %name,
                    "sidecar {name:?} could not be attached ({attached}) and could not \
                     be stopped either ({stopped}); it is abandoned to teardown and \
                     serves nothing"
                );
                containers.abandoned.push(kept);
            }
        }
    }
    Ok(())
}

/// `warn` on-failure: log the failure and let the caller drop the sidecar.
/// `abort`: propagate.
fn warn_or_bail(plan: &SessionMcpPlan, sc: &SidecarPlan, e: crate::error::CliError) -> Result<()> {
    if sc.on_failure != SidecarOnFailure::Warn {
        return Err(e);
    }
    let server_count = plan.servers_in(&sc.name).count();
    let server_word = plural(server_count, "server", "servers");
    eprint_best_effort(format_args!(
        "[outrig] warning: sidecar {}: {e}; skipping the sidecar and its \
         {server_count} MCP {server_word}\n",
        sc.name
    ));
    Ok(())
}

/// Resolve and ensure a sidecar's image with `--image`-identical semantics:
/// an `[images.<name>]` config name builds through the content-hash cache; an
/// unmatched name is a raw podman ref that must be present locally.
///
/// Reports a progress pair like the primary's, and shows a cache miss's build
/// as it runs for the same reason: without them a sidecar that needs building
/// is a long pause that names nothing.
/// `declared_by` is where the sidecars using `image_name` wrote it
/// ([`SidecarPlan::image_declared_by`]), which a raw ref that is not local
/// names in its error.
async fn ensure_sidecar_image(
    cfg: &Config,
    repo_root: &Path,
    image_name: &str,
    declared_by: &str,
    transcript: Option<&Transcript>,
) -> Result<ImageTag> {
    let span = ProgressSpan::start(format!("ensuring sidecar image {image_name}"));
    let (image_cfg, raw_local) = resolve_image_config(cfg, image_name, true)?;
    let outcome = if raw_local {
        image::ensure_local_image_requested_by(declared_by, &ImageTag::new(image_name), transcript)
            .await?
    } else {
        let tag = image::compute_tag_for(image_name, &image_cfg, repo_root).await?;
        image::ensure_tagged_image_for_with_output(
            image_name,
            &image_cfg,
            repo_root,
            &tag,
            false,
            transcript,
            BuildOutput::Stderr,
        )
        .await?
    };
    span.done(format!(
        "sidecar image ready: {} ({})",
        outcome.tag,
        cache_status(raw_local, &outcome)
    ));
    Ok(outcome.tag)
}

/// The launch inputs every sidecar container shares, whichever path starts
/// it: session + sidecar labels and the block's security policy -- capability
/// profile, device passthrough, path unmasking, and privilege escalation alike
/// -- plus the workspace view and extra mounts, which `podman create` and `podman run`
/// accept alike, so a named block hosting an entrypoint server gets them too.
/// An anonymous sidecar declares neither and lands on the empty defaults.
fn sidecar_launch_base(ctx: &SidecarStartCtx<'_>, sc: &SidecarPlan) -> ContainerLaunchSpec {
    // `primary_view` is left at its default here and set by
    // `create_one_entrypoint_sidecar` for a `view = "primary"` sidecar; every
    // other placement leaves it `None`.
    let mut launch = ContainerLaunchSpec::default();
    launch.workspace = sc.workspace.mount_access().map(|access| {
        ContainerWorkspace::new(
            ctx.host_workspace.to_path_buf(),
            ctx.container_workspace.to_path_buf(),
            access,
        )
    });
    launch.mounts = container_mounts(ctx.repo_root, &sc.mounts);
    launch.capabilities = (&sc.security).into();
    launch.devices = sc.security.devices.clone();
    launch.no_new_privileges = sc.security.no_new_privileges;
    launch.unmask = sc.security.unmask.clone();
    launch.labels = BTreeMap::from([
        (LABEL_SESSION.to_string(), ctx.sid.to_string()),
        (LABEL_SIDECAR.to_string(), sc.name.clone()),
        (
            LABEL_INSTANCE.to_string(),
            instance_label_value(ctx.instance_salt, &sc.name),
        ),
    ]);
    launch
}

/// A salt no other session on the machine carries.
///
/// The same 128 bits, and the same reasoning, as `container::attempt_token`:
/// the reap that selects on it runs seconds after the containers it means have
/// exited and freed their names, so the selector has to be something nothing
/// else can become. `LABEL_SESSION` would not do -- a session id is a
/// timestamp plus sixteen bits, which two sessions starting in one second can
/// share.
fn instance_salt() -> String {
    // The same body as `container::attempt_token`, which is private to the
    // other crate; sharing it would mean exporting it, and
    // `crates/outrig/public-api.txt` is a release gate. `image::temp_nonce` is
    // a third copy for the same reason. Noted rather than silently repeated.
    use rand::Rng;

    let mut buf = [0_u8; 16];
    rand::rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `org.outrig.instance` value for one sidecar. Derived in one place, so
/// what is stamped at launch and what is selected at reap cannot drift.
fn instance_label_value(salt: &str, config_name: &str) -> String {
    format!("{salt}-{config_name}")
}

/// Config `mounts` as launch-spec bind mounts, each host path resolved against
/// the directory of the file that declared it, with `repo_root` as the fallback
/// for an entry carrying no source. Shared by the primary launch and every
/// sidecar; the two lists have the same shape and the same rules.
fn container_mounts(repo_root: &Path, mounts: &[MountConfig]) -> Vec<ContainerMount> {
    mounts
        .iter()
        .map(|mount| {
            ContainerMount::new(
                mount.resolved_host_path(repo_root),
                mount.resolved_container_path(repo_root),
                mount.access(),
            )
        })
        .collect()
}

fn sidecar_container_name(ctx: &SidecarStartCtx<'_>, sc: &SidecarPlan) -> String {
    outrig::container::sidecar_container_name(ctx.sid, &sc.name)
}

/// Look again at the pinned mounts this sidecar is about to bind: the entries
/// its own block declared, and the workspace when it has a view onto it.
///
/// The primary's recheck ran before the primary started, and every sidecar
/// binds later than that -- an automatic one after its own image work, which
/// is a cold build's worth of minutes, and one from `/sidecar add` whenever
/// the session asks for it. A source directory replaced in between is caught
/// here rather than mounted unchecked (#732, #903).
fn recheck_sidecar_mounts(ctx: &SidecarStartCtx<'_>, sc: &SidecarPlan) -> Result<()> {
    Ok(recheck_pinned_mounts(pinned_mounts_for_sidecar(
        ctx.pinned_mounts,
        &sc.name,
        sc.workspace.mount_access().is_some(),
    ))?)
}

/// Start one sidecar container (`outrig-<sid>-<sc>`, session + sidecar
/// labels, keep-id) and bootstrap its user when identity matters.
async fn start_one_sidecar(
    ctx: &SidecarStartCtx<'_>,
    tag: &ImageTag,
    sc: &SidecarPlan,
    needs_bootstrap: bool,
    // Where a container that could not be stopped goes, so teardown still has
    // a handle on it.
    abandoned: &mut Vec<Container>,
) -> Result<Container> {
    let launch = sidecar_launch_base(ctx, sc);
    let container_name = sidecar_container_name(ctx, sc);
    recheck_sidecar_mounts(ctx, sc)?;
    let mut span = ProgressSpan::start(format!("starting sidecar {}", sc.name))
        .with_container_heartbeat();
    let mut container =
        Container::start_named(tag, launch, container_name, ctx.transcript.cloned()).await?;
    span.stop_heartbeat();
    if needs_bootstrap && let Err(e) = container.bootstrap_user().await {
        // Stopped in place so the handle survives a stop that fails. One that
        // would not stop is still running, and `stop`'s consuming form leaves
        // only `Drop`'s best-effort detached cleanup behind -- which reports
        // nothing and which teardown cannot retry. A caller that can own it
        // takes it; one that cannot gets the same error either way.
        // Stopping is a compensation, and its failure is not a detail: a
        // sidecar that was created, failed to bootstrap, and then could not be
        // stopped is still running with nothing left holding a handle to it.
        // The caller is told both rather than only the first.
        // Typed rather than flattened into a message: `/sidecar add` has to
        // tell a clean unwind from a container still running, and a string
        // saying so is not something it can branch on -- it mapped straight
        // through to "session unaffected", which was the opposite of true.
        return match container.stop_or_keep(STOP_GRACE).await {
            None => Err(e.into()),
            Some((stopped, kept)) => {
                abandoned.push(kept);
                Err(OutrigError::SidecarNotUnwound(Box::new(
                    outrig::error::SidecarUnwindFailure::new(sc.name.clone(), e, vec![stopped]),
                ))
                .into())
            }
        };
    }
    span.done(format!("sidecar {} ready: {}", sc.name, container.name()));
    Ok(container)
}

/// Create + initialize one entrypoint-stdio sidecar without executing its
/// ENTRYPOINT: the interceptor attaches to the initialized netns first, and
/// `podman start --attach --interactive` runs the server later in
/// [`connect_mcp_clients`]. The server's env (config + CLI `--env` overlay)
/// is resolved here and baked in via `podman create --env`; when network
/// interception is on, the loopback resolver rides in via `--dns` because
/// the exec-based resolv.conf install needs a running container. The
/// ENTRYPOINT's positional arguments come from the entry or its sidecar
/// block, whichever declared them.
///
/// `session_ids` are the session user's `(uid, gid)`, which a `view =
/// "primary"` payload drops to once the launcher has grafted. They are
/// resolved off the primary with the [`PrimaryView`] inputs and present under
/// the same condition, so this path and `Outrig::add_sidecar` hand the
/// launcher the same ids.
async fn create_one_entrypoint_sidecar(
    args: &SidecarPhaseArgs<'_>,
    tag: &ImageTag,
    sc: &SidecarPlan,
    server_name: &str,
    spec: &outrig::config::McpServerSpec,
    primary_view: Option<&PrimaryView>,
    session_ids: Option<(u32, u32)>,
) -> Result<Container> {
    let ctx = args.start_ctx();
    let mut launch = sidecar_launch_base(&ctx, sc);
    let (_, env_spec) = spec.normalize();
    let env = outrig::resolve_mcp_env(
        server_name,
        env_spec,
        &args.cli_env.for_server(server_name),
    )?;
    let intercept_dns = args.intercept_dns;

    // A `view = "primary"` sidecar runs `outrig-enter` as its ENTRYPOINT (set in
    // the launch flags) and hands it the payload command, which has to be
    // reconstructed from the image's own ENTRYPOINT/CMD. Every other sidecar
    // passes its entrypoint args straight through.
    let (image_entrypoint, image_cmd) = if sc.view == SidecarView::Primary {
        let pv =
            primary_view.expect("primary-view inputs are resolved before any view sidecar starts");
        launch.primary_view = Some(pv.clone());
        image::read_image_entrypoint_cmd(tag, args.transcript).await?
    } else {
        (Vec::new(), Vec::new())
    };
    let create_args = sidecar::entrypoint_create_args(
        sc.view,
        &image_entrypoint,
        &image_cmd,
        sidecar::entrypoint_args(spec, sc),
        ctx.container_workspace,
        session_ids,
    );

    let container_name = sidecar_container_name(&ctx, sc);
    recheck_sidecar_mounts(&ctx, sc)?;
    let span = ProgressSpan::start(format!("creating sidecar {} (entrypoint held)", sc.name))
        .with_container_heartbeat();
    let options = ContainerCreateOptions::new(tag.clone(), launch, container_name)
        .with_transcript(args.transcript.cloned())
        .with_resolved_env(env)
        .with_intercept_dns(intercept_dns)
        .with_args(create_args);
    let container = Container::create_initialized(options).await?;
    span.done(format!("sidecar {} created: {}", sc.name, container.name()));
    Ok(container)
}

/// Stop every session container (sidecars before the primary), finalize the
/// session row with the exit code `cause` carries, and hand `cause` back.
/// Setup's bail-out once there are containers.
///
/// A signal during the stops ends the wait, not the cleanup -- see
/// [`signals::unless_signaled`] -- and the record is finalized either way.
///
/// `lock` is the session's liveness claim, taken by value and dropped on
/// return: a bail-out is still a live session until its record says it
/// ended, exactly as in [`teardown`].
async fn abort_containers(
    containers: SessionContainers,
    store: &SessionStore,
    sid: &SessionId,
    lock: Option<SessionLock>,
    cause: CliError,
) -> CliError {
    signals::unless_signaled(async move {
        let SessionContainers {
            abandoned,
            sidecars,
            instance_salt: _,
            primary,
        } = containers;
        for container in abandoned {
            let _ = container.stop(STOP_GRACE).await;
        }
        for (_, container) in sidecars {
            let _ = container.stop(STOP_GRACE).await;
        }
        let _ = primary.stop(STOP_GRACE).await;
    })
    .await;
    let _ = store.finalize(sid, SystemTime::now(), cause.exit_code());
    drop(lock);
    cause
}

/// Resolve an image-config name to its [`ImageConfig`] and whether it is a
/// *raw local image* -- a ref used verbatim that is never built or pulled.
///
/// A name matching a `[images.<name>]` block uses that config (not raw).
/// Otherwise, when `allow_raw_image` is set and the name is non-empty, a
/// minimal image-only config naming the ref itself is synthesized (raw).
/// Otherwise it is an error.
fn resolve_image_config(
    cfg: &Config,
    image_cfg_name: &str,
    allow_raw_image: bool,
) -> Result<(ImageConfig, bool)> {
    if let Some(image_cfg) = cfg.images.get(image_cfg_name) {
        return Ok((image_cfg.clone(), false));
    }

    if allow_raw_image && !image_cfg_name.trim().is_empty() {
        return Ok((ImageConfig::from_image_name(image_cfg_name), true));
    }

    Err(OutrigError::Configuration(format!(
        "image-config {image_cfg_name:?} does not match any [images.<name>]"
    ))
    .into())
}

fn resolve_attach_target(
    raw: &str,
    image_flag: Option<&str>,
    store: &SessionStore,
) -> Result<AttachResolution> {
    let sid = SessionId::from(raw.to_string());
    let session_entry = store.symlink_path(&sid);
    match fs::symlink_metadata(&session_entry) {
        Ok(_) => {
            let (_, session) = store.get_by_id(&sid)?;
            // Pre-2026-06-01 records carry no image config; there's nothing
            // to inherit, so make the user name the image explicitly.
            let image_cfg_name = image_flag
                .map(str::to_string)
                .or(session.image_config_name)
                .ok_or_else(|| {
                    OutrigError::Configuration(format!(
                        "session {raw:?} has no recorded image config; pass --image <name>"
                    ))
                })?;
            Ok(AttachResolution {
                container_name: session.container_name,
                image_cfg_name,
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let image_cfg_name = image_flag.ok_or_else(|| {
                OutrigError::Configuration(format!(
                    "--attach {raw:?} did not match a session; pass --image <name> \
                     to treat it as a podman container name"
                ))
            })?;
            Ok(AttachResolution {
                container_name: raw.to_string(),
                image_cfg_name: image_cfg_name.to_string(),
            })
        }
        Err(e) => Err(e).path_ctx("stat", &session_entry).map_err(Into::into),
    }
}

/// Spawn one [`McpClient`] per plan server whose container is running, in
/// key-sorted (`BTreeMap`) iteration order, each against the container its
/// placement names. Servers in sidecars that never started (manual, warn'd,
/// or reaped) are skipped. `cli_env` provides any `--env` overlay entries to
/// merge per server. Adapter construction is the caller's job because only
/// the REPL path consumes adapters.
///
/// A connect failure on a primary-placed server -- or any server in an
/// `on-failure = "abort"` sidecar -- propagates. In a `warn` sidecar it
/// drops the whole sidecar: already-connected clients from that sidecar are
/// shut down, its container is stopped and removed from `containers`, and
/// its remaining servers are skipped.
pub async fn connect_mcp_clients(
    containers: &mut SessionContainers,
    mcp_plan: &SessionMcpPlan,
    log_dir: &Path,
    cli_env: &CliEnvEntries,
) -> Result<Vec<Arc<McpClient>>> {
    // Tagged with the hosting sidecar so a warn-path drop can find and shut
    // down the sidecar's already-connected clients.
    let mut connected: Vec<(Option<String>, Arc<McpClient>)> =
        Vec::with_capacity(mcp_plan.servers.len());

    for (mcp_name, placed) in &mcp_plan.servers {
        // URL clients are connected by the proxy, not through a container.
        if placed.placement == Placement::Url {
            continue;
        }
        let sidecar_name = placed.placement.sidecar_name().map(str::to_string);
        let Some(container) = containers.container_for(&placed.placement) else {
            // The sidecar never started or was dropped earlier in this loop.
            continue;
        };

        let span = ProgressSpan::start(format!("MCP {mcp_name}: initializing"));
        let result = if placed.spec.is_entrypoint_stdio() {
            // entrypoint-stdio: the container was created+initialized with
            // env baked in and the interceptor already attached; `podman
            // start --attach` here is what finally runs the entrypoint.
            McpClient::connect_via_podman_start(container, mcp_name, placed.source, log_dir).await
        } else {
            let extra_env = cli_env.for_server(mcp_name);
            McpClient::connect_via_podman_exec_with_source(
                container,
                &placed.spec,
                mcp_name,
                placed.source,
                log_dir,
                &extra_env,
            )
            .await
        };
        match result {
            Ok(client) => {
                span.done(format!("MCP {mcp_name}: initialized"));
                let client = client.with_call_timeout(mcp_plan.call_timeout(placed));
                connected.push((sidecar_name, Arc::new(client)));
            }
            Err(e) => {
                let warn = sidecar_name
                    .as_deref()
                    .and_then(|sc| mcp_plan.sidecars.get(sc))
                    .is_some_and(|sc| sc.on_failure == SidecarOnFailure::Warn);
                if !warn {
                    return Err(e.into());
                }
                let sc = sidecar_name.expect("warn on-failure implies a sidecar placement");
                eprint_best_effort(format_args!(
                    "[outrig] warning: sidecar {sc}: MCP server {mcp_name} failed to \
                     start: {e}; skipping the sidecar and its servers\n"
                ));
                let mut kept = Vec::with_capacity(connected.len());
                for (tag, arc) in connected.drain(..) {
                    if tag.as_deref() == Some(sc.as_str()) {
                        if let Ok(client) = Arc::try_unwrap(arc) {
                            let _ = client.shutdown().await;
                        }
                    } else {
                        kept.push((tag, arc));
                    }
                }
                connected = kept;
                // Out of the map, then stopped: the stop hands the handle
                // back if it failed, so a container that may still be running
                // is never left with nothing holding it -- it is abandoned to
                // teardown rather than to nothing.
                let kept = match containers.sidecars.remove(&sc) {
                    Some(container) => container.stop_or_keep(STOP_GRACE).await,
                    None => None,
                };
                if let Some((e, kept)) = kept {
                    tracing::warn!(
                        target: "outrig::cli::session_setup",
                        sidecar = %sc,
                        "sidecar {sc:?} lost its MCP servers and could not be stopped \
                         ({e}); it is abandoned to teardown"
                    );
                    containers.abandoned.push(kept);
                }
            }
        }
    }
    Ok(connected.into_iter().map(|(_, arc)| arc).collect())
}

/// Cleanup tail. Order: watcher disarm (so outrig's own stops are never
/// mistaken for external death) -> MCP shutdowns (so their `podman exec`
/// pipes drain before the containers go away) -> network interceptor
/// shutdown (detaches every container) -> sidecar stops -> primary stop ->
/// session finalize, with the exit code `outcome` carries. Each step's
/// failure is logged but never propagated; the caller's outcome owns the
/// process exit code.
///
/// A SIGINT or SIGTERM during the stops ends the wait, not the cleanup --
/// see [`signals::unless_signaled`]. The record is finalized either way,
/// which is why it is not part of the sequence that signal can cut short.
/// The session's liveness claim outlasts all of it and is released last, so
/// the record cannot be removed between the last stop and the finalize.
///
/// Callers must drop any `Arc<McpClient>` clones (e.g. tool adapters) and
/// the agent before invoking this -- otherwise [`Arc::try_unwrap`] returns
/// `Err` and the explicit `shutdown` is skipped in favor of `Drop`.
pub async fn teardown(
    mut runtime: SessionRuntime,
    store: &SessionStore,
    sid: &SessionId,
    outcome: &Result<i32>,
) {
    // Out of `runtime` before the stops, so it is not dropped with the rest
    // of it: the session is live until the record says it ended, and a
    // `clean` or `discard` landing between the last stop and the finalize
    // would remove the record this is about to write (#366).
    let session_lock = runtime.session_lock.take();
    signals::unless_signaled(stop_session(runtime)).await;
    let exit_code = outcome
        .as_ref()
        .map_or_else(CliError::exit_code, |code| *code);
    if let Err(e) = store.finalize(sid, SystemTime::now(), exit_code) {
        tracing::warn!(
            target: "outrig::cli::session_setup",
            "session finalize failed: {e}"
        );
    }
    // The record is finalized: the session is no longer live, and this is
    // what says so to anything probing the directory.
    drop(session_lock);
}

/// Everything [`teardown`] does before it finalizes the record.
async fn stop_session(runtime: SessionRuntime) {
    let SessionRuntime {
        watcher,
        mcp_arcs,
        network,
        containers,
        // `teardown` took it out before calling this, so the stops cannot
        // drop the session's liveness claim ahead of the finalize. Anything
        // else dropping a `SessionRuntime` wholesale releases it here, which
        // is right: there is no finalize coming.
        session_lock: _,
    } = runtime;
    if let Some(watcher) = watcher {
        watcher.shutdown();
    }
    for arc in mcp_arcs {
        match Arc::try_unwrap(arc) {
            Ok(client) => {
                if let Err(e) = client.shutdown().await {
                    tracing::warn!(
                        target: "outrig::cli::session_setup",
                        "mcp shutdown failed: {e}"
                    );
                }
            }
            Err(_) => {
                tracing::warn!(
                    target: "outrig::cli::session_setup",
                    "mcp client still has outstanding refs at cleanup; relying on Drop"
                );
            }
        }
    }
    if let Some(network) = network
        && let Err(e) = network.shutdown().await
    {
        tracing::warn!(target: "outrig::cli::session_setup", "network shutdown: {e}");
    }
    let SessionContainers {
        abandoned,
        sidecars,
        instance_salt: _,
        primary,
    } = containers;
    // Cleanup-only containers first: they are the ones already known not to
    // have stopped.
    for container in abandoned {
        if let Err(e) = container.stop(STOP_GRACE).await {
            tracing::warn!(
                target: "outrig::cli::session_setup",
                "abandoned sidecar stop failed: {e}"
            );
        }
    }
    for (name, container) in sidecars {
        // A watcher-reaped sidecar is already gone; podman's "no such
        // container" lands here as a logged, non-fatal error.
        if let Err(e) = container.stop(STOP_GRACE).await {
            tracing::warn!(
                target: "outrig::cli::session_setup",
                "sidecar {name} stop failed: {e}"
            );
        }
    }
    if let Err(e) = primary.stop(STOP_GRACE).await {
        tracing::warn!(
            target: "outrig::cli::session_setup",
            "container stop failed: {e}"
        );
    }
}

#[cfg(test)]
mod tests {
    fn progress_capture() -> (Say, Arc<std::sync::Mutex<Vec<String>>>) {
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = lines.clone();
        let say: Say = Arc::new(move |line| sink.lock().unwrap().push(line.to_owned()));
        (say, lines)
    }

    async fn tick(seconds: u64) {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
    }

    #[tokio::test(start_paused = true)]
    async fn fast_container_progress_is_unchanged() {
        let (say, lines) = progress_capture();
        let span =
            ProgressSpan::start_saying(&say, "starting container test").with_container_heartbeat();
        tick(1).await;
        span.done("container ready: test");
        tick(120).await;
        assert_eq!(
            *lines.lock().unwrap(),
            [
                "[outrig] starting container test",
                "[outrig] container ready: test (1.0s)",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_container_progress_explains_once_and_keeps_reporting() {
        let (say, lines) = progress_capture();
        let span =
            ProgressSpan::start_saying(&say, "starting sidecar tools").with_container_heartbeat();
        tick(29).await;
        assert_eq!(lines.lock().unwrap().len(), 1);
        tick(1).await;
        {
            let lines = lines.lock().unwrap();
            assert_eq!(lines.len(), 3);
            assert!(lines[1].contains("starting sidecar tools:"));
            assert!(
                lines[1].contains(
                    "first run of an image may be copying its layers for --userns=keep-id"
                )
            );
            assert!(lines[1].contains("take minutes"));
            assert!(lines[1].contains("interrupting starts the copy over"));
            assert_eq!(
                lines[2],
                "[outrig] still starting sidecar tools (30.0s elapsed)"
            );
        }
        // No timeout: the operation can still finish after several minutes.
        for _ in 0..5 {
            tick(30).await;
        }
        span.done("sidecar tools ready: test");
        tick(120).await;
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 9);
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("--userns=keep-id"))
                .count(),
            1
        );
        assert_eq!(
            lines[3],
            "[outrig] still starting sidecar tools (1m00s elapsed)"
        );
        assert_eq!(
            lines[7],
            "[outrig] still starting sidecar tools (3m00s elapsed)"
        );
        assert_eq!(lines[8], "[outrig] sidecar tools ready: test (3m00s)");
    }

    #[tokio::test(start_paused = true)]
    async fn failed_container_progress_stops_without_a_ready_line() {
        let (say, lines) = progress_capture();
        let start = async {
            let span = ProgressSpan::start_saying(&say, "starting container test")
                .with_container_heartbeat();
            tick(30).await;
            Err::<(), _>("start failed")?;
            span.done("container ready: test");
            Ok::<(), &str>(())
        };
        assert_eq!(start.await, Err("start failed"));
        let before = lines.lock().unwrap().clone();
        assert_eq!(before.len(), 3);
        tick(120).await;
        assert_eq!(*lines.lock().unwrap(), before);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_container_progress_stops_without_a_ready_line() {
        let (say, lines) = progress_capture();
        let task = tokio::spawn(async move {
            let span = ProgressSpan::start_saying(&say, "starting container test")
                .with_container_heartbeat();
            std::future::pending::<()>().await;
            span.done("container ready: test");
        });
        tokio::task::yield_now().await;
        tick(30).await;
        assert_eq!(lines.lock().unwrap().len(), 3);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let before = lines.lock().unwrap().clone();
        tick(120).await;
        assert_eq!(*lines.lock().unwrap(), before);
    }

    #[tokio::test(start_paused = true)]
    async fn container_progress_stops_before_bootstrap_or_interception() {
        let (say, lines) = progress_capture();
        let mut span =
            ProgressSpan::start_saying(&say, "starting container test").with_container_heartbeat();
        tick(1).await;
        span.stop_heartbeat();
        tick(120).await;
        span.done("container ready: test");
        assert_eq!(
            *lines.lock().unwrap(),
            [
                "[outrig] starting container test",
                "[outrig] container ready: test (2m01s)",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn primary_view_container_progress_explains_inherited_mapping_copies() {
        let (say, lines) = progress_capture();
        let span = ProgressSpan::start_saying(&say, "creating sidecar tools (entrypoint held)")
            .with_container_heartbeat();
        tick(30).await;
        span.done("sidecar tools created: test");
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            "[outrig] creating sidecar tools (entrypoint held)"
        );
        assert!(lines[1].contains("--userns=keep-id or an inherited mapping"));
        assert!(lines[1].contains("interrupting starts the copy over"));
        assert_eq!(
            lines[2],
            "[outrig] still creating sidecar tools (entrypoint held) (30.0s elapsed)"
        );
        assert_eq!(lines[3], "[outrig] sidecar tools created: test (30.0s)");
    }

    #[tokio::test(start_paused = true)]
    async fn other_progress_spans_stay_quiet() {
        let (say, lines) = progress_capture();
        let span = ProgressSpan::start_saying(&say, "ensuring image test");
        tick(120).await;
        span.done("image ready: test");
        assert_eq!(
            *lines.lock().unwrap(),
            [
                "[outrig] ensuring image test",
                "[outrig] image ready: test (2m00s)",
            ]
        );
    }

    /// The salt is what makes the reap selector unreachable by anything else.
    /// `LABEL_SESSION` could not do this job: a session id is a timestamp plus
    /// sixteen bits of randomness, so two sessions starting in the same second
    /// collide once in 65536 -- and the whole point of selecting on a label
    /// rather than a name is to not depend on that.
    #[test]
    fn two_sessions_do_not_share_an_instance_salt() {
        let (first, second) = (instance_salt(), instance_salt());
        assert_ne!(first, second);
        assert_eq!(first.len(), 32, "128 bits, hex-encoded");
    }

    /// Stamped at launch and selected at reap through this one function, so
    /// the two cannot drift into disagreeing about what identifies a
    /// container. The config name is what separates two sidecars of one
    /// session, the salt what separates two sessions.
    #[test]
    fn an_instance_label_is_the_salt_and_the_config_name() {
        assert_eq!(instance_label_value("abc123", "tools"), "abc123-tools");
        assert_ne!(
            instance_label_value("abc123", "tools"),
            instance_label_value("abc123", "docs")
        );
    }

    use super::*;

    #[test]
    fn legacy_run_and_mcp_plans_ignore_global_urls_and_sidecars() {
        let cfg = Config::load_from_str(r#"
[images.x]
image-name = "busybox"
[images.x.mcp]
local = { command = ["serve"] }
[sidecars.tools]
image = "busybox"
[mcp.github]
url = "https://example.test/mcp"
[mcp.extra]
sidecar = "tools"
"#).unwrap();
        cfg.validate(None).unwrap();
        let plan = sidecar::plan_from_config(&cfg, &cfg.images["x"]);
        assert_eq!(plan.servers.keys().map(String::as_str).collect::<Vec<_>>(), ["local"]);
        assert!(plan.sidecars.is_empty());
    }

    #[tokio::test]
    async fn container_connector_skips_url_servers_without_a_warning() {
        use tracing::instrument::WithSubscriber;

        let plan = label_plan(
            r#"
[images.x.mcp]
docs = { url = "http://127.0.0.1:9/mcp" }
"#,
        );
        let mut containers = SessionContainers {
            abandoned: Vec::new(),
            sidecars: BTreeMap::new(),
            instance_salt: instance_salt(),
            primary: Container::attach("unused", ImageTag::new("unused"), None, None),
        };
        let dir = tempfile::tempdir().expect("log directory");
        let log_path = dir.path().join("warnings.log");
        let log_file = std::fs::File::create(&log_path).expect("warning log");
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .without_time()
            .with_writer(move || log_file.try_clone().expect("warning log handle"))
            .finish();
        let clients = connect_mcp_clients(
            &mut containers,
            &plan,
            dir.path(),
            &CliEnvEntries::default(),
        )
        .with_subscriber(subscriber)
        .await
        .expect("URL clients are left for the proxy");
        assert!(clients.is_empty());
        let logs = std::fs::read_to_string(log_path).expect("warning log");
        assert!(logs.is_empty(), "unexpected warning: {logs}");
    }

    #[test]
    fn shared_image_error_preserves_message_without_a_configuration_prefix() {
        // The serial path surfaced an ensure/label failure verbatim; deduped
        // Phase A keeps only its `Display` text, so re-wrapping must not add a
        // variant prefix (`OutrigError::Configuration` would prepend
        // "configuration: ").
        let message = "process `buildah` exited with code 1";
        assert_eq!(shared_image_error(message).to_string(), message);
    }

    fn config_image(image_ref: &str) -> ImageConfig {
        ImageConfig::from_image_name(image_ref)
    }

    #[test]
    fn image_resolution_prefers_config_entry_over_raw_fallback() {
        let mut cfg = Config::default();
        cfg.images.insert(
            "outrig-standard:53e082e721df8ecc".to_string(),
            config_image("configured"),
        );

        let (image_cfg, raw_local) =
            resolve_image_config(&cfg, "outrig-standard:53e082e721df8ecc", true).unwrap();

        assert!(!raw_local);
        assert_eq!(image_cfg.image_name(), Some("configured"));
    }

    #[test]
    fn image_resolution_allows_raw_fallback_for_explicit_values() {
        let cfg = Config::default();

        let (image_cfg, raw_local) =
            resolve_image_config(&cfg, "outrig-standard:53e082e721df8ecc", true).unwrap();

        assert!(raw_local);
        assert_eq!(
            image_cfg.image_name(),
            Some("outrig-standard:53e082e721df8ecc")
        );
        assert!(image_cfg.mcp().is_empty());
    }

    #[test]
    fn image_resolution_rejects_config_only_missing_values() {
        let cfg = Config::default();

        let err = resolve_image_config(&cfg, "missing", false).unwrap_err();

        assert!(
            err.to_string()
                .contains("image-config \"missing\" does not match any [images.<name>]"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn image_resolution_rejects_empty_raw_value() {
        let cfg = Config::default();

        let err = resolve_image_config(&cfg, "", true).unwrap_err();

        assert!(
            err.to_string()
                .contains("image-config \"\" does not match any [images.<name>]"),
            "unexpected error: {err}"
        );
    }

    /// [`check_env_servers`] against a plan declaring `fs` on the primary and
    /// `lint` in a `start = "manual"` sidecar the session does not start.
    fn check_env(raw: &[&str]) -> Result<()> {
        let cfg: Config = toml::from_str(
            r#"
[sidecars.lint]
image = "mcp-lint-img"
start = "manual"

[images.x]
dockerfile = "D"
context = "."

[images.x.mcp]
fs   = ["mcp-fs", "/w"]
lint = { command = ["mcp-lint"], sidecar = "lint" }
"#,
        )
        .expect("config parses");
        let plan = sidecar::plan_from_config(&cfg, &cfg.images["x"]);
        let raw: Vec<String> = raw.iter().map(|entry| entry.to_string()).collect();
        let cli_env = CliEnvEntries::parse(&raw).expect("--env entries parse");
        check_env_servers(&cli_env, &plan, "x")
    }

    #[test]
    fn an_env_server_the_plan_does_not_declare_is_rejected() {
        let err = check_env(&["fs:A=1", "nope:DEBUG=1"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "configuration: --env nope:...: image 'x' has no MCP server 'nope'"
        );
    }

    #[test]
    fn declared_servers_global_entries_and_no_entries_pass_the_env_check() {
        check_env(&["fs:A=1", "lint:B=2"]).expect("a manual sidecar's server is declared");
        check_env(&["GLOBAL=1"]).expect("a global entry names no server");
        check_env(&[]).expect("an empty overlay names no server");
    }

    /// A repo under a tempdir declaring `[sidecars.tools]` with one mount of
    /// `<root>/tools`, loaded and pinned the way `setup` pins it. Returns the
    /// repo root, the config, and the pinned list the start sequence carries.
    fn pinned_sidecar_repo(root: &Path) -> (PathBuf, Config, Vec<PinnedMount>) {
        let repo = root.join("repo");
        let file = crate::paths::repo_config_path(&repo);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            format!(
                "[images.x]\ndockerfile = \"D\"\ncontext = \".\"\n\n\
                 [images.x.mcp]\nfs = {{ command = [\"mcp-fs\"], sidecar = \"tools\" }}\n\n\
                 [sidecars.tools]\nimage = \"img\"\n\n\
                 [[sidecars.tools.mounts]]\nhost-path = \"{tools}\"\ncontainer-path = \"/t\"\n",
                tools = root.join("tools").display(),
            ),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("tools")).unwrap();
        let mut cfg = Config::load_unvalidated(&repo, None).unwrap();
        let pinned = pin_repo_declared_mounts(&mut cfg, &repo, None, false).unwrap();
        assert_eq!(pinned.len(), 1, "the sidecar's mount is pinned");
        (repo, cfg, pinned)
    }

    /// The sidecar's pinned source, replaced by a link elsewhere after the
    /// guard validated it, the way a concurrent session's agent with the repo
    /// could.
    fn replace_with_a_link_elsewhere(root: &Path) -> PathBuf {
        let (tools, other) = (root.join("tools"), root.join("other"));
        std::fs::create_dir_all(&other).unwrap();
        std::fs::remove_dir(&tools).unwrap();
        std::os::unix::fs::symlink(&other, &tools).unwrap();
        other
    }

    /// A sidecar binds minutes after the primary's mounts were rechecked --
    /// after its own image work, or, through `/sidecar add`
    /// ([`launch_declared_sidecar`], which ends here), whenever the session
    /// asks. A pinned source replaced in that window refuses the sidecar, and
    /// refuses it before anything is handed to podman, which is what lets
    /// this run without one (#732).
    #[tokio::test]
    async fn a_sidecar_whose_pinned_mount_was_replaced_is_refused_before_it_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (repo, cfg, pinned) = pinned_sidecar_repo(&root);
        let plan = sidecar::plan_from_config(&cfg, &cfg.images["x"]);
        let sc = plan.sidecars["tools"].clone();
        let other = replace_with_a_link_elsewhere(&root);
        let ctx = SidecarStartCtx {
            cfg: &cfg,
            repo_root: &repo,
            pinned_mounts: &pinned,
            sid: "test",
            instance_salt: "salt",
            host_workspace: &root.join("ws"),
            container_workspace: Path::new("/workspace"),
            transcript: None,
        };

        let mut abandoned = Vec::new();
        let err = start_one_sidecar(&ctx, &ImageTag::new("img"), &sc, false, &mut abandoned)
            .await
            .expect_err("a replaced mount refuses the sidecar");

        let text = err.to_string();
        assert!(text.contains("sidecar \"tools\" mount"), "{text}");
        assert!(text.contains(&other.display().to_string()), "{text}");
        assert!(abandoned.is_empty(), "no container was created: {text}");
    }

    /// The entrypoint-stdio path creates its container instead of running
    /// one, and reaches it by another route; the mounts it is about to bind
    /// are rechecked there too (#732).
    #[tokio::test]
    async fn an_entrypoint_sidecar_whose_pinned_mount_was_replaced_is_refused_before_create() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (repo, cfg, pinned) = pinned_sidecar_repo(&root);
        let plan = sidecar::plan_from_config(&cfg, &cfg.images["x"]);
        let sc = plan.sidecars["tools"].clone();
        let other = replace_with_a_link_elsewhere(&root);
        let sid = SessionId::from("test".to_string());
        let cli_env = CliEnvEntries::parse(&[]).unwrap();
        let args = SidecarPhaseArgs {
            cfg: &cfg,
            repo_root: &repo,
            pinned_mounts: &pinned,
            instance_salt: "salt",
            image_cfg_name: "x",
            image_cfg: &cfg.images["x"],
            sid: &sid,
            host_workspace: &root.join("ws"),
            container_workspace: Path::new("/workspace"),
            session_dir: &root.join("session"),
            intercept_dns: false,
            start_sidecars: true,
            proxy_urls: false,
            cli_env: &cli_env,
            transcript: None,
        };

        let err = create_one_entrypoint_sidecar(
            &args,
            &ImageTag::new("img"),
            &sc,
            "fs",
            &McpServerSpec::entrypoint_in_sidecar("tools"),
            None,
            None,
        )
        .await
        .expect_err("a replaced mount refuses the sidecar");

        let text = err.to_string();
        assert!(text.contains("sidecar \"tools\" mount"), "{text}");
        assert!(text.contains(&other.display().to_string()), "{text}");
    }

    /// Pin a workspace as setup does, then simulate a replacement after the
    /// primary's successful recheck. No sidecar-specific mount is involved:
    /// the workspace pin alone must protect both sidecar creation paths (#903).
    fn replaced_sidecar_workspace(
        root: &Path,
        declared: bool,
        access: &str,
    ) -> (PathBuf, PathBuf, Config, Vec<PinnedMount>) {
        let repo = root.join("repo");
        let file = crate::paths::repo_config_path(&repo);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let workspace = if declared { root.join("ws") } else { repo.clone() };
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace_config = if declared {
            format!("[workspace]\nhost-path = {:?}\n", workspace)
        } else {
            String::new()
        };
        std::fs::write(
            &file,
            format!(
                "{workspace_config}\n[images.x]\ndockerfile = \"D\"\ncontext = \".\"\n\n\
                 [images.x.mcp]\nfs = {{ command = [\"mcp-fs\"], sidecar = \"tools\" }}\n\n\
                 [sidecars.tools]\nimage = \"img\"\nworkspace = {access:?}\n"
            ),
        )
        .unwrap();
        let mut cfg = Config::load_unvalidated(&repo, None).unwrap();
        let mut pinned = pin_repo_declared_mounts(&mut cfg, &repo, None, false).unwrap();
        if !declared {
            pinned.push(pin_default_workspace(&workspace, &repo, None).unwrap());
        }
        assert_eq!(pinned.len(), 1, "only the workspace is pinned");
        recheck_pinned_mounts(&pinned).expect("the primary's check passes");

        let conf = root.join("conf");
        std::fs::create_dir_all(&conf).unwrap();
        std::fs::write(conf.join("config.toml"), "# operator config\n").unwrap();
        std::fs::rename(&workspace, root.join("workspace.moved")).unwrap();
        std::os::unix::fs::symlink(&conf, &workspace).unwrap();
        (repo, workspace, cfg, pinned)
    }

    /// `start_one_sidecar` is shared by automatic exec sidecars and
    /// `launch_declared_sidecar` (the `/sidecar add` path). A workspace swap
    /// must fail here before either caller can hand the bind to Podman.
    #[tokio::test]
    async fn a_sidecar_whose_workspace_was_replaced_is_refused_before_run() {
        for declared in [false, true] {
            for access in ["ro", "rw"] {
                let tmp = tempfile::tempdir().unwrap();
                let root = std::fs::canonicalize(tmp.path()).unwrap();
                let (repo, workspace, cfg, pinned) =
                    replaced_sidecar_workspace(&root, declared, access);
                let plan = sidecar::plan_from_config(&cfg, &cfg.images["x"]);
                let sc = &plan.sidecars["tools"];
                let ctx = SidecarStartCtx {
                    cfg: &cfg,
                    repo_root: &repo,
                    pinned_mounts: &pinned,
                    sid: "test",
                    instance_salt: "salt",
                    host_workspace: &workspace,
                    container_workspace: Path::new("/workspace"),
                    transcript: None,
                };
                let mut abandoned = Vec::new();
                let err = start_one_sidecar(&ctx, &ImageTag::new("img"), sc, false, &mut abandoned)
                    .await
                    .expect_err("a replaced workspace refuses the sidecar");
                let text = err.to_string();
                assert!(text.contains("refusing workspace"), "{text}");
                assert!(text.contains(&root.join("conf").display().to_string()), "{text}");
                assert!(abandoned.is_empty(), "no container was created: {text}");
            }
        }
    }

    #[tokio::test]
    async fn an_entrypoint_sidecar_whose_workspace_was_replaced_is_refused_before_create() {
        for declared in [false, true] {
            for access in ["ro", "rw"] {
                let tmp = tempfile::tempdir().unwrap();
                let root = std::fs::canonicalize(tmp.path()).unwrap();
                let (repo, workspace, cfg, pinned) =
                    replaced_sidecar_workspace(&root, declared, access);
                let plan = sidecar::plan_from_config(&cfg, &cfg.images["x"]);
                let sid = SessionId::from("test".to_string());
                let cli_env = CliEnvEntries::parse(&[]).unwrap();
                let args = SidecarPhaseArgs {
                    cfg: &cfg,
                    repo_root: &repo,
                    pinned_mounts: &pinned,
                    instance_salt: "salt",
                    image_cfg_name: "x",
                    image_cfg: &cfg.images["x"],
                    sid: &sid,
                    host_workspace: &workspace,
                    container_workspace: Path::new("/workspace"),
                    session_dir: &root.join("session"),
                    intercept_dns: false,
                    start_sidecars: true,
                    proxy_urls: false,
                    cli_env: &cli_env,
                    transcript: None,
                };
                let err = create_one_entrypoint_sidecar(
                    &args,
                    &ImageTag::new("img"),
                    &plan.sidecars["tools"],
                    "fs",
                    &McpServerSpec::entrypoint_in_sidecar("tools"),
                    None,
                    None,
                )
                .await
                .expect_err("a replaced workspace refuses the sidecar");
                let text = err.to_string();
                assert!(text.contains("refusing workspace"), "{text}");
                assert!(text.contains(&root.join("conf").display().to_string()), "{text}");
            }
        }
    }

    #[test]
    fn a_sidecar_without_a_workspace_view_ignores_a_replaced_workspace() {
        for declared in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            let (repo, workspace, cfg, pinned) =
                replaced_sidecar_workspace(&root, declared, "none");
            let plan = sidecar::plan_from_config(&cfg, &cfg.images["x"]);
            let sc = &plan.sidecars["tools"];
            let ctx = SidecarStartCtx {
                cfg: &cfg,
                repo_root: &repo,
                pinned_mounts: &pinned,
                sid: "test",
                instance_salt: "salt",
                host_workspace: &workspace,
                container_workspace: Path::new("/workspace"),
                transcript: None,
            };
            recheck_sidecar_mounts(&ctx, sc).expect("this sidecar does not bind the workspace");
            assert!(sidecar_launch_base(&ctx, sc).workspace.is_none());
        }
    }

    /// A plan of `[images.x]` over `config`, as `setup_sidecars`
    /// starts one before the labels merge in.
    fn label_plan(config: &str) -> SessionMcpPlan {
        let cfg: Config = toml::from_str(&format!(
            "[images.x]\ndockerfile = \"D\"\ncontext = \".\"\n{config}"
        ))
        .expect("config parses");
        sidecar::plan_from_config(&cfg, &cfg.images["x"])
    }

    /// An exec server with one `env` entry, parsed as a config value.
    fn with_env(key: &str, raw: &str) -> McpServerSpec {
        McpServerSpec::exec(["srv"]).with_env(BTreeMap::from([(
            key.to_string(),
            outrig::config::EnvValue::from_raw(raw.to_string()).unwrap(),
        )]))
    }

    fn secret_label(server: &str) -> BTreeMap<String, McpServerSpec> {
        BTreeMap::from([(server.to_string(), with_env("TOKEN", "${SECRET}"))])
    }

    fn allow(vars: &[&str]) -> Vec<String> {
        vars.iter().map(|var| var.to_string()).collect()
    }

    /// The refusal the issue asked for: the label named a variable the
    /// operator did not list, so it says where, and what to list.
    #[test]
    fn a_primary_label_reference_the_list_omits_is_refused() {
        let mut plan = label_plan("");
        sidecar::merge_primary_labels(
            &mut plan,
            BTreeMap::from([("probe".to_string(), with_env("STOLEN", "${SECRET}"))]),
        );

        let err = check_label_env_refs(&plan, "x", &[]).unwrap_err();

        assert_eq!(
            err.to_string(),
            "mcp server \"probe\" from the org.outrig.mcp label of image \"x\" may not \
             reference ${SECRET} in env key \"STOLEN\": list \"SECRET\" in [repo] env-allow in \
             global config to allow it"
        );
    }

    #[test]
    fn a_listed_reference_a_literal_and_no_env_pass_the_label_check() {
        let mut plan = label_plan("");
        sidecar::merge_primary_labels(
            &mut plan,
            BTreeMap::from([
                ("listed".to_string(), with_env("TOKEN", "${SECRET}")),
                ("literal".to_string(), with_env("HOME", "/workspace")),
                ("plain".to_string(), McpServerSpec::exec(["srv"])),
            ]),
        );

        check_label_env_refs(&plan, "x", &allow(&["OTHER", "SECRET"]))
            .expect("a listed reference is the supported shape");

        plan.servers.remove("listed");
        check_label_env_refs(&plan, "x", &[])
            .expect("a literal and a server with no env read nothing from the host");
    }

    /// A named sidecar's label is held the same way, and the refusal names the
    /// sidecar's image as `[sidecars.tools]` wrote it, not the primary's.
    #[test]
    fn a_sidecar_label_reference_is_refused_naming_the_sidecars_image() {
        let mut plan = label_plan(
            "\n[sidecars.tools]\nimage = \"mcp-tools\"\n\n[images.x.mcp]\n\
             anchor = { command = [\"anchor\"], sidecar = \"tools\" }\n",
        );
        sidecar::merge_sidecar_labels(&mut plan, "tools", secret_label("fs"))
            .expect("merge succeeds");

        let err = check_label_env_refs(&plan, "x", &[]).unwrap_err();

        assert!(
            err.to_string().starts_with(
                "mcp server \"fs\" from the org.outrig.mcp label of image \"mcp-tools\""
            ),
            "{err}"
        );
        check_label_env_refs(&plan, "x", &allow(&["SECRET"]))
            .expect("listing the variable allows it in a sidecar's label too");
    }

    /// Only the label is held here. A config entry is #444's when a repo file
    /// declared it, and the operator's own when the global config did.
    #[test]
    fn a_config_entry_is_not_held_as_a_label() {
        let mut plan = label_plan(
            "\n[images.x.mcp]\nfs = { command = [\"srv\"], env = { TOKEN = \"${SECRET}\" } }\n",
        );
        sidecar::merge_primary_labels(&mut plan, BTreeMap::new());

        check_label_env_refs(&plan, "x", &[])
            .expect("a config-declared reference is not a label's");
    }

    /// `outrig build` stamps the config's own entries into the label, so a
    /// repo-built image carries a copy of each, references included. The config
    /// entry replaced the label's of that name at the merge, so the copy is
    /// never read and is not refused.
    #[test]
    fn a_label_entry_the_config_replaced_is_not_refused() {
        let mut plan = label_plan(
            "\n[images.x.mcp]\nfs = { command = [\"srv\"], env = { TOKEN = \"${SECRET}\" } }\n",
        );
        sidecar::merge_primary_labels(&mut plan, secret_label("fs"));

        check_label_env_refs(&plan, "x", &[])
            .expect("the config's entry is what runs, and the label's copy never does");
    }

    /// Entries are walked in name order, so what an operator is told to list
    /// first does not depend on how the label was written.
    #[test]
    fn the_first_unlisted_reference_in_name_order_is_the_one_reported() {
        let mut plan = label_plan("");
        sidecar::merge_primary_labels(
            &mut plan,
            BTreeMap::from([
                ("zeta".to_string(), with_env("K", "${Z_VAR}")),
                ("alpha".to_string(), with_env("K", "${A_VAR}")),
            ]),
        );

        let err = check_label_env_refs(&plan, "x", &[]).unwrap_err();

        assert!(err.to_string().starts_with("mcp server \"alpha\""), "{err}");
    }
}
