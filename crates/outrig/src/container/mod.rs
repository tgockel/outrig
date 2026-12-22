//! Container lifecycle: start, stop, cleanup.
//!
//! Wraps `podman run`/`podman stop`/`podman rm` so callers get a typed
//! [`Container`] handle instead of poking podman directly. Cleanup is
//! defended in four layers, in order of preference:
//!
//! 1. [`Container::stop`] -- explicit teardown on the happy path.
//! 2. The start guard (`NameGuard`) -- covers the window between a name being
//!    chosen and a `Container` existing to own what podman made, which is the
//!    window `Drop` cannot see because there is no handle in it yet.
//! 3. [`Drop`] -- best-effort detached `podman rm -f` if a `Container`
//!    falls out of scope without `stop` being called (e.g. a future was
//!    cancelled, an `?` propagated past the handle).
//! 4. The panic sweep -- last-resort replay of every outstanding attempt's
//!    removal when a panic is ending the process: [`with_panic_sweep`] once
//!    the panic has unwound out of `main`'s body, or [`install_panic_hook`] at
//!    the panic site in a `panic = "abort"` build, where `Drop` never runs.
//!
//! All four select the container by the per-attempt `org.outrig.attempt` label
//! rather than by the name that was asked for. A name is a request and podman
//! can grant it again; only the label is one attempt's alone. `NameGuard`
//! carries the argument in full.

pub(crate) mod ctr_log;
pub mod embedded;
pub mod enter;
mod namespace;
mod pause;
pub mod sidecar;
mod userdb;

pub(crate) use ctr_log::CtrLog;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex, OnceLock};

use std::time::Duration;
use tokio::sync::OnceCell;

use nix::unistd::{Gid, Group, Uid, User};
use serde_json::Value;
use tokio::process::Child;

use crate::config::{
    CapabilityProfile, MountAccess, PRIMARY_VIEW_ADDED_CAPS, ResolvedEnvValue,
    canonical_capability_name, fold_container_path,
};
use crate::engine_env;
use crate::error::{OutrigError, Result};
use crate::image::{ImageId, ImageTag, image_id};
use crate::proc_pin::ProcPin;
use crate::process::{self, Cmd, Transcript};
use crate::supervise::Reissue;

/// Maximum `_`-suffix retries before bootstrap gives up.
const BOOTSTRAP_RETRIES: usize = 10;

/// Marks the container that one `Container::start_named` or
/// `create_initialized` attempt asked podman to create.
///
/// Cleanup filters on this with `podman rm --filter`, which arrived in podman
/// 4.3 (it is absent from 4.2's `podman-rm` man page and present in 4.3's). Its value is fresh per
/// attempt; see [`NameGuard`] for why cleanup is scoped to it and not to the
/// container name.
const ATTEMPT_LABEL: &str = "org.outrig.attempt";

/// Length of the container id podman prints from a `create` or a detached
/// `run`: a full sha256, in lowercase hex. Anything else is not an id.
const PODMAN_ID_LEN: usize = 64;

/// Floor on the budget [`Container::stop`] gives its removal client.
///
/// `stop`'s `grace` is what podman waits for the *container's* processes, and
/// zero is a legitimate value there -- "do not wait, kill now". The removal
/// that follows is a different command with a different job, so a zero grace
/// must not silently reduce it to no attempt at all.
///
/// Calibrated to separate *wedged* from *slow*, and deliberately far to the
/// slow side. A healthy `podman rm -f` returns in well under a second, but a
/// loaded machine -- a parallel test suite, a busy engine -- can stretch that
/// by an order of magnitude without anything being wrong, and cutting the
/// client short there trades a hang that was not happening for a removal that
/// has to be retried. The bound exists for the client that will never return.
const MIN_REMOVAL_BUDGET: Duration = Duration::from_secs(30);

/// Outstanding last-resort cleanup obligations, keyed by the attempt token
/// that scopes each one.
///
/// **The key is the obligation's identity and the value is never a selector.**
/// A token is minted fresh per [`NameGuard::reserve`], so two starts that ask
/// for one name are two entries and discharging either leaves the other's
/// obligation standing -- which a set of names could not express, and did not:
/// one `untrack` used to cancel every concurrent reservation of that name.
///
/// The name is kept for [`is_tracked`] and for diagnostics. Building a removal
/// out of it would be the defect this keying exists to close, which is why the
/// sweep goes through [`removal_by_attempt`] and cannot see it.
static TRACKED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

#[derive(Debug)]
pub struct Container {
    name: String,
    image_tag: ImageTag,
    host_workspace: PathBuf,
    container_workspace: PathBuf,
    uid: u32,
    gid: u32,
    /// In-container user name resolved by [`Container::bootstrap_user`].
    /// `None` until bootstrap has run.
    user_name: Option<String>,
    /// In-container home directory of that user, resolved by
    /// [`Container::bootstrap_user`]: the `HOME` of every exec. `None` until
    /// bootstrap has run.
    home: Option<String>,
    /// In-container group name resolved by [`Container::bootstrap_user`].
    /// `None` until bootstrap has run.
    group_name: Option<String>,
    transcript: Option<Transcript>,
    ownership: ContainerOwnership,
    /// Whether the interceptor's resolver was baked in at `podman create`
    /// (`--dns` flags). [`NetworkInterceptor::attach`] skips its exec-based
    /// resolv.conf install for such containers -- necessarily, since a
    /// created-but-not-started container cannot be exec'd.
    ///
    /// [`NetworkInterceptor::attach`]: crate::network::NetworkInterceptor::attach
    dns_preconfigured: bool,
    /// Launched holding `CAP_NET_ADMIN` ([`ContainerCapabilities::grants_net_admin`]),
    /// which [`NetworkInterceptor::attach`] refuses. `false` for a container
    /// outrig only borrowed.
    ///
    /// [`NetworkInterceptor::attach`]: crate::network::NetworkInterceptor::attach
    net_admin: bool,
    /// A hold on the init process, cached by [`Container::pinned`] after the
    /// first `podman inspect`. The number alone would not do: it is handed out
    /// again once the container is gone, and this refers to the process that
    /// held it when the engine named it, and to nothing after that.
    pid: OnceCell<Arc<ProcPin>>,
    /// The engine's id for the image this container is running, cached by
    /// [`Container::image_id`] after the first `podman inspect`.
    ///
    /// `image_tag` is what the container was *asked* for, and a tag is a
    /// pointer: a pull can move `registry/x:latest` while this container goes
    /// on running the image it started from. The id names that image for as
    /// long as it exists, so every read of what the running image declares
    /// goes through this. Like the PID it cannot go stale -- a container's
    /// image is fixed at creation.
    image_id: OnceCell<ImageId>,
    /// The engine's own id for this container, from the `create`/`run` that
    /// made it. `None` for a container outrig only borrowed, which it never
    /// stops.
    ///
    /// A name is a request and can be granted again; an id is the engine's and
    /// is never handed out twice. Anything this handle does *to* the container
    /// goes through the id, so a handle kept for a retry -- which is the whole
    /// point of [`stop_or_keep`](Self::stop_or_keep) -- cannot act on whatever
    /// holds the name by the time that retry runs.
    id: Option<ContainerId>,
    /// Where an entrypoint-stdio container's output is also written, for a
    /// failed start whose stderr the attach stream did not carry. Set by
    /// [`Container::create_initialized`]; `None` for every other container,
    /// and for one that was created where no log could be made.
    ctr_log: Option<CtrLog>,
    /// Owns the idle helper bind source through held startup and teardown.
    pause_helper: Option<pause::Helper>,
    /// Stands in for the engine call whose rendering contains the fragment,
    /// first match winning, so a test can wedge the stop or the removal in
    /// particular and hold the other one still, or answer an inspect as a
    /// podman that is not installed here would. Every call path this covers
    /// ends at a `podman` a test cannot install.
    #[cfg(test)]
    engine_override: Vec<(&'static str, Cmd)>,
    /// How long each bounded engine call gets. `None` is the real budget,
    /// which is tens of seconds -- too long to wait out in a test, and not
    /// something a paused clock can help with, since a bounded call waiting on
    /// a real child leaves the runtime idle and every deadline in the test
    /// fires at once.
    #[cfg(test)]
    engine_budget: Option<Duration>,
    /// The attempt token stamped on this container at creation, for a removal
    /// that has to name it after the fact. `None` for an attached container,
    /// which is nobody's here to remove. See [`removal_cmd`].
    attempt: Option<String>,
    disposed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerOwnership {
    Owned,
    Attached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerInspect {
    pub image_tag: ImageTag,
    pub running: bool,
}

/// A cut's owned commands address the immutable container selector, never a reusable name.
#[derive(Clone)]
pub(crate) struct ContainerFreezer {
    pause: Cmd,
    unpause: Cmd,
    transcript: Option<Transcript>,
    budget: Duration,
}
impl ContainerFreezer {
    pub(crate) async fn pause(&self) -> Result<()> {
        self.run("pause").await
    }
    pub(crate) async fn resume(&self) -> Result<()> {
        self.run("unpause").await
    }
    async fn run(&self, verb: &'static str) -> Result<()> {
        let cmd = if verb == "pause" {
            &self.pause
        } else {
            &self.unpause
        };
        let ran = process::try_capture_logged_until(
            cmd.clone(),
            "podman",
            self.transcript.as_ref(),
            process::Termination::Kill,
            tokio::time::sleep(self.budget),
        )
        .await;
        match classify_engine_call(cmd, ran) {
            EngineOutcome::Done => Ok(()),
            EngineOutcome::TimedOut => Err(cmd.canceled_error()),
            EngineOutcome::Failed(error) => Err(error),
        }
    }
}

/// Podman container label carrying the owning session id. Set on every
/// session-owned container (primary and sidecars) so `outrig clean` can sweep
/// strays even when the session record is lost.
pub const LABEL_SESSION: &str = "org.outrig.session";

/// Podman container label carrying a sidecar's config name. Set only on
/// sidecar containers.
pub const LABEL_SIDECAR: &str = "org.outrig.sidecar";

/// The canonical sidecar container name, `outrig-<sid>-<sc>`. Load-bearing:
/// the watcher reaps by it, session records store it, and `/sidecar list`
/// looks containers up by it -- every producer must use this one scheme.
pub fn sidecar_container_name(session_suffix: &str, sidecar: &str) -> String {
    format!("outrig-{session_suffix}-{sidecar}")
}

/// Where `outrig-enter` grafts the sidecar's own rootfs -- its `--graft`, and
/// the prefix OutRig applies to image-supplied program paths.
pub const PRIMARY_VIEW_GRAFT: &str = "/mnt";
/// Bind target for the primary's `/proc/<pid>/ns` directory; the launcher's
/// `--ns-file` is this plus [`PRIMARY_VIEW_NS_FILE`].
pub const PRIMARY_VIEW_NS_MOUNT: &str = "/target-ns";
/// The mount-namespace entry inside a `/proc/<pid>/ns` directory. The launcher
/// joins `<PRIMARY_VIEW_NS_MOUNT>/<this>`. It renders `mnt`, which is *not*
/// [`PRIMARY_VIEW_GRAFT`] (`/mnt`) despite the coincidence -- this is the nsfs
/// file named `mnt`, that is the graft directory.
pub const PRIMARY_VIEW_NS_FILE: &str = "mnt";
/// Bind target for the materialized launcher, and its `--entrypoint`.
pub const PRIMARY_VIEW_HELPER_MOUNT: &str = "/outrig-enter";

/// Inputs for a `view = "primary"` sidecar: which primary it joins and the
/// launcher to bind in. Present only on that placement mode. It swaps
/// `--userns=keep-id` for `--userns=container:<primary>`, adds
/// `CAP_SYS_ADMIN`/`CAP_SYS_PTRACE`, binds the primary's nsfs directory and the
/// launcher (both plain `:ro`, never SELinux-relabeled), sets
/// `--entrypoint /outrig-enter`, and gives the payload a `HOME` it can write.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PrimaryView {
    /// Primary container name, for `--userns=container:<name>`.
    pub primary_container: String,
    /// Primary init PID, for `-v /proc/<pid>/ns:/target-ns:ro`.
    pub primary_pid: u32,
    /// Host path of the materialized `outrig-enter`, bound read-only.
    pub helper_host: PathBuf,
    /// `HOME` for the payload, from [`Container::home_dir`]. The image's own
    /// `HOME` is a home for the user the image expects to run as -- usually
    /// root, and `/root` is `0700` -- while the payload runs as the session
    /// user. Nothing else corrects it: an entrypoint host skips the exec that
    /// carries `HOME` everywhere else.
    pub payload_home: String,
}

impl PrimaryView {
    /// Join the namespaces of `primary_container`, whose init runs as
    /// `primary_pid`, using the `outrig-enter` helper at `helper_host`, with
    /// the payload's `HOME` set to `payload_home` -- [`Container::home_dir`]
    /// of the primary, so the two placements name the same directory.
    pub fn new(
        primary_container: impl Into<String>,
        primary_pid: u32,
        helper_host: impl Into<PathBuf>,
        payload_home: impl Into<String>,
    ) -> Self {
        Self {
            primary_container: primary_container.into(),
            primary_pid,
            helper_host: helper_host.into(),
            payload_home: payload_home.into(),
        }
    }
}

/// Complete inputs for a `podman run`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerLaunchSpec {
    pub workspace: Option<ContainerWorkspace>,
    pub mounts: Vec<ContainerMount>,
    pub capabilities: ContainerCapabilities,
    /// Host device nodes to pass through, one `--device=<path>` each.
    pub devices: Vec<String>,
    /// Whether to apply `--security-opt=no-new-privileges`.
    pub no_new_privileges: bool,
    /// Paths to exclude from podman's default masking, one
    /// `--security-opt=unmask=<path>` each.
    pub unmask: Vec<String>,
    pub labels: BTreeMap<String, String>,
    /// Set for a `view = "primary"` sidecar; drives the namespace-joining
    /// flags. `None` is every other container.
    pub primary_view: Option<PrimaryView>,
}

/// Hand-written rather than derived so that `no_new_privileges` defaults to
/// `true` -- a derived `Default` would hand back `false` and silently drop the
/// hardening flag from every caller that starts from `::default()`.
impl Default for ContainerLaunchSpec {
    fn default() -> Self {
        Self {
            workspace: None,
            mounts: Vec::new(),
            capabilities: ContainerCapabilities::default(),
            devices: Vec::new(),
            no_new_privileges: true,
            unmask: Vec::new(),
            labels: BTreeMap::new(),
            primary_view: None,
        }
    }
}

impl ContainerLaunchSpec {
    pub fn workspace(host: impl Into<PathBuf>, container: impl Into<PathBuf>) -> Self {
        Self {
            workspace: Some(ContainerWorkspace::new(
                host,
                container,
                MountAccess::ReadWrite,
            )),
            ..Self::default()
        }
    }
}

/// `env` as a caller's plain strings: each entry a literal, passed and shown as
/// written.
fn literal_env(env: BTreeMap<String, String>) -> BTreeMap<String, ResolvedEnvValue> {
    env.into_iter()
        .map(|(key, value)| (key, ResolvedEnvValue::literal(value)))
        .collect()
}

/// `env` for a `Debug` impl: a reference's entry as the reference.
fn shown_env(env: &BTreeMap<String, ResolvedEnvValue>) -> BTreeMap<&str, String> {
    env.iter()
        .map(|(key, value)| {
            let shown = engine_env::shown_value(value.value(), Some(value.source()));
            (key.as_str(), shown)
        })
        .collect()
}

/// Complete inputs for a `podman create` + `podman init`, the pair
/// [`Container::create_initialized`] runs. One struct rather than a parameter
/// list because this call has already grown a parameter once, and every knob
/// podman's create step accepts but its run step does not lands here.
#[derive(Clone)]
#[non_exhaustive]
pub struct ContainerCreateOptions {
    /// Image to create the container from.
    pub image: ImageTag,
    /// Mounts, capabilities, labels -- everything a `podman run` would take.
    pub launch: ContainerLaunchSpec,
    /// Container name, also the handle's identity for tracking and teardown.
    pub name: String,
    /// Where podman's own stdout/stderr is recorded, if anywhere.
    pub transcript: Option<Transcript>,
    /// Becomes `--env` flags on the create. There is no later exec to carry
    /// them, so an entrypoint-stdio server's environment has to be baked in
    /// here. An entry resolved from a `${VAR}` reference is passed by name and
    /// shown as the reference; any other is passed and shown as written.
    /// [`ResolvedEnvValue::value`] reads an entry back as a string.
    pub env: BTreeMap<String, ResolvedEnvValue>,
    /// Bakes the interceptor's loopback resolver in via `--dns`. The
    /// exec-based resolv.conf install is impossible before start.
    pub intercept_dns: bool,
    /// Trailing argv the image's `ENTRYPOINT` receives.
    pub args: Vec<String>,
}

/// `env` as every diagnostic shows it: a `${VAR}` entry as the reference.
impl fmt::Debug for ContainerCreateOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContainerCreateOptions")
            .field("image", &self.image)
            .field("launch", &self.launch)
            .field("name", &self.name)
            .field("transcript", &self.transcript)
            .field("env", &shown_env(&self.env))
            .field("intercept_dns", &self.intercept_dns)
            .field("args", &self.args)
            .finish()
    }
}

impl ContainerCreateOptions {
    /// Create `image` as a container named `name`, applying `launch`. The
    /// remaining knobs default to empty / off; `with_*` sets them.
    pub fn new(image: ImageTag, launch: ContainerLaunchSpec, name: impl Into<String>) -> Self {
        Self {
            image,
            launch,
            name: name.into(),
            transcript: None,
            env: BTreeMap::new(),
            intercept_dns: false,
            args: Vec::new(),
        }
    }

    /// Record podman's output to `transcript`. Takes an `Option` rather than a
    /// bare `Transcript` because every producer has one -- as
    /// [`Container::start_named`]'s own parameter does.
    pub fn with_transcript(mut self, transcript: Option<Transcript>) -> Self {
        self.transcript = transcript;
        self
    }

    /// Set the environment baked into the create, each value passed to
    /// podman and shown as written.
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = literal_env(env);
        self
    }

    /// Set the environment baked into the create from resolved config values,
    /// as [`ExecOptions::with_resolved_env`] does for an exec.
    pub fn with_resolved_env(mut self, env: BTreeMap<String, ResolvedEnvValue>) -> Self {
        self.env = env;
        self
    }

    /// Point the container's resolver at the interceptor.
    pub fn with_intercept_dns(mut self, intercept_dns: bool) -> Self {
        self.intercept_dns = intercept_dns;
        self
    }

    /// Set the trailing argv for the image's `ENTRYPOINT`.
    pub fn with_args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }
}

/// Everything an exec takes besides its argv -- the counterpart of
/// [`ContainerCreateOptions`] on the `podman exec` path, and a struct for the
/// same reason: the environment was the only knob until the working directory
/// joined it, and each further one would otherwise be another parameter on
/// four published methods.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct ExecOptions {
    /// Added to the environment podman already sets up (`HOME` plus the
    /// mapped user and group). `BTreeMap` order makes the argv deterministic.
    /// An entry resolved from a `${VAR}` reference is passed by name and shown
    /// as the reference; any other is passed and shown as written.
    /// [`ResolvedEnvValue::value`] reads an entry back as a string.
    pub env: BTreeMap<String, ResolvedEnvValue>,
    /// Becomes `--workdir <path>`. `None` emits no flag, leaving the
    /// container's configured working directory -- which is the image's
    /// `WORKDIR` only when the launch did not override it. A workspace-backed
    /// launch does override it: the run sets `-w` to the workspace's container
    /// path, so an unset exec runs in the *workspace*, on the host-mounted
    /// checkout. This is what every exec did before the
    /// knob existed; set it explicitly if a relative or destructive command
    /// must not land there.
    pub workdir: Option<PathBuf>,
}

/// `env` as every diagnostic shows it: a `${VAR}` entry as the reference.
impl fmt::Debug for ExecOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecOptions")
            .field("env", &shown_env(&self.env))
            .field("workdir", &self.workdir)
            .finish()
    }
}

impl ExecOptions {
    /// An exec that adds nothing to podman's own environment and runs in the
    /// container's configured working directory; `with_*` sets each knob. See
    /// [`ExecOptions::workdir`] for what that directory actually is -- with a
    /// workspace mounted it is the workspace, not the image's `WORKDIR`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the environment added to the exec, each value passed to podman
    /// and shown as written.
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = literal_env(env);
        self
    }

    /// Set the environment added to the exec from resolved config values. A
    /// value resolved from a `${VAR}` reference reaches podman as a bare
    /// `--env KEY`, with the value in podman's own environment rather than on
    /// its command line, and every diagnostic shows it as `KEY=${VAR}`. A key
    /// podman itself reads, or one that is not a plain variable name, keeps
    /// its value on the command line, still shown as the reference. The `env`
    /// of another options object goes here as it is, which keeps each
    /// reference.
    pub fn with_resolved_env(mut self, env: BTreeMap<String, ResolvedEnvValue>) -> Self {
        self.env = env;
        self
    }

    /// Run the command in `workdir` rather than the container's configured
    /// working directory. The path is the container's, not the host's, and
    /// outrig does not check that it exists -- a missing directory is podman's
    /// to report, and probing for it would cost an extra exec on every call.
    pub fn with_workdir(mut self, workdir: impl Into<PathBuf>) -> Self {
        self.workdir = Some(workdir.into());
        self
    }
}

/// Primary workspace mount. When present, this also sets `-w`. The session's
/// own container mounts it read-write; sidecars may take a read-only view.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerWorkspace {
    pub host: PathBuf,
    pub container: PathBuf,
    pub access: MountAccess,
}

impl ContainerWorkspace {
    /// Mount `host` as the workspace at `container`.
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

/// Extra bind mount. These do not affect the container working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerMount {
    pub host: PathBuf,
    pub container: PathBuf,
    pub access: MountAccess,
    /// Whether other containers bind the same source at the same time. Under
    /// SELinux a shared source is relabeled `,z`, which every container may
    /// read, rather than `,Z`, which locks it to this one.
    pub(crate) shared: bool,
}

impl ContainerMount {
    /// Bind `host` at `container`.
    pub fn new(
        host: impl Into<PathBuf>,
        container: impl Into<PathBuf>,
        access: MountAccess,
    ) -> Self {
        Self {
            host: host.into(),
            container: container.into(),
            access,
            shared: false,
        }
    }

    /// Bind `host` read-only at `container`, where concurrent sessions bind
    /// the same `host` too -- OutRig's own payloads rather than the caller's.
    pub(crate) fn shared_read_only(
        host: impl Into<PathBuf>,
        container: impl Into<PathBuf>,
    ) -> Self {
        Self {
            shared: true,
            ..Self::new(host, container, MountAccess::ReadOnly)
        }
    }
}

/// Linux capability policy applied to the container at startup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerCapabilities {
    pub profile: CapabilityProfile,
    pub cap_drop: Vec<String>,
    pub cap_add: Vec<String>,
}

impl ContainerCapabilities {
    /// `profile` with no explicit per-capability overrides. Assign `cap_drop`
    /// / `cap_add` on the result to add them.
    pub fn new(profile: CapabilityProfile) -> Self {
        Self {
            profile,
            ..Self::default()
        }
    }

    /// Whether these flags leave the container holding `CAP_NET_ADMIN`, which
    /// in its own network namespace is control of the nftables table the
    /// network interceptor installs there.
    ///
    /// `cap-add` of `NET_ADMIN` does, and so does `ALL` unless `NET_ADMIN` is
    /// also dropped: podman takes the drops off the `ALL` base, and an
    /// explicit add alongside `ALL` is discarded rather than restored. No
    /// profile adds it, and `SYS_ADMIN` does not stand in for it -- netlink
    /// checks `CAP_NET_ADMIN` in the namespace's owning user namespace.
    /// Names compare upper-cased, as podman reads them, because a hand-built
    /// spec skips config validation's normalizer. An entry that is not one
    /// name never gets this far: [`reject_malformed_capabilities`] refuses
    /// it at launch, so this does not have to parse podman's flag syntax.
    /// The spellings are measured in the unit test.
    pub(crate) fn grants_net_admin(&self) -> bool {
        fn lists(list: &[String], wanted: &str) -> bool {
            list.iter()
                .any(|entry| canonical_capability_name(entry).as_deref() == Some(wanted))
        }
        if lists(&self.cap_add, "ALL") {
            !lists(&self.cap_drop, "NET_ADMIN")
        } else {
            lists(&self.cap_add, "NET_ADMIN")
        }
    }
}

impl Container {
    /// Start a container running `image`, applying the primary workspace and
    /// extra bind mounts from `launch`. A primary workspace is mounted
    /// read-write and used as the working directory; extra mounts never
    /// affect `-w`.
    pub async fn start(image: &ImageTag, launch: ContainerLaunchSpec) -> Result<Self> {
        let name = format!("outrig-{}", mint_session_id());
        Self::start_named(image, launch, name, None).await
    }

    /// Start with a caller-supplied container name. Session setup uses this
    /// so `session.json`, `container.log`, and the podman name all share one
    /// preallocated session id.
    pub async fn start_named(
        image: &ImageTag,
        launch: ContainerLaunchSpec,
        name: String,
        transcript: Option<Transcript>,
    ) -> Result<Self> {
        Self::launch_named(image, launch, name, transcript, false).await
    }

    /// [`Container::start_named`] with the container's process held back: the
    /// container is created and initialized, so its PID and namespaces exist,
    /// but nothing in it runs until [`Container::release`]. For a caller that
    /// has to act on the container first -- the network interceptor, which
    /// must be in its network namespace before an image's `ENTRYPOINT` can
    /// send a packet.
    ///
    /// The interceptor's resolver is baked in through `--dns`, as
    /// [`ContainerCreateOptions::with_intercept_dns`] does: nothing can be
    /// exec'd into a container that has not started, so the install
    /// [`NetworkInterceptor::attach`](crate::network::NetworkInterceptor::attach)
    /// makes in a running one is not possible here. A caller that does not
    /// attach the interceptor would leave the container resolving through a
    /// listener that is not there, and wants [`Container::start_named`].
    ///
    /// Everything else is what `start_named` runs: the same flags, and the
    /// same idle helper (or `sleep infinity` fallback). The returned
    /// container is not running, so [`Container::bootstrap_user`] and every
    /// exec have to come after [`Container::release`].
    pub async fn start_named_held(
        image: &ImageTag,
        launch: ContainerLaunchSpec,
        name: String,
        transcript: Option<Transcript>,
    ) -> Result<Self> {
        Self::launch_named(image, launch, name, transcript, true).await
    }

    /// Run the process a container from [`Container::start_named_held`] has
    /// been holding back: `podman start`, detached. A container that is
    /// already running answers it as podman does, with success.
    pub async fn release(&self) -> Result<()> {
        process::run_capture_logged(
            self.engine_call(self.release_cmd()),
            "podman",
            self.transcript.as_ref(),
        )
        .await?;
        Ok(())
    }

    /// The start [`release`](Self::release) runs. By id where there is one,
    /// for the reason [`stop_cmd`](Self::stop_cmd) is.
    fn release_cmd(&self) -> Cmd {
        Cmd::new("podman").arg("start").arg(self.selector())
    }

    /// The one body of [`Container::start_named`] and
    /// [`Container::start_named_held`]. `held` swaps the `podman run -d` for a
    /// `podman create` and a `podman init`, and records that the resolver was
    /// baked in.
    async fn launch_named(
        image: &ImageTag,
        launch: ContainerLaunchSpec,
        name: String,
        transcript: Option<Transcript>,
        held: bool,
    ) -> Result<Self> {
        // Armed before anything is spawned, and the only owner of what podman
        // creates until the `Container` below exists. A `?` or a dropped
        // future in between drops the guard, which removes the container this
        // attempt made and discharges its obligation -- neither of which `Drop
        // for Container` can do, because no `Container` exists yet.
        reject_reserved_labels(&launch.labels)?;
        reject_malformed_capabilities(&launch.capabilities)?;
        reject_bind_mount_separators(&launch)?;
        reject_init_mount_conflicts(&launch)?;
        let mut launch_image = image.clone();
        let helper = if pause::is_available() && launch.primary_view.is_none() {
            let (id, entrypoint) =
                crate::image::read_idle_image(image, transcript.as_ref()).await?;
            // The policy belongs to this image, not whatever a concurrent
            // build retags next. Keep the requested tag on the handle below.
            launch_image = ImageTag::new(id.as_str());
            if entrypoint.is_empty() {
                pause::Helper::materialize()
            } else {
                None
            }
        } else {
            None
        };
        if helper.is_some() {
            reject_pause_mount_conflicts(&launch)?;
        }
        let helper_path = helper.as_ref().map(pause::Helper::path);
        let reserved = NameGuard::reserve(&name);

        let build = if held {
            build_podman_held_cmd
        } else {
            build_podman_run_cmd
        };
        let cmd = build(
            &launch_image,
            &name,
            &launch,
            selinux_enforcing().await,
            &reserved.attempt_label(),
            helper_path.as_deref(),
        );
        let created = process::run_capture_logged(cmd, "podman", transcript.as_ref()).await?;
        // Before the guard is released, so a creation that will not say what
        // it made is removed by the attempt label it was stamped with rather
        // than left behind under a handle that cannot name it.
        let id = engine_id(&created.stdout)
            .ok_or_else(|| unidentified_container(&name, &created.stdout))?;
        if held {
            // As in `create_initialized`: the guard is still armed, so an
            // `init` that fails or is cancelled leaves nothing behind.
            let init = Cmd::new("podman").arg("init").arg(id.as_str());
            process::run_capture_logged(init, "podman", transcript.as_ref()).await?;
        }

        let workspace = match &launch.workspace {
            Some(workspace) => (workspace.host.clone(), workspace.container.clone()),
            None => (PathBuf::new(), PathBuf::new()),
        };
        let attempt = reserved.release();
        let mut container = Self::handle(
            EngineIdentity::Owned { name, attempt, id },
            image.clone(),
            workspace,
            transcript,
            LaunchFacts {
                dns_preconfigured: held,
                net_admin: launch.capabilities.grants_net_admin(),
            },
        );
        container.pause_helper = helper;
        Ok(container)
    }

    /// Create and initialize a container without executing its ENTRYPOINT:
    /// `podman create` followed by `podman init`, which materializes the
    /// container process and its namespaces while the entrypoint is held
    /// un-executed until `podman start`. Used for entrypoint-stdio MCP
    /// sidecars so the network interceptor can attach to the initialized
    /// PID before the server can emit a packet.
    ///
    /// A `podman init` that fails to materialize a PID surfaces later through
    /// the interceptor's pid probe. See [`ContainerCreateOptions`] for what
    /// each input does.
    ///
    /// The container logs to a file of outrig's own, which
    /// [`McpClient::connect_via_podman_start`](crate::McpClient::connect_via_podman_start)
    /// reads if the attach stream that should carry a failed start's stderr
    /// comes back empty. That replaces the host's default log driver for this
    /// container; `podman logs` still works while it runs. Where SELinux is
    /// enforcing there is no such log, and the container logs as the host
    /// says.
    pub async fn create_initialized(options: ContainerCreateOptions) -> Result<Self> {
        // As in start_named. The guard matters more here: an `init` that
        // fails, or a future dropped between `create` and `init`, leaves the
        // created container behind, and it is the guard that removes it. A
        // `create` that failed on a name collision records no id, so the same
        // guard removes nothing.
        reject_reserved_labels(&options.launch.labels)?;
        reject_malformed_capabilities(&options.launch.capabilities)?;
        reject_bind_mount_separators(&options.launch)?;
        let reserved = NameGuard::reserve(&options.name);

        let selinux = selinux_enforcing().await;
        // Not on an SELinux host: conmon writing to a path outrig picked is
        // unchecked there, and a log it could not open fails the `podman init`
        // -- a worse outcome than a start that reports what it always did.
        let ctr_log = if selinux { None } else { CtrLog::create() };
        let create = build_podman_create_cmd(
            &options,
            selinux,
            &reserved.attempt_label(),
            ctr_log.as_ref().map(CtrLog::path),
        );
        // The create's own output carries the engine's id for what it made,
        // which is the only name for this container that cannot later mean
        // something else.
        let created =
            process::run_capture_logged(create, "podman", options.transcript.as_ref()).await?;
        // As in `start_named`, and before `init` as well as before the guard
        // is released: a container this cannot name is not one to go on with.
        let id = engine_id(&created.stdout)
            .ok_or_else(|| unidentified_container(&options.name, &created.stdout))?;
        let init = Cmd::new("podman").arg("init").arg(id.as_str());
        process::run_capture_logged(init, "podman", options.transcript.as_ref()).await?;

        let workspace = match &options.launch.workspace {
            Some(workspace) => (workspace.host.clone(), workspace.container.clone()),
            None => (PathBuf::new(), PathBuf::new()),
        };
        let attempt = reserved.release();
        let mut container = Self::handle(
            EngineIdentity::Owned {
                name: options.name,
                attempt,
                id,
            },
            options.image,
            workspace,
            options.transcript,
            LaunchFacts {
                dns_preconfigured: options.intercept_dns,
                net_admin: options.launch.capabilities.grants_net_admin(),
            },
        );
        container.ctr_log = ctr_log;
        Ok(container)
    }

    /// The file [`Container::create_initialized`] had this container's log
    /// written to, if it made one: where its stderr can still be read when the
    /// attach stream did not carry it.
    pub(crate) fn ctr_log_path(&self) -> Option<&Path> {
        self.ctr_log.as_ref().map(CtrLog::path)
    }

    /// Build a handle for an already-running container that outrig does not
    /// own. The caller is responsible for probing that the container exists
    /// and is running before constructing the handle.
    pub fn attach(
        name: impl Into<String>,
        image_tag: ImageTag,
        workspace: Option<(&Path, &Path)>,
        transcript: Option<Transcript>,
    ) -> Self {
        let workspace = match workspace {
            Some((host, container)) => (host.to_path_buf(), container.to_path_buf()),
            None => (PathBuf::new(), PathBuf::new()),
        };
        Self::handle(
            EngineIdentity::Borrowed { name: name.into() },
            image_tag,
            workspace,
            transcript,
            LaunchFacts::default(),
        )
    }

    /// Handle constructor shared by every path that materializes a
    /// [`Container`], so a new field is threaded through one place.
    fn handle(
        engine: EngineIdentity,
        image_tag: ImageTag,
        (host_workspace, container_workspace): (PathBuf, PathBuf),
        transcript: Option<Transcript>,
        LaunchFacts {
            dns_preconfigured,
            net_admin,
        }: LaunchFacts,
    ) -> Self {
        let (name, attempt, id, ownership) = match engine {
            EngineIdentity::Owned { name, attempt, id } => {
                (name, Some(attempt), Some(id), ContainerOwnership::Owned)
            }
            EngineIdentity::Borrowed { name } => (name, None, None, ContainerOwnership::Attached),
        };
        Self {
            name,
            image_tag,
            host_workspace,
            container_workspace,
            uid: nix::unistd::getuid().as_raw(),
            gid: nix::unistd::getgid().as_raw(),
            user_name: None,
            home: None,
            group_name: None,
            transcript,
            ownership,
            dns_preconfigured,
            net_admin,
            pid: OnceCell::new(),
            image_id: OnceCell::new(),
            id,
            ctr_log: None,
            pause_helper: None,
            #[cfg(test)]
            engine_override: Vec::new(),
            #[cfg(test)]
            engine_budget: None,
            attempt,
            disposed: false,
        }
    }

    /// A handle to an owned container that can never be stopped, for tests of
    /// what a caller does with one it could not stop.
    ///
    /// The engine call is pointed at `/bin/false`, so the stop fails the same
    /// way on every machine and without podman having to be installed or to
    /// answer in any particular way. A test that wants a different stop
    /// assigns its own `engine_override`, which replaces this one.
    ///
    /// The attempt token is minted rather than a constant, even though this
    /// handle is deliberately never tracked. A shared literal would be one
    /// obligation key for every such handle in the binary, so the first
    /// `discharge` would cancel the rest -- the very collapse a token-keyed
    /// registry exists to prevent, reintroduced through test scaffolding.
    #[cfg(test)]
    pub(crate) fn unstoppable() -> Self {
        let mut container = Self::handle(
            EngineIdentity::Owned {
                name: "outrig-test-unstoppable".to_string(),
                attempt: attempt_token(),
                // An id no container has. Nothing is ever run against it
                // here, but an owned handle cannot be built without one --
                // which is the point of that type.
                id: engine_id(&[b'0'; PODMAN_ID_LEN]).expect("64 hex digits is an id"),
            },
            ImageTag::new("outrig-test-unstoppable"),
            (PathBuf::new(), PathBuf::new()),
            None,
            LaunchFacts::default(),
        );
        container.engine_override = vec![("stop", Cmd::new("/bin/false"))];
        container
    }

    /// A handle to an owned container whose stop never answers, for tests of
    /// what a holder does with one whose stop is cut off part-way.
    #[cfg(test)]
    pub(crate) fn slow_to_stop() -> Self {
        let mut container = Self::unstoppable();
        container.engine_override = vec![("stop", Cmd::new("/bin/sleep").arg("10"))];
        container
    }

    /// A handle to an owned container whose first stop fails and whose next
    /// proves it gone, for tests of a holder that tries again. The first stop
    /// leaves its mark at `marker`, where nothing is yet.
    #[cfg(test)]
    pub(crate) fn stops_the_second_time(marker: &Path) -> Self {
        let mut container = Self::unstoppable();
        container.engine_override = vec![
            ("podman rm", Cmd::new("/bin/true")),
            (
                "podman stop",
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(r#"test -e "$0" || { : > "$0"; exit 1; }"#)
                    .arg(marker),
            ),
        ];
        container
    }

    /// A handle whose stop is a no-op that cannot fail: a *borrowed*
    /// container, which outrig never stops because it never started it. The
    /// clean-unwind counterpart to [`unstoppable`](Self::unstoppable).
    #[cfg(test)]
    pub(crate) fn stops_cleanly() -> Self {
        Self::handle(
            EngineIdentity::Borrowed {
                name: "outrig-test-borrowed".to_string(),
            },
            ImageTag::new("outrig-test-borrowed"),
            (PathBuf::new(), PathBuf::new()),
            None,
            LaunchFacts::default(),
        )
    }

    /// A handle that says it was launched holding `CAP_NET_ADMIN`, for tests
    /// of what the network interceptor does with one. Nothing is run against
    /// it: the refusal comes before the interceptor reads the container.
    #[cfg(test)]
    pub(crate) fn holding_net_admin() -> Self {
        let mut container = Self::stops_cleanly();
        container.net_admin = true;
        container
    }

    /// A borrowed handle reporting both capability sets, for interceptor tests.
    /// Match the requested format so a check that reads only EffectiveCaps
    /// cannot accidentally see the bounding set in the stand-in's answer.
    #[cfg(test)]
    pub(crate) fn attached_reporting_caps(effective: &str, bounding: &str) -> Self {
        let mut container = Self::stops_cleanly();
        container.engine_override = vec![
            (
                "{{.EffectiveCaps}} {{.BoundingCaps}}",
                Cmd::new("/bin/echo").arg(format!("the-container {effective} {bounding}")),
            ),
            (
                "{{.EffectiveCaps}}",
                Cmd::new("/bin/echo").arg(format!("the-container {effective}")),
            ),
            ("inspect", Cmd::new("/bin/echo").arg("the-container []")),
        ];
        container
    }

    /// Inspect an existing podman container by name. This is intentionally
    /// separate from [`Self::attach`] so callers can create session/log state
    /// before deciding whether to borrow the container.
    pub async fn inspect_existing(
        name: &str,
        transcript: Option<&Transcript>,
    ) -> Result<ContainerInspect> {
        let cmd = Cmd::new("podman").arg("inspect").arg(name);
        let output = process::run_capture_logged(cmd, "podman", transcript).await?;
        parse_container_inspect(name, &output.stdout)
    }

    /// Lightweight running-state probe used by attach-mode monitoring and discard.
    /// A missing container is reported as `Ok(false)`; I/O and engine-query
    /// failures propagate because a failed query does not establish that the
    /// container is stopped.
    pub async fn is_running(name: &str) -> Result<bool> {
        // Inspect only containers: the generic inspect command tries other
        // object types after a container-query error and can hide that error.
        let cmd = Cmd::new("podman")
            .args(["container", "inspect", "--format", "{{.State.Running}}"])
            .arg(name);
        let output = process::try_capture(cmd.clone()).await?;
        parse_state_flag(name, "running", &cmd, &output)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// What to hand podman to address this container: the engine's id for one
    /// outrig created, which is never granted to another container, else the
    /// name. Fits anywhere podman takes a container, such as
    /// `--userns=container:<selector>`. Prefer it to [`name`](Self::name) for
    /// anything that acts on the container, since a name can be granted again
    /// once the container is gone.
    ///
    /// Podman looks a selector up as a name too, so this is not proof of
    /// identity: another container *named* with this id would answer to it.
    /// Reads that need that proof, such as the PID, check the id podman
    /// reports back.
    pub fn selector(&self) -> &str {
        self.id.as_ref().map_or(&*self.name, ContainerId::as_str)
    }

    fn inspect_cmd(&self, format: &str) -> Cmd {
        Cmd::new("podman")
            .args(["inspect", "--format", format])
            .arg(self.selector())
    }

    /// The container's init PID via `podman inspect --format {{.State.Pid}}`.
    /// Errors when the container is not running (`State.Pid == 0`): a created
    /// but unstarted container has no namespaces to join or intercept. Shared
    /// by the user bootstrap, the network interceptor, and `view = "primary"`
    /// sidecars, which each want it during startup -- so the process is pinned
    /// after the first success.
    ///
    /// The number is only as good as the moment it is read: a container that
    /// exits gives it back to the kernel, which can hand it to any later
    /// process. So the cached answer is not returned on faith. It is returned
    /// only while the process pinned for it is still there, and an error says
    /// the container has exited once it is not. Code that goes on to open
    /// `/proc/<pid>/...` by path should expect the number to be only as good as
    /// the moment it was checked; outrig's own users of it open through the
    /// pinned process instead, which cannot be redirected in between.
    pub async fn pid(&self) -> Result<u32> {
        Ok(self.pinned().await?.pid())
    }

    /// The init process, pinned (see [`ProcPin`]) when the engine first named
    /// it, and checked to still be there now.
    pub(crate) async fn pinned(&self) -> Result<Arc<ProcPin>> {
        if let Some(pin) = self.pid.get() {
            return self.still_there(pin);
        }
        let pin = Arc::new(self.inspect_pid().await?);
        self.still_there(self.pid.get_or_init(|| async { pin }).await)
    }

    fn still_there(&self, pin: &Arc<ProcPin>) -> Result<Arc<ProcPin>> {
        pin.ensure_live().map_err(|e| {
            OutrigError::Configuration(format!(
                "container {:?} has exited: its init process (pid {}) is gone ({e})",
                self.name,
                pin.pid()
            ))
        })?;
        Ok(Arc::clone(pin))
    }

    async fn inspect_pid(&self) -> Result<ProcPin> {
        let text = self
            .inspect_format("{{.State.Pid}} {{.State.ConmonPid}}")
            .await?;
        let invalid = |what: &str, e: std::num::ParseIntError| {
            OutrigError::Configuration(format!(
                "podman inspect {} returned invalid {what}: {e}",
                self.name
            ))
        };
        let mut fields = text.split_whitespace();
        let pid = fields
            .next()
            .unwrap_or("")
            .parse::<u32>()
            .map_err(|e| invalid("pid", e))?;
        if pid == 0 {
            return Err(OutrigError::Configuration(format!(
                "container {:?} has no running namespaces (not running, and not \
                 materialized by `podman init`)",
                self.name
            )));
        }
        let conmon = fields
            .next()
            .unwrap_or("0")
            .parse::<u32>()
            .map_err(|e| invalid("conmon pid", e))?;
        // The PID is in the engine's namespace; everything downstream reads it
        // through this machine's `/proc`. Only a container's init is a child of
        // its conmon, so that parentage -- not `ServiceIsRemote`, which is true
        // of a working same-host socket too -- says the number means the same
        // process on both sides.
        //
        // Read through a pin rather than by path, so that what is checked is
        // what is kept: a number looked up twice can be two processes.
        let not_local = || OutrigError::ContainerPidNotLocal {
            container: self.name.clone(),
            pid,
        };
        let pin = ProcPin::open(pid).map_err(|_| not_local())?;
        let parent = pin.parent_pid().ok().flatten();
        if conmon == 0 || parent != Some(conmon) {
            return Err(not_local());
        }
        Ok(pin)
    }

    /// Whether podman networks the container with pasta, rootless podman 5's
    /// default (4's is `slirp4netns`; rootful is `bridge`). Read from podman's
    /// own state, so nothing inside the container can change the answer, and it
    /// reads the same before `podman start` as after.
    pub(crate) async fn uses_pasta(&self) -> Result<bool> {
        Ok(self.inspect_format("{{.HostConfig.NetworkMode}}").await? == "pasta")
    }

    /// `podman inspect --format <format>` of this container, trimmed.
    ///
    /// Podman resolves a selector as a name as well as an id, so an owned
    /// handle also reads back the id of what answered and refuses a different
    /// one: a container named with this one's full id is not this container.
    async fn inspect_format(&self, format: &str) -> Result<String> {
        let output = process::run_capture_logged(
            self.engine_call(self.inspect_cmd(&format!("{{{{.Id}}}} {format}"))),
            "podman",
            self.transcript.as_ref(),
        )
        .await?;
        let text = String::from_utf8_lossy(&output.stdout);
        let (answered, rest) = text.trim().split_once(' ').unwrap_or((text.trim(), ""));
        if let Some(id) = &self.id
            && answered != id.as_str()
        {
            return Err(OutrigError::Configuration(format!(
                "podman inspect {} answered for container {answered}, not the {} this handle \
                 created",
                self.name,
                id.as_str()
            )));
        }
        Ok(rest.trim().to_string())
    }

    /// Whether the interceptor's resolver was baked in at create time; see
    /// the field doc.
    pub(crate) fn dns_preconfigured(&self) -> bool {
        self.dns_preconfigured
    }

    /// Whether the container was launched holding `CAP_NET_ADMIN`; see the
    /// field doc.
    pub(crate) fn holds_net_admin(&self) -> bool {
        self.net_admin
    }

    /// Whether a *borrowed* container (`Container::attach`) holds or could
    /// acquire `CAP_NET_ADMIN`, read from the engine rather than a launch
    /// outrig had no part in. Always `Ok(false)` for an owned container: its
    /// launch is known through [`holds_net_admin`](Self::holds_net_admin).
    ///
    /// Read both EffectiveCaps and BoundingCaps in one inspect. Checking only
    /// the effective set misses a non-root process that could regain the
    /// capability via a setuid-root helper (#887). Refuse either set, regardless
    /// of how the capability arrived: `--cap-add`, `--privileged`, or an engine
    /// default outrig never saw (#549).
    pub(crate) async fn attached_holds_net_admin(&self) -> Result<bool> {
        if self.ownership != ContainerOwnership::Attached {
            return Ok(false);
        }
        let caps = self
            .inspect_format("{{.EffectiveCaps}} {{.BoundingCaps}}")
            .await?;
        Ok(caps_grant_net_admin(&caps))
    }

    /// The image this container was asked for.
    ///
    /// Not necessarily the one it is *running*: a tag is a pointer, and a pull
    /// can move it to another image while this container goes on running the
    /// one it started from. So this is the tag for reporting -- a banner, a
    /// session record, an error naming what the caller asked for -- while a
    /// read of what the running image declares goes through the engine's id
    /// for it, as
    /// [`embedded::read_embedded_mcp_of`] does.
    pub fn image_tag(&self) -> &ImageTag {
        &self.image_tag
    }

    /// The engine's id for the image this container is actually running, from
    /// `podman inspect --format {{.Image}}`.
    ///
    /// The answer is cached after the first success, and cannot go stale: a
    /// container's image is fixed when it is created, whatever happens to the
    /// tag afterwards.
    ///
    /// An inspect that does not report an id -- the container is gone, or the
    /// engine printed something that is not one -- is an error rather than a
    /// fallback to [`image_tag`](Self::image_tag). The tag is the thing being
    /// avoided here, so falling back to it would quietly answer about a
    /// different image than the one that was asked about.
    pub(crate) async fn image_id(&self) -> Result<ImageId> {
        if let Some(known) = self.image_id.get() {
            return Ok(known.clone());
        }
        let id = self.inspect_image_id().await?;
        Ok(self.image_id.get_or_init(|| async { id }).await.clone())
    }

    async fn inspect_image_id(&self) -> Result<ImageId> {
        let printed = self.inspect_format("{{.Image}}").await?;
        image_id(&printed).ok_or_else(|| {
            OutrigError::Configuration(format!(
                "podman inspect {} did not report an image id for the running container; it \
                 printed {printed:?}, and the tag {} it was started from may since have been \
                 moved to another image",
                self.name, self.image_tag,
            ))
        })
    }

    /// The OCI labels of the image this container is running, read by
    /// [`image_id`](Self::image_id) so a pull that moved the tag cannot change
    /// the answer.
    pub(crate) async fn image_labels(&self) -> Result<BTreeMap<String, String>> {
        let id = self.image_id().await?;
        crate::image::read_image_labels_by_id(&id, self.transcript.as_ref()).await
    }

    pub fn host_workspace(&self) -> &Path {
        &self.host_workspace
    }

    pub fn container_workspace(&self) -> &Path {
        &self.container_workspace
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    pub fn gid(&self) -> u32 {
        self.gid
    }

    pub fn user_name(&self) -> Option<&str> {
        self.user_name.as_deref()
    }

    /// The in-container home directory of the bootstrapped user, or `None`
    /// before [`Container::bootstrap_user`] has run. The same path
    /// `Container::build_exec_argv` gives every exec-stdio server as `HOME`,
    /// so a sidecar that takes it from here cannot disagree with them. It is
    /// `/home/<user>`, except for uid 0, whose home is the one the image's
    /// own `root` entry names -- `/root` in nearly every image -- when that
    /// will do; see [`Container::bootstrap_user`].
    pub fn home_dir(&self) -> Option<String> {
        self.home.clone()
    }

    pub fn group_name(&self) -> Option<&str> {
        self.group_name.as_deref()
    }

    /// Materialize an in-container user+group matching the host UID/GID,
    /// reusing existing entries when present and appending `_` to candidate
    /// names on collision.
    ///
    /// Writes `/etc/passwd` and `/etc/group` from the host, through
    /// descriptors a forked child opened inside the container's namespaces
    /// (see the `namespace` module), so the image needs no `useradd`, `groupadd`,
    /// or `getent`. Probes first: `--userns=keep-id` auto-injects the host
    /// UID/GID into both files, so there is frequently nothing to append. A
    /// reused passwd entry still has its home field pointed at
    /// [`Container::home_dir`], though -- podman's names the container's
    /// working directory, which for a primary is the user's checkout -- except
    /// in a container from [`Container::attach`], whose file is left alone.
    ///
    /// That home is `/home/<user>`, except at uid 0, where it is the one the
    /// image's `root` entry names -- `/root` in nearly every image, and where
    /// the image put what root uses -- and the entry is left as it is. Root's
    /// home is `/root` instead when the image has no entry for root, when the
    /// entry's is not a plain absolute path below `/` (empty, relative, `/`
    /// itself, a `.`, `..` or empty part, not UTF-8), or when it is the
    /// workspace or inside it, however the workspace's path is spelled; the
    /// entry is then written or pointed at `/root`. A workspace at `/root`
    /// leaves `/home/<user>`.
    ///
    /// The entry has to be the image's, though. `--userns=keep-id` plants none
    /// for a root caller, but for an image with no account at uid 0 the
    /// `--user` it implies does, naming the container's working directory (the
    /// checkout for a primary, the image's `WORKDIR` otherwise), which is no
    /// home to make and `chown`. Podman appends it to the container's own file,
    /// so `podman diff` lists `/etc/passwd` as changed, and an entry in a file
    /// that changed is taken for podman's: root's home is `/root`, as when the
    /// image has no entry. That is asked before this opens the file, which
    /// copies it into the layer whether or not anything is written, and a diff
    /// that cannot be had counts as a change. So a container this crate
    /// bootstrapped before -- one borrowed with `outrig mcp --attach` --
    /// already reads as changed, and gets `/root` even when the image's own
    /// root home is elsewhere. A home that already belongs to the user is not
    /// `chown`ed, so one that is a read-only mount does not fail the bootstrap.
    ///
    /// Records the resolved names on the struct for
    /// [`Container::exec_stdio`] to reference. Must be called once, after
    /// [`Container::start`], before any host-user-scoped exec.
    pub async fn bootstrap_user(&mut self) -> Result<()> {
        let host_user = userdb::sanitize_name(
            &User::from_uid(Uid::from_raw(self.uid))
                .ok()
                .flatten()
                .map(|u| u.name)
                .unwrap_or_default(),
            &format!("u{}", self.uid),
        );
        let host_group = userdb::sanitize_name(
            &Group::from_gid(Gid::from_raw(self.gid))
                .ok()
                .flatten()
                .map(|g| g.name)
                .unwrap_or_default(),
            &format!("g{}", self.gid),
        );

        let pin = self.pinned().await?;
        let pid = pin.pid();
        // Asked before the databases are opened: `passwd_changed` says why. Only
        // root's home comes from the entry, so only there can it be podman's.
        let planted = self.uid == 0 && self.passwd_changed().await;
        let db = namespace::open_user_db(&pin)
            .map_err(|e| self.bootstrap_failed(e.step.label_for(pid), e.source))?;

        let group_name = self.resolve_or_append(&db, namespace::Db::Group, &host_group)?;
        let user_name = self.resolve_or_append(&db, namespace::Db::Passwd, &host_user)?;

        // On the reuse path the name, and so (root aside) the home directory,
        // is whatever the image put at the host uid -- so it has to be checked
        // before it becomes a path, and the path goes in the error after that.
        if !userdb::is_path_component(&user_name) {
            return Err(self.bootstrap_failed(
                format!(
                    "name the home directory after /etc/passwd's {user_name:?} (uid {})",
                    self.uid
                ),
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "not a single path component",
                ),
            ));
        }
        let passwd = namespace::Db::Passwd;
        let raw = db
            .read_raw(passwd)
            .map_err(|e| self.bootstrap_failed(format!("read {}", passwd.path()), e))?;
        // An entry podman planted is no home of the image's: read the file as if
        // the image had none for root.
        let image_passwd: &[u8] = if planted { &[] } else { &raw };
        let home = userdb::home_dir(
            image_passwd,
            self.uid,
            &user_name,
            &self.container_workspace,
        );
        namespace::create_home(&pin, Path::new(&home), self.uid, self.gid).map_err(|e| {
            self.bootstrap_failed(format!("{} ({home})", e.step.label_for(pid)), e.source)
        })?;
        self.reconcile_home(&db, &raw, &home).await?;

        self.log_bootstrap(&format!(
            "user {user_name} and group {group_name} ready in {}, written from the host",
            self.name
        ))
        .await;

        self.user_name = Some(user_name);
        self.home = Some(home);
        self.group_name = Some(group_name);
        Ok(())
    }

    /// Whether `podman diff` lists `/etc/passwd` among the container's changes, or
    /// cannot say. Podman appends the entry it plants to the container's own copy
    /// of the file, so a file it does not list holds the image's entries alone.
    /// Ask before anything has opened the file read-write: that copies it up into
    /// the container's layer, and the diff lists the copy as changed.
    async fn passwd_changed(&self) -> bool {
        let diff = Cmd::new("podman")
            .args(["diff", "--format", "json"])
            .arg(self.selector());
        let output =
            process::run_capture_logged(self.engine_call(diff), "podman", self.transcript.as_ref())
                .await;
        output.map_or(true, |output| diff_lists_passwd(&output.stdout))
    }

    /// The name at the host's uid (or gid) in one of the container's
    /// databases, appending a fresh entry when absent. Which id, and how the
    /// entry is spelled, both follow from `which`.
    fn resolve_or_append(
        &self,
        db: &namespace::UserDb,
        which: namespace::Db,
        candidate: &str,
    ) -> Result<String> {
        let text = db
            .read(which)
            .map_err(|e| self.bootstrap_failed(format!("read {}", which.path()), e))?;
        let id = match which {
            namespace::Db::Group => self.gid,
            namespace::Db::Passwd => self.uid,
        };
        if let Some(existing) = userdb::lookup_id(&text, id) {
            return Ok(existing);
        }

        let kind = match which {
            namespace::Db::Group => "group",
            namespace::Db::Passwd => "user",
        };
        let name = userdb::free_name(&text, candidate, BOOTSTRAP_RETRIES)
            .ok_or(OutrigError::BootstrapExhausted { kind })?;
        let line = match which {
            namespace::Db::Group => userdb::group_line(&name, id),
            namespace::Db::Passwd => {
                userdb::passwd_line(&name, id, self.gid, &self.container_workspace)
            }
        };
        db.append(which, &userdb::append_blob(&text, &line))
            .map_err(|e| self.bootstrap_failed(format!("append to {}", which.path()), e))?;
        Ok(name)
    }

    /// Point the passwd entry at the host uid to `home` if it names another,
    /// so `getpwuid` agrees with the `HOME` every exec gets. Only a reused
    /// entry can disagree, and root's only when its own home was not kept; one
    /// this bootstrap appended already names `home`. `raw` is the file `home`
    /// was settled from. Runs after [`namespace::create_home`], so a home that
    /// step refuses leaves the file as it was.
    ///
    /// Only in a container this handle started. The rewrite is safe only while
    /// nothing else can be using the file, and a failed one is cleaned up only
    /// by tearing the container down. A borrowed container (`outrig mcp
    /// --attach`) is already running someone else's processes, and outlives
    /// this handle, so its entry is left as it is. One outrig started was
    /// reconciled by its own bootstrap anyway.
    async fn reconcile_home(&self, db: &namespace::UserDb, raw: &[u8], home: &str) -> Result<()> {
        let passwd = namespace::Db::Passwd;
        let Some(rehome) = userdb::rehome(raw, self.uid, home) else {
            return Ok(());
        };
        if self.ownership == ContainerOwnership::Attached {
            self.log_bootstrap(&format!(
                "left the home of the {} entry at uid {} as {}, not {home}: the container is \
                 borrowed, and rewriting the file could lose a live writer's change",
                passwd.path(),
                self.uid,
                rehome.was
            ))
            .await;
            return Ok(());
        }
        db.replace_tail(passwd, rehome.at as u64, &rehome.tail)
            .map_err(|e| {
                self.bootstrap_failed(
                    format!("rewrite {}: {}", passwd.path(), e.step.label()),
                    e.source,
                )
            })?;
        self.log_bootstrap(&format!(
            "home of the {} entry at uid {} moved from {} to {home}",
            passwd.path(),
            self.uid,
            rehome.was
        ))
        .await;
        Ok(())
    }

    /// A bootstrap failure, labeled with `step` -- how far the chain into the
    /// container's namespaces got. There is nothing to fall back to, so every
    /// one of them is fatal, and how far it got is the whole diagnostic.
    fn bootstrap_failed(&self, step: impl Into<String>, source: std::io::Error) -> OutrigError {
        OutrigError::BootstrapNamespace {
            container: self.name.clone(),
            step: step.into(),
            source,
        }
    }

    async fn log_bootstrap(&self, line: &str) {
        if let Some(transcript) = &self.transcript {
            let _ = transcript.line("bootstrap", line).await;
        }
    }

    /// Build the argv for a `podman exec -i --user --env HOME ...` invocation
    /// without spawning. `HOME` is always set to the in-container home
    /// directory; entries in `options.env` are forwarded via `--env K=V`
    /// (BTreeMap order makes the resulting argv deterministic), and
    /// `options.workdir` becomes `--workdir <path>` when set. An unset
    /// working directory emits no flag at all, leaving whatever the container
    /// was configured with -- the workspace when the run set `-w`, the image's
    /// `WORKDIR` otherwise.
    ///
    /// Panics if [`Container::bootstrap_user`] has not yet been called --
    /// the user/group don't exist inside the container, so a `--user`-scoped
    /// exec would fail at the podman layer with a less useful message.
    pub(crate) fn build_exec_argv(&self, cmd: &[String], options: &ExecOptions) -> Cmd {
        self.exec_target().exec_argv(cmd, options)
    }

    /// What an exec in this container needs of it, held apart from it, for
    /// a driver that execs into it after this handle is out of reach: the
    /// session's MCP table, which starts a server in the primary again on a
    /// reconnect.
    ///
    /// Panics if [`Container::bootstrap_user`] has not yet been called, as
    /// [`Container::build_exec_argv`] does.
    pub(crate) fn exec_target(&self) -> ExecTarget {
        ExecTarget {
            selector: self.selector().to_string(),
            uid: self.uid,
            gid: self.gid,
            home: self
                .home
                .clone()
                .expect("bootstrap_user must be called before build_exec_argv"),
            transcript: self.transcript.clone(),
        }
    }

    /// Suffix appended to `outrig-` in the container name -- the timestamp +
    /// short random hex generated at start time. Falls back to the full name
    /// if the prefix isn't present (defensive against name-format changes).
    pub fn session_suffix(&self) -> &str {
        self.name.strip_prefix("outrig-").unwrap_or(&self.name)
    }

    /// Spawn a command inside the container as the host user, with all three
    /// stdio streams piped back to the caller. See [`ExecOptions`] for the
    /// environment and working directory the exec runs under.
    ///
    /// # The returned child is yours, and it is kill-on-drop
    ///
    /// This is the one handle outrig hands out rather than supervises, so the
    /// caller chooses one of three endings for it:
    ///
    /// - **Let it finish.** Hold the handle and `wait()` (or
    ///   `wait_with_output()`) for the command's own exit.
    /// - **Stop it and see it stop.** Hold the handle and `kill().await` --
    ///   or `start_kill()` then `wait()` -- which signals and then reaps.
    /// - **Drop it.** The child is spawned `kill_on_drop(true)`, so a handle
    ///   that goes out of scope -- including one dropped by a cancelled
    ///   future -- SIGKILLs the client. This is the unobserved ending: the
    ///   handle is gone, so nothing is left to `wait()` on, and the reap is
    ///   tokio's orphan queue rather than yours. Prefer one of the two above
    ///   when the outcome matters.
    ///
    /// Outrig does not wait on a child it has given away, which is what makes
    /// the reap the caller's in the first two.
    ///
    /// What is killed is the **host-side `podman exec` client**, not the
    /// process it started: that runs in the container under conmon and
    /// survives its client. Stopping the workload means stopping the
    /// container.
    ///
    /// The client joins the caller's process group, so a terminal's Ctrl-C
    /// reaches it as well as the caller, and podman's client exits on it.
    /// Only [`crate::McpClient`]'s transports are spawned out of it.
    pub async fn exec_stdio(&self, cmd: &[String], options: &ExecOptions) -> Result<Child> {
        process::spawn_stdio(self.build_exec_argv(cmd, options)).await
    }

    /// [`Self::exec_stdio`], with the `podman exec` client in a process group
    /// of its own, so a Ctrl-C at the terminal does not reach it.
    ///
    /// The client exits on `SIGINT`, and the process it started then sees
    /// its stdin close. That is fatal for a process meant to outlive the
    /// interrupt, such as the session's Python interpreter, whose caller
    /// forwards the user's Ctrl-C deliberately instead.
    pub(crate) async fn exec_stdio_in_own_group(
        &self,
        cmd: &[String],
        options: &ExecOptions,
    ) -> Result<Child> {
        process::spawn_stdio(self.build_exec_argv(cmd, options).in_own_process_group()).await
    }

    /// [`Self::exec_stdio`], driven to completion: stdout and stderr are
    /// drained concurrently and returned with the exit status. A non-zero
    /// exit is reported in [`Output::status`], not as an error -- the command
    /// ran, and what it made of its arguments is the caller's to judge. A
    /// working directory the container does not have lands here too: podman
    /// exits non-zero and names the path on stderr.
    ///
    /// Its stdin is empty -- it reads end-of-file at once -- so a command that
    /// needs input goes through [`Self::exec_stdio`].
    pub async fn exec_capture(&self, cmd: &[String], options: &ExecOptions) -> Result<Output> {
        process::try_capture(self.build_exec_argv(cmd, options)).await
    }

    /// Stops the container, waiting up to `grace` for its PID 1 to exit on
    /// SIGTERM before podman kills it.
    ///
    /// An idle helper exits on SIGTERM under podman's reaping init (PID 1).
    /// The legacy `sleep infinity` path instead uses `--stop-signal=SIGKILL`
    /// to avoid waiting for an image entrypoint that ignores signals.
    pub async fn stop(mut self, grace: Duration) -> Result<()> {
        self.stop_inner(grace).await
    }

    /// The stop this container answers to.
    ///
    /// By id where there is one, because this handle can outlive the name. A
    /// stop that failed or timed out is *kept* for teardown to try again --
    /// and between those two moments the container can go away and free its
    /// name for something else, which a retry aimed at the name would then
    /// stop on this container's behalf. The removal has been scoped to the
    /// attempt label for exactly this reason; the stop had not been.
    ///
    /// `--ignore`: an already-gone container counts as stopped -- an
    /// entrypoint-stdio sidecar exits with its server and `--rm` removes it
    /// before this orderly stop runs. Other stop failures propagate.
    fn stop_cmd(&self, secs: &str) -> Cmd {
        Cmd::new("podman")
            .args(["stop", "--ignore", "-t"])
            .arg(secs)
            .arg(self.selector())
    }

    /// The command to actually run for `real`. Itself outside tests.
    fn engine_call(&self, real: Cmd) -> Cmd {
        #[cfg(test)]
        {
            let rendered = real.render();
            if let Some((_, stand_in)) = self
                .engine_override
                .iter()
                .find(|(fragment, _)| rendered.contains(fragment))
            {
                return stand_in.clone();
            }
        }
        real
    }

    /// How long one bounded engine call gets before it counts as wedged.
    fn engine_budget(&self, real: Duration) -> Duration {
        #[cfg(test)]
        if let Some(budget) = self.engine_budget {
            return budget;
        }
        real
    }

    /// [`stop`](Self::stop) through a borrow, for a holder that keeps the
    /// handle until the stop is done: a stop dropped part-way leaves it with
    /// the holder rather than to [`Drop`]'s detached removal.
    pub(crate) async fn stop_in_place(&mut self, grace: Duration) -> Result<()> {
        self.stop_inner(grace).await
    }

    /// [`stop`](Self::stop), handing the container back if it did not stop.
    ///
    /// `None` means it is gone and the handle with it. `Some` means it is
    /// still running, and carries both the failure and the handle -- because
    /// a container nothing holds has only [`Drop`]'s detached removal left,
    /// which reports nothing and which teardown cannot retry.
    ///
    /// This is the form for a caller compensating for some earlier failure:
    /// the handle comes back whether it is wanted or not, so keeping it is
    /// not something a call site can forget to do.
    pub async fn stop_or_keep(mut self, grace: Duration) -> Option<(OutrigError, Self)> {
        match self.stop_inner(grace).await {
            Ok(()) => None,
            Err(e) => Some((e, self)),
        }
    }

    async fn stop_inner(&mut self, grace: Duration) -> Result<()> {
        if self.ownership == ContainerOwnership::Attached {
            self.disposed = true;
            return Ok(());
        }

        let secs = grace.as_secs().to_string();
        let stop = self.stop_cmd(&secs);
        // Bounded, and not by `-t`: that is how long podman waits for the
        // *container's* processes before it kills them, and says nothing about
        // the client asking for it. A wedged client, or an engine that never
        // answers, would otherwise hold this await forever -- and this await
        // is on the path of every sidecar compensation and every shutdown, so
        // "forever" is the whole session. The budget is the grace the
        // container is owed plus the client's own floor on top of it.
        let stopped = process::try_capture_logged_until(
            self.engine_call(stop.clone()),
            "podman",
            self.transcript.as_ref(),
            process::Termination::Kill,
            // Saturating, because `grace` is a caller's number and
            // `Duration`'s `+` panics on overflow: a library caller passing
            // `Duration::MAX` -- or anything within `MIN_REMOVAL_BUDGET` of it
            // -- would have brought the process down before any cleanup ran.
            // Saturating gives such a caller what they asked for, which is a
            // budget longer than the machine will be up for.
            tokio::time::sleep(self.engine_budget(grace.saturating_add(MIN_REMOVAL_BUDGET))),
        )
        .await;
        match classify_engine_call(&stop, stopped) {
            EngineOutcome::Done => {}
            // `--ignore` covers a container gone before the stop looked it
            // up; one removed while the stop ran -- an entrypoint sidecar's
            // `--rm`, its server having just exited -- is reported missing all
            // the same. By id, which the engine never hands out twice, missing
            // is gone; by name it could be another's, and stays a failure.
            EngineOutcome::Failed(OutrigError::Process { stderr_tail, .. })
                if self.id.is_some() && stderr_tail.contains("no such container") => {}
            // Nothing here can tell whether the container stopped, so it is
            // not disposed of, and the obligation is not discharged: the
            // caller keeps a handle to try again through, and `Drop` still has
            // its detached removal.
            EngineOutcome::TimedOut => {
                return Err(stop.canceled_error());
            }
            EngineOutcome::Failed(e) => return Err(e),
        }
        // `--rm` in start() makes this redundant on the success path, but
        // run it defensively in case `--rm` got disabled or the daemon
        // failed to honor it. try_capture so a removal that finds nothing
        // doesn't turn into an error.
        //
        // Scoped to the attempt like the detached removals, and for the same
        // reason rather than a weaker version of it: the `podman stop` above
        // has already returned, so with `--rm` the container is gone and the
        // name is free *before* this command resolves it. That interval is
        // short, but "short" is not "absent", and what it costs is someone
        // else's container.
        //
        // Bounded, where it used to be an unbounded await whose result was
        // discarded: `rm -f` SIGKILLs rather than waiting, so a client still
        // running after this is wedged, not working, and `stop` must return
        // regardless. Stopping it cooperatively rather than dropping the
        // future is what makes the client confirmed gone on return -- this is
        // the last thing to touch the container name, and a podman client
        // still holding it is how the next run under that name fails.
        let removal_budget = grace.max(MIN_REMOVAL_BUDGET);
        let removal = removal_cmd(&self.name, self.attempt.as_deref()).cmd;
        let removed = process::try_capture_logged_until(
            self.engine_call(removal.clone()),
            "podman",
            self.transcript.as_ref(),
            process::Termination::Kill,
            tokio::time::sleep(self.engine_budget(removal_budget)),
        )
        .await;
        match classify_engine_call(&removal, removed) {
            EngineOutcome::Done => {}
            // A removal that did not answer has not removed anything that
            // anything here can see. It used to be handed to a detached retry
            // and then reported as a completed stop, which said "gone, and the
            // handle with it" about a container whose state was unknown --
            // and if the detached retries also failed, what was left had no
            // observable owner and nothing orderly coming for it. Reported
            // instead, with the handle intact: the caller decides whether to
            // try again or to abandon it to teardown, and `Drop` still has the
            // detached removal if the handle is let go.
            EngineOutcome::TimedOut => {
                return Err(removal.canceled_error());
            }
            // Neither disposed of nor discharged, so the caller keeps
            // something to try again through and `Drop` still has its detached
            // removal to fall back on. A stop that says it worked is how a
            // leak becomes nobody's.
            //
            // Holding the obligation here is also the second place the
            // name-versus-token distinction earns its keep, and it needs no
            // collision to reach: `start` passes `--rm`, so by the time a
            // removal has timed out the `podman stop` above has already run
            // and the container is very likely gone -- with its name free for
            // the next one. An obligation recorded as a name would have the
            // panic sweep reach that replacement; recorded as this attempt's
            // token, it can only ever reach what this attempt made.
            EngineOutcome::Failed(e) => return Err(e),
        }
        if let Some(attempt) = self.attempt.as_deref() {
            discharge(attempt);
        }
        self.disposed = true;
        Ok(())
    }

    /// Freeze every process in the container: `podman pause`, which stops
    /// them through the cgroup freezer, descendants included. Bounded as a
    /// stop is, so an engine that never answers is an error rather than a
    /// hang; a container outrig only borrowed is not its to freeze.
    pub(crate) async fn pause(&self) -> Result<()> {
        self.freezer("pause").await
    }

    /// Thaw what [`Container::pause`] froze: `podman unpause`.
    pub(crate) async fn unpause(&self) -> Result<()> {
        self.freezer("unpause").await
    }

    /// Whether the engine reports the container paused now: what a [`Container::pause`] that
    /// failed is checked against, since a pause can fail after it took. Bounded as a pause is.
    /// A container that is gone is not paused; a query that failed is an error, proving nothing.
    pub(crate) async fn is_paused(&self) -> Result<bool> {
        let cmd = self.engine_call(
            Cmd::new("podman")
                .args(["container", "inspect", "--format", "{{.State.Paused}}"])
                .arg(self.selector()),
        );
        let output = process::try_capture_logged_until(
            cmd.clone(),
            "podman",
            self.transcript.as_ref(),
            process::Termination::Kill,
            tokio::time::sleep(self.engine_budget(MIN_REMOVAL_BUDGET)),
        )
        .await?;
        parse_state_flag(self.selector(), "paused", &cmd, &output)
    }

    pub(crate) fn freezer_control(&self) -> Result<ContainerFreezer> {
        if self.ownership == ContainerOwnership::Attached {
            return Err(OutrigError::Configuration(format!(
                "container {:?} is not outrig's to freeze",
                self.name
            )));
        }
        Ok(ContainerFreezer {
            pause: self.engine_call(Cmd::new("podman").arg("pause").arg(self.selector())),
            unpause: self.engine_call(Cmd::new("podman").arg("unpause").arg(self.selector())),
            transcript: self.transcript.clone(),
            budget: self.engine_budget(MIN_REMOVAL_BUDGET),
        })
    }

    async fn freezer(&self, verb: &'static str) -> Result<()> {
        self.freezer_control()?.run(verb).await
    }

    /// The session transcript podman commands are logged to, if any. Cloned
    /// so mid-session container starts (e.g. `/sidecar add`) can log into
    /// the same `container.log`.
    pub fn transcript(&self) -> Option<Transcript> {
        self.transcript.clone()
    }
}

/// What `podman exec` into one container needs, held apart from its
/// [`Container`]: see [`Container::exec_target`].
#[derive(Debug, Clone)]
pub(crate) struct ExecTarget {
    selector: String,
    uid: u32,
    gid: u32,
    home: String,
    transcript: Option<Transcript>,
}

impl ExecTarget {
    /// `podman exec -i` of `cmd` as the session's user, with `options`'
    /// environment and working directory: see [`Container::build_exec_argv`].
    pub(crate) fn exec_argv(&self, cmd: &[String], options: &ExecOptions) -> Cmd {
        let mut c = Cmd::new("podman")
            .args(["exec", "-i"])
            .arg(format!("--user={}:{}", self.uid, self.gid))
            .arg("--env")
            .arg(format!("HOME={}", self.home));
        c = engine_env::push_resolved(c, "--env", &options.env);
        if let Some(workdir) = &options.workdir {
            c = c.arg("--workdir").arg(workdir);
        }
        c = c.arg(&self.selector);
        for arg in cmd {
            c = c.arg(arg);
        }
        c
    }

    /// The session transcript podman commands are logged to, if any.
    pub(crate) fn transcript(&self) -> Option<Transcript> {
        self.transcript.clone()
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if self.disposed || self.ownership == ContainerOwnership::Attached {
            return;
        }
        removal_cmd(&self.name, self.attempt.as_deref()).detach();
        if let Some(attempt) = self.attempt.as_deref() {
            discharge(attempt);
        }
    }
}

/// Ownership of a container this call is creating, covering the window
/// between the name being chosen and a [`Container`] existing to own it.
///
/// [`Drop`] for `Container` cannot cover that window -- there is no
/// `Container` yet -- and the panic sweep only runs on a panic, so a cancelled
/// or failed create used to leave the name in `TRACKED` forever and, if podman
/// had already made the container, the container running with nothing that
/// would remove it.
///
/// # Why this removes by label and not by name
///
/// A name is a request, not a claim. `podman run --name N` fails when N is
/// already in use, and that is an ordinary outcome -- a caller reusing a name,
/// a previous session that outlived its record, a container made by hand.
/// Removing N on the way out of that failure would destroy **someone else's
/// container**, which is a far worse outcome than the leak this guard exists
/// to prevent. The same is true under cancellation, where outrig never learns
/// why the command ended, and of a cleanup still in flight when the caller
/// retries under the same name.
///
/// So each attempt stamps a fresh random [`ATTEMPT_LABEL`] onto the container
/// it asks for, and the guard removes by that label. A run that failed on a
/// collision created nothing carrying the label, so it removes nothing -- the
/// distinction falls out of the mechanism rather than being a case anyone has
/// to remember.
///
/// The panic sweep now shares that selector rather than keeping its own. It
/// used to hold names and remove by them, so a panic landing while a start had
/// collided force-removed the container that already held the name -- this
/// argument, reached through a different trigger. What the registry holds is
/// the token, and [`pending_removals`] can build nothing else from it.
///
/// A label rather than a `--cidfile` because a label exists from the instant
/// the container does: it is part of the creation request, so there is no
/// interval in which podman has registered a container the guard cannot yet
/// name. A cidfile is written *after* creation, and a cancellation landing in
/// between would leave behind exactly the container this guard is for.
struct NameGuard {
    /// Identifies the container *this attempt* asked podman to create, and
    /// nothing else on the machine. The only thing this guard can name.
    attempt: String,
    /// Set by [`Self::release`]: the obligation belongs to a [`Container`]
    /// from then on.
    ///
    /// A flag rather than an emptied `attempt`, so the token is valid in every
    /// state this struct can be in. Encoding "released" by blanking the token
    /// would leave `Drop` reading a field that is a real token in one state
    /// and `""` in another, with a second field saying which -- the shape
    /// [`EngineIdentity`] exists to keep out of this module.
    released: bool,
}

impl NameGuard {
    /// Reserve `name`, registering the obligation this attempt now owes so the
    /// panic sweep can discharge it too.
    ///
    /// The guard keeps no copy of `name`. It is recorded against the token for
    /// [`is_tracked`] and diagnostics, and the guard cannot reach it -- so
    /// there is no state from which this guard could remove by name.
    fn reserve(name: &str) -> Self {
        let guard = Self {
            attempt: attempt_token(),
            released: false,
        };
        track(&guard.attempt, name);
        guard
    }

    /// The `--label` this attempt's container must carry for the guard to
    /// recognize it as its own.
    fn attempt_label(&self) -> String {
        format!("{ATTEMPT_LABEL}={}", self.attempt)
    }

    /// Hand the container to a constructed [`Container`], whose own `Drop`
    /// covers it from here on, and give it the attempt token so that its
    /// removals can be scoped the same way this one's are.
    ///
    /// The registry entry is deliberately left standing: the obligation
    /// changes owner rather than lapsing, so no instant exists in which the
    /// container podman made is owed nothing. `#[must_use]` because dropping
    /// the token on the floor here is what would orphan that entry.
    #[must_use]
    fn release(mut self) -> String {
        self.released = true;
        self.attempt.clone()
    }
}

impl Drop for NameGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        // Detached first, discharged second, never the reverse: a panic landing
        // between the two has to find the obligation still registered, so the
        // sweep re-issues a removal rather than finding nothing owed.
        removal_by_attempt(&self.attempt).detach();
        discharge(&self.attempt);
    }
}

/// The removal for a container this process created: by its attempt label
/// where that is known, and by name only where it is not.
///
/// One selector for every owned removal, rather than a filtered one in the
/// guard and a bare one everywhere else. The distinction bites hardest on a
/// removal that runs *later* than the call that owed it -- `Container::stop`'s
/// fallback after a spent budget, and `Drop for Container`, both of which are
/// detached and resolve their target whenever the engine gets to them. By then
/// the container can be gone and its name can belong to a replacement: a name
/// is a request, not a claim, and the label is the only part of the request
/// that is this attempt's alone. See [`NameGuard`] for the argument in full.
fn removal_cmd(name: &str, attempt: Option<&str>) -> Removal {
    match attempt {
        Some(token) => removal_by_attempt(token),
        // An attached container has no attempt of outrig's behind it, so
        // there is nothing to scope to. Nothing that reaches here removes
        // one: `Drop` and `stop` both return early for them.
        None => Removal {
            cmd: Cmd::new("podman").args(["rm", "-f"]).arg(name),
            reissue: Reissue::Once,
        },
    }
}

/// The removal for the container one attempt asked podman to create.
///
/// Takes no name, and that is the point rather than an economy: a caller
/// holding only this cannot build a removal that reaches a container this
/// process did not create. The panic sweep goes through here for exactly that
/// reason -- it used to hold names and remove by them, so a panic landing
/// while a start had collided force-removed whatever already held the name.
fn removal_by_attempt(attempt: &str) -> Removal {
    Removal {
        cmd: Cmd::new("podman")
            .args(["rm", "-f", "--filter"])
            .arg(format!("label={ATTEMPT_LABEL}={attempt}")),
        // The label is this attempt's alone, so re-issuing the removal later
        // can still only reach what this attempt made.
        reissue: Reissue::Safe,
    }
}

/// What a removal that has been run leaves for its caller.
enum EngineOutcome {
    /// It did what was asked. For a removal, that includes matching nothing:
    /// the filter form exits zero when `--rm` has already done the work.
    Done,
    /// The engine did not answer inside the budget. Nothing is known about the
    /// container, so the obligation is handed to a detached retry rather than
    /// dropped -- and that retry is what lets the handle be disposed of.
    TimedOut,
    /// It ran and did not work, or could not be run at all. Either way the
    /// container may still be there, under a name still spoken for.
    Failed(OutrigError),
}

/// Read a removal's outcome, the distinction being whether anything is still
/// owed afterwards.
///
/// A non-zero exit is a failure and was not treated as one: only the timeout
/// was, so podman refusing the removal -- a storage error, a container the
/// engine will not let go of -- read as success, and the handle was disposed
/// of on the strength of it. The filter form matches nothing when `--rm` has
/// already done the work and exits zero for that (measured against podman
/// 4.9.3), so a non-zero exit here is the engine saying it could not do what
/// was asked, not that there was nothing to do.
fn classify_engine_call(cmd: &Cmd, outcome: Result<Output>) -> EngineOutcome {
    match outcome {
        Ok(output) if output.status.success() => EngineOutcome::Done,
        Ok(output) => EngineOutcome::Failed(cmd.process_error(
            output.status.code(),
            process::tail_string(&output.stderr, process::STDERR_TAIL_LIMIT),
        )),
        Err(OutrigError::Canceled { .. }) => EngineOutcome::TimedOut,
        // It could not be run at all, which says nothing about whether the
        // container is gone.
        Err(e) => EngineOutcome::Failed(e),
    }
}

/// What the launch that made a [`Container`] established about it, for the
/// facts a handle cannot learn later. A borrowed handle has none, which is
/// why the default is every flag `false`.
#[derive(Clone, Copy, Default)]
struct LaunchFacts {
    /// The interceptor's resolver was baked in at `podman create`.
    dns_preconfigured: bool,
    /// The launch flags leave the container holding `CAP_NET_ADMIN`.
    net_admin: bool,
}

/// Everything podman knows one container by, in the two shapes there are.
///
/// The three names are not interchangeable and the difference is the whole
/// point: the *name* is what was asked for and can be granted again, the
/// *attempt* label is stamped on one request and scopes a removal to what that
/// request made, and the *id* is the engine's own and is never handed out
/// twice.
///
/// An enum rather than three fields with three `Option`s, so that "a container
/// outrig made, whose id it did not get" cannot be built at all. That state is
/// what makes a stop fall back to the name, and a handle kept for a retry can
/// outlive its name -- so the compiler refuses it here instead of a test
/// hoping to catch it at the other end.
enum EngineIdentity {
    /// One outrig created and is responsible for stopping and removing.
    Owned {
        name: String,
        attempt: String,
        id: ContainerId,
    },
    /// One outrig only borrowed: it neither stops nor removes it, and podman
    /// never told it an id.
    Borrowed { name: String },
}

/// The container id `podman create` or `podman run -d` printed, if what it
/// printed is one.
///
/// Podman writes the full 64-character hex id and nothing else on success, so
/// that is what is required. Taking any single token instead -- which this
/// did -- makes whatever a wrapper script, a shim, or an engine with a
/// different output format happens to print into a *container selector*, and
/// that selector is then what every stop this handle issues names.
///
/// `None` is not a fallback to the name here: the callers refuse to build a
/// handle without an id, so an unreadable answer fails the creation while the
/// guard that removes by attempt label is still armed. Only a container outrig
/// borrowed rather than made has no id, and it is never stopped.
fn engine_id(stdout: &[u8]) -> Option<ContainerId> {
    let printed = std::str::from_utf8(stdout).ok()?.trim();
    (printed.len() == PODMAN_ID_LEN && printed.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| ContainerId(printed.to_string()))
}

/// Podman's own id for one container, and only ever that.
///
/// A newtype with no `Default`, no `From<String>` and a private field, so the
/// single way to have one is [`engine_id`] reading it out of what the engine
/// printed. Without that, "the id" is a `String` like any other and every
/// fallback that produces one -- an empty default, the container's name --
/// type-checks, which is how the name this exists to avoid gets back in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContainerId(String);

impl ContainerId {
    fn as_str(&self) -> &str {
        &self.0
    }
}

/// What a creation that would not say what it made reports.
fn unidentified_container(name: &str, stdout: &[u8]) -> OutrigError {
    OutrigError::Configuration(format!(
        "podman did not report a container id for {name:?}; it printed {:?}, and \
         a handle that cannot name what it made can only name it by a name that \
         may later be something else's",
        process::tail_string(stdout, PODMAN_ID_LEN * 2)
    ))
}

/// A removal, and whether issuing it a second time could reach something else.
struct Removal {
    cmd: Cmd,
    reissue: Reissue,
}

impl Removal {
    /// Hand the removal to the supervisor, with the reissue policy its
    /// selector earns.
    fn detach(self) {
        crate::supervise::detach_cleanup(self.cmd, self.reissue);
    }
}

/// Reject a caller trying to set outrig's own bookkeeping label.
///
/// podman takes the last `--label` for a key, so a caller supplying this one
/// would replace the value the guard removes by and quietly disable it. The
/// internal label is also emitted *after* the caller's as defense in depth;
/// this is the half that says so rather than silently winning.
fn reject_reserved_labels(labels: &BTreeMap<String, String>) -> Result<()> {
    if labels.contains_key(ATTEMPT_LABEL) {
        return Err(OutrigError::Configuration(format!(
            "`{ATTEMPT_LABEL}` is reserved: outrig sets it per container-start attempt \
             so that a cancelled start removes what it created and nothing else"
        )));
    }
    Ok(())
}

/// Reject a bind-mount path carrying podman's `-v` field separator.
///
/// [`append_bind_mount`] renders each mount as one colon-joined
/// `<host>:<container>:<options>` value, so a `:` in either path makes a
/// fourth field that podman refuses -- at `podman run`, after the image is
/// acquired, naming neither the mount nor where it came from. Config
/// validation already refuses one (`MountRuleViolation::HostFieldSeparator` /
/// `ContainerFieldSeparator`); this holds a hand-built [`ContainerLaunchSpec`]
/// to the same rule, as [`reject_malformed_capabilities`] does for a
/// capability entry, so that the rendering below can stay a `format!`.
///
/// Not an injection: podman reads options only from the third field, which a
/// path cannot reach without pushing the real options past where podman stops
/// reading. This is about naming the malformed mount before podman sees it.
///
/// A `view = "primary"` sidecar's helper bind is checked too. Its container
/// side is outrig's own [`PRIMARY_VIEW_HELPER_MOUNT`] and its nsfs bind is
/// `/proc/<pid>/ns`, but the helper's *host* side is materialized into the
/// session directory, which `--session-dir` or a configured `session-root`
/// can put anywhere -- including under a name with a `:` in it. Left
/// unchecked, that bind reached podman with four fields and failed the
/// sidecar after the primary was up and bootstrapped.
fn reject_bind_mount_separators(launch: &ContainerLaunchSpec) -> Result<()> {
    let workspace = launch
        .workspace
        .as_ref()
        .map(|ws| ("workspace", ws.host.as_path(), ws.container.as_path()));
    let mounts = launch
        .mounts
        .iter()
        .map(|mount| ("mount", mount.host.as_path(), mount.container.as_path()));
    let helper = launch.primary_view.as_ref().map(|pv| {
        (
            "primary-view helper",
            pv.helper_host.as_path(),
            // The container side is a constant; paired here so the one loop
            // below reads both halves of every bind this spec renders.
            Path::new(PRIMARY_VIEW_HELPER_MOUNT),
        )
    });
    for (what, host, container) in workspace.into_iter().chain(mounts).chain(helper) {
        for (field, path) in [("host", host), ("container", container)] {
            if path.as_os_str().as_encoded_bytes().contains(&b':') {
                return Err(OutrigError::Configuration(format!(
                    "{what} {field} path {path:?} must not contain `:`: podman reads a `-v` \
                     value as `<host>:<container>[:<options>]`, so a path carrying one \
                     becomes a fourth field the engine refuses at launch"
                )));
            }
        }
    }
    Ok(())
}

/// Do not let a user bind hide the helper (or mount something beneath a file).
fn reject_pause_mount_conflicts(launch: &ContainerLaunchSpec) -> Result<()> {
    let destinations = launch
        .workspace
        .iter()
        .map(|ws| &ws.container)
        .chain(launch.mounts.iter().map(|mount| &mount.container));
    let helper = Path::new(pause::MOUNT);
    for destination in destinations {
        let destination = fold_container_path(destination);
        if helper.starts_with(&destination) || destination.starts_with(helper) {
            return Err(OutrigError::Configuration(format!(
                "bind destination {destination:?} conflicts with the idle helper at {}",
                pause::MOUNT
            )));
        }
    }
    Ok(())
}

/// Podman's `--init` executes a host binary mounted at `/run/podman-init`.
/// A bind over `/run` hides it and prevents startup. Check only idle starts:
/// entrypoint-stdio containers do not use `--init` and may still bind `/run`.
/// Treat `/var/run` as `/run` conservatively: common images symlink it there.
fn reject_init_mount_conflicts(launch: &ContainerLaunchSpec) -> Result<()> {
    let workspace = launch
        .workspace
        .as_ref()
        .map(|ws| ("workspace", ws.host.as_path(), ws.container.as_path()));
    let mounts = launch
        .mounts
        .iter()
        .map(|mount| ("mount", mount.host.as_path(), mount.container.as_path()));
    let init = Path::new("/run/podman-init");
    for (what, host, container) in workspace.into_iter().chain(mounts) {
        let mut destination = fold_container_path(container);
        if let Ok(suffix) = destination.strip_prefix("/var/run") {
            destination = Path::new("/run").join(suffix);
        }
        if init.starts_with(&destination) || destination.starts_with(init) {
            return Err(OutrigError::Configuration(format!(
                "{what} bind {host:?} -> {container:?} conflicts with podman's --init binary \
                 at /run/podman-init: mount only the needed subdirectory (for example \
                 /run/user) instead of /run or its common alias /var/run, and leave \
                 /run/podman-init unobstructed"
            )));
        }
    }
    Ok(())
}

/// Reject a `cap-add` or `cap-drop` entry that is not one capability name.
///
/// podman reads each `--cap-add`/`--cap-drop` value as a CSV list: it would
/// take `SYS_ADMIN,NET_ADMIN` as two capabilities and `"NET_ADMIN"` as one
/// with its quotes removed. Config validation already allows only a name, and
/// a hand-built spec is held to the same, so that
/// [`ContainerCapabilities::grants_net_admin`] reads what podman is given
/// instead of re-implementing its parser -- a spelling it misread would leave
/// a container holding `CAP_NET_ADMIN` under network interception. Case and a
/// `CAP_` prefix stay allowed, since podman accepts both.
fn reject_malformed_capabilities(capabilities: &ContainerCapabilities) -> Result<()> {
    let lists = [
        ("cap-drop", &capabilities.cap_drop),
        ("cap-add", &capabilities.cap_add),
    ];
    for (field, entries) in lists {
        for entry in entries {
            if canonical_capability_name(entry).is_none() {
                return Err(OutrigError::Configuration(format!(
                    "`{field}` entry {entry:?} is not a capability name: write one name per \
                     entry, such as \"NET_RAW\" or \"CAP_NET_RAW\""
                )));
            }
        }
    }
    Ok(())
}

/// A value no other container on the machine carries, so a removal scoped to
/// it cannot reach anything this process did not ask for.
fn attempt_token() -> String {
    use rand::Rng;

    let mut buf = [0_u8; 16];
    rand::rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Best-effort, fire-and-forget `podman rm -f <name>`, for a caller that must
/// reap a container it holds no [`Container`] handle for.
///
/// **No caller in this workspace.** The session watcher was the one, and it now
/// stamps and selects its own label instead. This stays because it is published
/// surface, not because anything here needs it; whether it should survive the
/// next surface review is recorded in
/// `plan/next/removal-cmd-has-an-arm-nothing-reaches.md`.
///
/// Synchronous, detached, and needs no tokio runtime, so it is safe from a
/// `Drop`. It goes through `crate::supervise`, so the `podman rm` it starts
/// is reaped rather than left a zombie for the life of the process.
///
/// The one removal here that selects by name, and the only one left. That is
/// sound for this caller for the same reason it is for `Drop for Container`:
/// outrig chose the name and is known to have created what holds it. It is
/// still a name rather than a claim, which is why it is issued once --
/// `Reissue::Safe` would let a retry land after the name had moved on.
///
/// The cleanup layers inside this module do *not* come through here. Each of
/// them holds an attempt token and removes by `removal_by_attempt`.
pub fn force_remove_detached(name: &str) {
    crate::supervise::detach_cleanup(
        Cmd::new("podman").args(["rm", "-f"]).arg(name),
        Reissue::Once,
    );
}

fn build_podman_run_cmd(
    image: &ImageTag,
    name: &str,
    launch: &ContainerLaunchSpec,
    selinux: bool,
    attempt_label: &str,
    pause_helper: Option<&Path>,
) -> Cmd {
    build_idle_cmd(
        false,
        image,
        name,
        launch,
        selinux,
        attempt_label,
        pause_helper,
    )
}

/// The argv of [`build_podman_run_cmd`] as a `podman create`, for
/// [`Container::start_named_held`], with the interceptor's resolver baked in.
fn build_podman_held_cmd(
    image: &ImageTag,
    name: &str,
    launch: &ContainerLaunchSpec,
    selinux: bool,
    attempt_label: &str,
    pause_helper: Option<&Path>,
) -> Cmd {
    build_idle_cmd(
        true,
        image,
        name,
        launch,
        selinux,
        attempt_label,
        pause_helper,
    )
}

/// What the two builders above share: an idle container under podman's
/// reaping init as PID 1. `held` makes it a
/// `podman create` that [`Container::release`] starts later, and with that
/// the resolver is baked in: nothing can install it in a container that has
/// not started.
fn build_idle_cmd(
    held: bool,
    image: &ImageTag,
    name: &str,
    launch: &ContainerLaunchSpec,
    selinux: bool,
    attempt_label: &str,
    pause_helper: Option<&Path>,
) -> Cmd {
    let verb: &[&str] = if held {
        &["create", "--rm"]
    } else {
        &["run", "-d", "--rm"]
    };
    let cmd = Cmd::new("podman")
        .args(verb)
        // `sleep` cannot reap orphaned exec workloads. Let podman's init be
        // PID 1 for both run and held-create, or zombies consume pids.max.
        .arg("--init")
        // Preserve immediate teardown of idle containers, even if an image's
        // ENTRYPOINT ignores signals. Entrypoint-stdio servers keep their own
        // stop policy in build_podman_create_cmd.
        .arg(if pause_helper.is_some() {
            "--stop-signal=SIGTERM"
        } else {
            "--stop-signal=SIGKILL"
        })
        .args(["--name"])
        .arg(name);
    let mut cmd = append_launch_flags(cmd, launch, selinux);
    if held {
        cmd = append_intercept_dns(cmd);
    }
    if let Some(helper) = pause_helper {
        cmd = append_bind_mount(
            cmd,
            helper,
            Path::new(pause::MOUNT),
            MountAccess::ReadOnly,
            selinux.then_some("Z"),
        )
        .args(["--entrypoint", pause::MOUNT]);
    }
    // After the caller's labels, so podman's last-wins parsing cannot let one
    // of theirs displace the value cleanup removes by.
    cmd = cmd.arg("--label").arg(attempt_label).arg(image.as_str());
    if pause_helper.is_some() {
        // An explicit --entrypoint also clears the image's CMD in podman.
        cmd
    } else {
        cmd.args(["sleep", "infinity"])
    }
}

/// Point the container's resolver at the interceptor, at create time.
fn append_intercept_dns(cmd: Cmd) -> Cmd {
    cmd.args(["--dns", crate::network::INTERCEPT_DNS_NAMESERVER])
        .args(["--dns-option", crate::network::INTERCEPT_DNS_OPTION])
}

/// `podman create` argv for an entrypoint-stdio container: the image's
/// ENTRYPOINT is the process, `--interactive` so stdin stays open for the
/// later `podman start --attach --interactive`, and `--rm` so container
/// lifetime equals server lifetime. `env` becomes `--env` flags because there
/// is no later exec to carry it; `intercept_dns` bakes the interceptor's
/// resolver in via `--dns` for the same reason.
///
/// `args` is the trailing argv, after the image ref. podman appends it to an
/// exec-form ENTRYPOINT and *replaces* CMD, so it is for images whose server
/// is an ENTRYPOINT. Empty `args` emits nothing, leaving the argument vector
/// byte-identical to the pre-`args` one.
///
/// `ctr_log` is the file conmon writes the container's output to: the driver
/// is pinned to a file log, because the host's default is often `journald`,
/// which outrig cannot read back, and the file is named, because podman's own
/// is out of reach. See [`CtrLog`]. Without one the container logs as the host
/// says, and the argument vector is the one it was before.
fn build_podman_create_cmd(
    options: &ContainerCreateOptions,
    selinux: bool,
    attempt_label: &str,
    ctr_log: Option<&Path>,
) -> Cmd {
    let mut cmd = Cmd::new("podman")
        .args(["create", "--name"])
        .arg(&options.name);
    cmd = append_launch_flags(cmd, &options.launch, selinux);

    if options.intercept_dns {
        cmd = append_intercept_dns(cmd);
    }
    // `HOME` first, so a configured `env` entry of the same name wins: podman
    // takes the last `--env` for a key. A `view = "primary"` payload is the
    // only container process that gets one from here -- everything else is
    // either exec'd (`build_exec_argv` carries it) or runs as the user its own
    // image expects.
    if let Some(pv) = &options.launch.primary_view {
        cmd = cmd.arg("--env").arg(format!("HOME={}", pv.payload_home));
    }
    cmd = engine_env::push_resolved(cmd, "--env", &options.env);

    // After the caller's labels; see `build_podman_run_cmd`.
    cmd = cmd
        .arg("--label")
        .arg(attempt_label)
        .args(["--interactive", "--rm"]);
    if let Some(path) = ctr_log {
        // The host's `log_tag` must stay off this container: conmon exits on a
        // tag with a file log, so a host that sets one would fail every `podman
        // init`, and podman 6 refuses the create (a tag is for `journald`
        // alone). Neither of the first two flags is enough on every podman, so
        // both are given. `json-file`, podman's documented alias for `k8s-file`
        // (conmon is handed `k8s-file:<path>` either way), is spared the host's
        // tag through podman 5.8, which `k8s-file` is not, but podman 6 spares
        // no driver. An empty `tag` counts as one already given from podman
        // 5.5.1, but before that the host's tag replaces it. The cap bounds a
        // chatty server's stdout, which the log holds too, and is far above
        // what a startup writes.
        cmd = cmd
            .arg("--log-driver=json-file")
            .arg("--log-opt=tag=")
            .arg("--log-opt=max-size=1mb")
            .arg(format!("--log-opt=path={}", path.display()));
    }
    cmd.arg(options.image.as_str()).args(&options.args)
}

/// Flags shared by `podman run` and `podman create`: labels, workspace and
/// extra bind mounts, keep-id, workspace workdir, capability policy, device
/// passthrough, the hardening tail, `--http-proxy=false`, and
/// `--image-volume=ignore`.
/// `--security-opt=no-new-privileges` is part of that tail only when the
/// launch spec keeps it, and each `unmask` entry follows it as a second
/// `--security-opt`.
fn append_launch_flags(mut cmd: Cmd, launch: &ContainerLaunchSpec, selinux: bool) -> Cmd {
    for (key, value) in &launch.labels {
        cmd = cmd.arg("--label").arg(format!("{key}={value}"));
    }

    if let Some(workspace) = &launch.workspace {
        cmd = append_bind_mount(
            cmd,
            &workspace.host,
            &workspace.container,
            workspace.access,
            selinux.then_some("Z"),
        );
    }
    for mount in &launch.mounts {
        let relabel = selinux.then_some(if mount.shared { "z" } else { "Z" });
        cmd = append_bind_mount(cmd, &mount.host, &mount.container, mount.access, relabel);
    }

    // A `view = "primary"` sidecar binds the primary's nsfs directory and the
    // launcher. Both use a plain `:ro` and bypass `append_bind_mount`: podman's
    // SELinux `,Z` relabels the source, which is wrong (and fails) for
    // `/proc/<pid>/ns`. Bind the nsfs *directory*, not the file -- podman forces
    // `MS_REC` on a `-v`, which nsfs rejects on a single file.
    // ...then the userns: a primary-view sidecar must be in the user namespace
    // that *owns* the primary's mount namespace, so `setns` is permitted; every
    // other container keeps `--userns=keep-id`. Emitted together with the binds
    // since nothing goes between them.
    match &launch.primary_view {
        Some(pv) => {
            cmd = cmd.arg("-v").arg(format!(
                "/proc/{}/ns:{PRIMARY_VIEW_NS_MOUNT}:ro",
                pv.primary_pid
            ));
            cmd = cmd.arg("-v").arg(format!(
                "{}:{PRIMARY_VIEW_HELPER_MOUNT}:ro",
                pv.helper_host.display()
            ));
            cmd = cmd.arg(format!("--userns=container:{}", pv.primary_container));
        }
        None => cmd = cmd.arg("--userns=keep-id"),
    }
    if let Some(workspace) = &launch.workspace {
        cmd = cmd.arg("-w").arg(&workspace.container);
    }

    cmd = append_capability_flags(cmd, &launch.capabilities);
    // The launcher's join needs `PRIMARY_VIEW_ADDED_CAPS`, scoped to the
    // rootless user namespace.
    if launch.primary_view.is_some() {
        for capability in PRIMARY_VIEW_ADDED_CAPS {
            cmd = cmd.arg(format!("--cap-add={capability}"));
        }
    }
    for device in &launch.devices {
        cmd = cmd.arg(format!("--device={device}"));
    }
    if launch.no_new_privileges {
        cmd = cmd.arg("--security-opt=no-new-privileges");
    }
    // One flag per entry rather than podman's colon-joined form: the lowering
    // stays trivial and a failed launch's argv stays readable.
    for path in &launch.unmask {
        cmd = cmd.arg(format!("--security-opt=unmask={path}"));
    }
    if launch.primary_view.is_some() {
        cmd = cmd.arg("--entrypoint").arg(PRIMARY_VIEW_HELPER_MOUNT);
    }
    // podman copies the client's `http_proxy`, `https_proxy`, `ftp_proxy`,
    // `no_proxy` and their uppercase forms into the container unless told not
    // to, and the client inherits outrig's environment -- so a proxy URL's
    // `user:password@` was readable by everything the agent ran (#455). A
    // container gets a proxy only from an `env` entry that names it.
    cmd = cmd.arg("--http-proxy=false");
    // No volume for the image's `VOLUME`s: the path keeps what the image's
    // layers put there, and a write to it lands in the container's own layer,
    // which `--rm` removes with it. An anonymous volume is not removed with
    // it when `podman start --attach` is what acts on `--rm`, as it is for an
    // entrypoint-stdio server (measured against podman 5.7), and each one
    // left behind held one of podman's `num_locks` until no launch could get
    // one (#214). The cost is that a declared path the layers never create is
    // absent rather than an empty mount. `tmpfs` would mount it without
    // leaking, but holds what is written there in memory.
    cmd.arg("--image-volume=ignore").arg("--pull=never")
}

fn append_capability_flags(mut cmd: Cmd, capabilities: &ContainerCapabilities) -> Cmd {
    match capabilities.profile {
        CapabilityProfile::Default => {}
        CapabilityProfile::NoNetRaw => {
            cmd = cmd.arg("--cap-drop=NET_RAW");
        }
        CapabilityProfile::DropAll => {
            cmd = cmd.arg("--cap-drop=ALL");
        }
    }

    // The same name `grants_net_admin` compares. A launch refuses an entry
    // that has none ([`reject_malformed_capabilities`]), so the raw entry is
    // only what a caller bypassing that check would have sent anyway.
    let flag_value = |entry: &String| canonical_capability_name(entry).unwrap_or(entry.clone());
    for capability in &capabilities.cap_drop {
        cmd = cmd.arg(format!("--cap-drop={}", flag_value(capability)));
    }
    for capability in &capabilities.cap_add {
        cmd = cmd.arg(format!("--cap-add={}", flag_value(capability)));
    }

    cmd
}

/// One `-v <host>:<container>:<options>`. Neither path may contain a `:` --
/// [`reject_bind_mount_separators`] refuses a spec whose does, before anything
/// is started -- so the colons here are the engine's field separators and
/// nothing else.
///
/// `relabel` is podman's SELinux option, `Z` or `z`, or `None` off SELinux.
fn append_bind_mount(
    cmd: Cmd,
    host: &Path,
    container: &Path,
    access: MountAccess,
    relabel: Option<&str>,
) -> Cmd {
    let mut opts = match access {
        MountAccess::ReadOnly => "ro".to_string(),
        MountAccess::ReadWrite => "rw".to_string(),
    };
    if let Some(relabel) = relabel {
        opts.push(',');
        opts.push_str(relabel);
    }
    cmd.arg("-v")
        .arg(format!("{}:{}:{opts}", host.display(), container.display()))
}

/// Every removal the panic sweep would issue right now, one per outstanding
/// obligation and each scoped to the attempt that owes it.
///
/// Separate from the sweep for two reasons, the second of which is the one
/// that was a defect. It lets the sweep be asserted on without a process
/// panic. And it builds the commands under the lock and spawns them outside
/// it: the hook used to `Command::spawn` -- and, through [`crate::supervise`],
/// possibly start a thread -- while still holding the registry, from a
/// panicking thread.
///
/// `try_lock` rather than `lock`. The hook runs at the panic site before
/// unwinding, so a thread that panics while holding the registry would re-lock
/// a non-reentrant mutex on itself and hang there. A sweep that gives up is a
/// leak; one that deadlocks is a process that never finishes dying.
///
/// A registry that will not come free is left alone. Giving up costs a sweep;
/// waiting would cost the panic report, or the exit, itself.
fn pending_removals() -> Vec<Removal> {
    match TRACKED.try_lock() {
        Ok(guard) => removals_for(&guard),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => removals_for(&poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => Vec::new(),
    }
}

/// The removals `tracked` owes. Pure, and separate from acquiring the lock, so
/// a caller that can afford to wait for the registry does not have to inherit
/// the sweep's refusal to.
fn removals_for(tracked: &BTreeMap<String, String>) -> Vec<Removal> {
    tracked
        .keys()
        .map(|attempt| removal_by_attempt(attempt))
        .collect()
}

/// The panic sweep: detach every removal still owed. What both of its
/// triggers run.
fn sweep() {
    for removal in pending_removals() {
        removal.detach();
    }
}

/// `sweep`, armed for the calling process and no other (#272). A forked child
/// ([`crate::nsfork`]) inherits the registry and every trigger armed before its
/// fork, but the containers are its parent's: a sweep from the child would
/// remove them all out from under the parent. The pid is taken here, when the
/// trigger is armed, and compared when it fires; `getpid` is async-signal-safe,
/// so that is as safe to ask in a child that has just panicked as anywhere.
///
/// `sweep` is supplied, as it is to [`on_unwind`], so a test can watch for it
/// without spawning `podman`.
fn arm(sweep: impl Fn()) -> impl Fn() {
    let owner = std::process::id();
    move || {
        if std::process::id() == owner {
            sweep();
        }
    }
}

/// Run `f`, and if a panic unwinds out of it, replay every outstanding
/// attempt's label-scoped removal before letting the panic carry on.
///
/// This is the panic sweep for an ordinary, unwinding build, and it belongs
/// around `main`'s body. It sweeps for a panic that is ending the process and
/// for no other, which only a frame this far out can tell.
///
/// The panic site cannot. The sweep used to run from a panic hook, which runs
/// where the panic is raised, before anything has had the chance to catch it
/// -- so a panic tokio's task harness would contain, in a subagent round, an
/// MCP service, or a watcher, removed every container of a session that then
/// carried on without them (#349). No test made at the panic site fixes that.
/// A `current_thread` runtime polls its tasks on the thread that drives it, so
/// "the main thread" includes them; and "outside any task" misses a task's
/// panic that its caller re-raises with [`std::panic::resume_unwind`], which
/// ends the process without calling a hook at all.
///
/// A panic that has left `f` is one nothing inside `f` caught, and by the time
/// it arrives the unwind has dropped everything `f` owned: every [`Container`]
/// on the way out and, if `f` held the runtime, every task's future with it.
/// Each of those has already detached its own removal and discharged its
/// obligation. What the sweep finds is what `Drop` could not reach -- a handle
/// another thread owns, or one that was leaked.
///
/// The panic is resumed rather than raised again, so the hook does not run a
/// second time and the report and exit status are the ones the panic already
/// had. The sweep runs after the catch, not from a guard's `Drop` during the
/// unwind, so a fault inside it is an ordinary panic rather than an abort.
///
/// It sweeps only in the process that called it. A forked child inherits this
/// frame and the registry, but the containers are its parent's, so a panic that
/// reaches the sweep there removes nothing.
///
/// # Where to put it
///
/// Around the outermost frame that can panic: `main`'s body, after
/// [`install_panic_hook`]. Anything further out that catches a panic makes the
/// sweep wrong, because it would remove the containers of a process that goes
/// on.
///
/// # What it does not cover
///
/// A panic that does not unwind -- every panic in a `panic = "abort"` build,
/// which [`install_panic_hook`] covers instead, and a panic in a destructor
/// while another is unwinding, which nothing can.
///
/// # Example
///
/// ```no_run
/// fn main() -> std::process::ExitCode {
///     outrig::container::install_panic_hook();
///     outrig::container::with_panic_sweep(|| {
///         // Start containers and run the session.
///         std::process::ExitCode::SUCCESS
///     })
/// }
/// ```
pub fn with_panic_sweep<T>(f: impl FnOnce() -> T) -> T {
    on_unwind(f, arm(sweep))
}

/// [`with_panic_sweep`] with the sweep supplied, so a test can watch for it
/// without spawning `podman`.
fn on_unwind<T>(f: impl FnOnce() -> T, sweep: impl FnOnce()) -> T {
    // Unwind safety is about state a panic left half-updated being observed
    // afterwards, and nothing observes it: the payload goes straight back to
    // unwinding.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(payload) => {
            sweep();
            std::panic::resume_unwind(payload)
        }
    }
}

/// In a `panic = "abort"` build, install a process-wide panic hook that
/// replays every outstanding attempt's label-scoped removal before delegating
/// to the previous hook. In an unwinding build, install nothing:
/// [`with_panic_sweep`] is the sweep there. Idempotent -- safe to call from
/// multiple `main`s.
///
/// The build decides because it is the one thing that settles, at the panic
/// site, whether a panic ends the process. Under `abort` every panic does and
/// no destructor runs after it, so a hook is the only layer left that can act,
/// and it is never wrong to. Under `unwind` a hook cannot know, and acting
/// anyway is what removed the containers of a session that survived a task's
/// panic (#349).
///
/// The hook sweeps only in the process that installed it, as
/// [`with_panic_sweep`] does. A forked child inherits the hook, but the
/// containers are its parent's.
///
/// Not to be installed from a test. It is process-wide and `OnceLock`-guarded,
/// so in an abort build one test installing it makes every *other* failing
/// test in that binary sweep obligations it does not own.
pub fn install_panic_hook() {
    // `cfg!` rather than `#[cfg]`, so the hook is still compiled and linted in
    // the unwinding builds that never install it.
    if !cfg!(panic = "abort") {
        return;
    }
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let prev = std::panic::take_hook();
        let armed = arm(sweep);
        std::panic::set_hook(Box::new(move |info| {
            armed();
            prev(info);
        }));
    });
}

/// The registry, read or written through a poisoned lock rather than around
/// it.
///
/// One policy for every accessor, because they used to disagree: `track` and
/// `discharge` skipped on poison while the sweep read through it, so one
/// panicking thread would quietly stop obligations being *recorded* and
/// *discharged* while leaving the sweep to act on a snapshot that no longer
/// moved. Every mutation here is a single `insert` or `remove`, so a panic
/// cannot leave the map half-written and there is no invariant for poisoning
/// to protect -- and refusing the map after some other thread panicked
/// disables the last-resort layer at the moment it exists for.
fn tracked() -> std::sync::MutexGuard<'static, BTreeMap<String, String>> {
    TRACKED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Register the obligation `attempt` owes, under the name it asked podman for.
fn track(attempt: &str, name: &str) {
    tracked().insert(attempt.to_string(), name.to_string());
}

/// Discharge the obligation `attempt` owed.
///
/// A no-op for a token that owes nothing, which is what lets `Drop for
/// Container` run after a `stop` that already discharged, and what keeps one
/// attempt's failure from touching another's entry.
fn discharge(attempt: &str) {
    tracked().remove(attempt);
}

/// A session id in the shape `outrig run` mints: a UTC timestamp,
/// `yyyymmddTHHMMSS`, then eight hex digits of randomness. [`Container::start`]
/// names its container by one, and `Outrig::launch` mints one when its
/// `LaunchSpec` names no session. Eight, as `outrig run`'s are since #382:
/// sessions under different roots share podman's container names, so the
/// width is what keeps two launches in the same second from colliding.
pub(crate) fn mint_session_id() -> String {
    use jiff::ZonedDateTime;
    use rand::Rng;

    let ts = ZonedDateTime::now()
        .with_time_zone(jiff::tz::TimeZone::UTC)
        .strftime("%Y%m%dT%H%M%S");
    format!("{ts}-{:08x}", rand::rng().next_u32())
}

/// Whether `caps`, the trimmed output of `podman inspect --format
/// {{.EffectiveCaps}} {{.BoundingCaps}}`, lists `CAP_NET_ADMIN` in either set.
///
/// Podman prints a `[]string` as a Go template renders one: bracketed and
/// space-separated, e.g. `[CAP_CHOWN CAP_NET_ADMIN CAP_SYS_CHROOT]`. Tokenized
/// on anything that is not part of a capability name rather than matched as a
/// substring, so a name this never sees cannot coincide with one that
/// contains `NET_ADMIN` as a piece of something longer -- there is none today,
/// but the parse does not depend on that staying true.
fn caps_grant_net_admin(caps: &str) -> bool {
    caps.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|token| token == "CAP_NET_ADMIN")
}

fn parse_container_inspect(name: &str, stdout: &[u8]) -> Result<ContainerInspect> {
    let value: Value = serde_json::from_slice(stdout).map_err(|source| {
        OutrigError::Configuration(format!("podman inspect {name:?}: invalid JSON: {source}"))
    })?;
    let object = value
        .as_array()
        .and_then(|items| items.first())
        .and_then(Value::as_object)
        .ok_or_else(|| {
            OutrigError::Configuration(format!(
                "podman inspect {name:?}: expected a non-empty JSON array"
            ))
        })?;

    let running = object
        .get("State")
        .and_then(|state| state.get("Running"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let image = object
        .get("ImageName")
        .and_then(Value::as_str)
        .or_else(|| {
            object
                .get("Config")
                .and_then(|config| config.get("Image"))
                .and_then(Value::as_str)
        })
        .or_else(|| object.get("Image").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            OutrigError::Configuration(format!("podman inspect {name:?}: missing image name"))
        })?;

    Ok(ContainerInspect {
        image_tag: ImageTag::new(image),
        running,
    })
}

/// Whether any outstanding obligation asked podman for `name`.
///
/// A scan rather than a lookup, because the obligation is keyed by the attempt
/// token and not by the name. Two live reservations of one name both answer to
/// this, and it stays true until the last of them is discharged.
#[cfg(any(test, feature = "e2e"))]
pub fn is_tracked(name: &str) -> bool {
    tracked().values().any(|asked_for| asked_for == name)
}

async fn selinux_enforcing() -> bool {
    if let Ok(out) = process::try_capture(Cmd::new("getenforce")).await
        && out.status.success()
    {
        return String::from_utf8_lossy(&out.stdout).trim() == "Enforcing";
    }
    match tokio::fs::read_to_string("/sys/fs/selinux/enforce").await {
        Ok(s) => s.trim() == "1",
        Err(_) => false,
    }
}

/// Whether `diff`, the output of `podman diff --format json`, lists
/// `/etc/passwd` as added or changed. That is an object -- `{}` when nothing
/// changed, else a list of paths under each kind that has any -- so anything
/// that is not one is no answer, and counts as listing it: nothing then shows
/// the file unchanged. The path is looked for as a quoted string, which is how it
/// appears whatever the kinds are called.
fn diff_lists_passwd(diff: &[u8]) -> bool {
    let text = String::from_utf8_lossy(diff);
    !text.trim_start().starts_with('{') || text.contains("\"/etc/passwd\"")
}

/// Fail closed: only Podman's specific missing-container diagnostic establishes
/// absence. Unknown diagnostics (including new engine versions) remain errors.
/// Read a `podman container inspect` of one boolean field of a container's state -- `what`
/// it says, for the error -- where a container that is gone reads `false`.
fn parse_state_flag(name: &str, what: &str, cmd: &Cmd, output: &Output) -> Result<bool> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        // Podman 4.x prints the name bare; newer versions quote it.
        let missing = [
            format!("Error: no such container {name}"),
            format!("Error: no such container {name:?}"),
        ];
        if output.status.code() == Some(125) && missing.iter().any(|msg| stderr.trim() == msg) {
            return Ok(false);
        }
        return Err(cmd.process_error(output.status.code(), stderr.into_owned()));
    }
    match output.stdout.trim_ascii() {
        b"true" => Ok(true),
        b"false" => Ok(false),
        _ => Err(OutrigError::Configuration(format!(
            "podman returned an invalid {what} state for container {name:?}: {:?}",
            String::from_utf8_lossy(&output.stdout)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EnvValue;

    #[tokio::test]
    async fn idle_launch_uses_the_inspected_image_even_if_its_tag_moves() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "OUTRIG_PAUSE_IMAGE_TEST";
        if !pause::is_available() {
            return;
        }
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = PathBuf::from(dir);
            let requested = ImageTag::new("local:changing");
            for held in [false, true] {
                let container = Container::launch_named(
                    &requested,
                    ContainerLaunchSpec::default(),
                    format!("outrig-pinned-{held}"),
                    None,
                    held,
                )
                .await
                .unwrap();
                assert_eq!(container.image_tag(), &requested);
                let noexec = nix::sys::statvfs::statvfs("/tmp")
                    .unwrap()
                    .flags()
                    .contains(nix::sys::statvfs::FsFlags::ST_NOEXEC);
                let fallback = noexec || std::env::var_os("OUTRIG_PAUSE_EXPECT_FALLBACK").is_some();
                assert_eq!(container.pause_helper.is_none(), fallback);
                if held {
                    container.release().await.unwrap();
                }
                let args = std::fs::read_to_string(dir.join("launch")).unwrap();
                assert!(args.lines().any(|arg| arg == "a".repeat(64)), "{args}");
                if fallback {
                    assert!(args.ends_with("sleep\ninfinity\n"), "{args}");
                    assert!(!args.lines().any(|arg| arg == "--entrypoint"), "{args}");
                }
                assert!(!args.lines().any(|arg| arg == requested.as_str()), "{args}");
                assert_eq!(
                    std::fs::read_to_string(dir.join("current-tag"))
                        .unwrap()
                        .trim(),
                    "b".repeat(64)
                );
                container.stop(Duration::from_secs(1)).await.unwrap();
            }
            return;
        }
        // Isolate PATH in a subprocess, and place its engine stub beside the
        // test executable so a noexec /tmp does not break the fixture itself.
        let exe = std::env::current_exe().unwrap();
        let dir = tempfile::Builder::new()
            .prefix("pause-image-test-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(exe.parent().unwrap())
            .unwrap();
        let podman = dir.path().join("podman");
        std::fs::write(
            &podman,
            format!(
                r#"#!/bin/sh
case "$1" in
  image)
    # Report image A's policy, then retag the requested name to image B.
    printf '%s\n' '{{"Id":"{a}","Entrypoint":null}}'
    printf '%s\n' '{b}' > "$OUTRIG_PAUSE_IMAGE_TEST/current-tag"
    ;;
  run|create)
    printf '%s\n' "$@" > "$OUTRIG_PAUSE_IMAGE_TEST/launch"
    printf '%s\n' '{c}'
    ;;
  init|start|stop|rm) ;;
  *) exit 1 ;;
esac
"#,
                a = "a".repeat(64),
                b = "b".repeat(64),
                c = "c".repeat(64)
            ),
        )
        .unwrap();
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths(std::iter::once(dir.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let output = tokio::process::Command::new(exe)
            .args([
                "--exact",
                "container::tests::idle_launch_uses_the_inspected_image_even_if_its_tag_moves",
                "--nocapture",
            ])
            .env(CHILD, dir.path())
            .env("PATH", path)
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
    fn idle_launch_helper_and_fallback_argv_for_run_and_held_create() {
        for held in [false, true] {
            for selinux in [false, true] {
                for helper in [None, Some(Path::new("/tmp/helper/outrig-pause"))] {
                    let args = argv(build_idle_cmd(
                        held,
                        &ImageTag::new("local:test"),
                        "test",
                        &ContainerLaunchSpec::default(),
                        selinux,
                        "org.outrig.attempt=test",
                        helper,
                    ));
                    assert!(args.contains(&"--init".to_string()));
                    assert_eq!(args[1], if held { "create" } else { "run" });
                    if helper.is_some() {
                        assert_eq!(args.last().unwrap(), "local:test");
                        assert!(args.windows(2).any(|w| w == ["--entrypoint", pause::MOUNT]));
                        let mount = format!(
                            "/tmp/helper/outrig-pause:/outrig-pause:ro{}",
                            if selinux { ",Z" } else { "" }
                        );
                        assert!(args.windows(2).any(|w| w == ["-v", &mount]));
                        assert!(args.contains(&"--stop-signal=SIGTERM".to_string()));
                        assert!(!args.contains(&"sleep".to_string()));
                    } else {
                        assert_eq!(&args[args.len() - 3..], ["local:test", "sleep", "infinity"]);
                        assert!(!args.contains(&"--entrypoint".to_string()));
                        assert!(args.contains(&"--stop-signal=SIGKILL".to_string()));
                    }
                }
            }
        }
    }

    #[test]
    fn idle_helper_mount_conflicts_are_rejected() {
        for destination in [
            "/",
            "/outrig-pause",
            "/outrig-pause/child",
            "/other/../outrig-pause",
        ] {
            let launch = ContainerLaunchSpec::workspace("/host", destination);
            assert!(
                reject_pause_mount_conflicts(&launch).is_err(),
                "{destination}"
            );
            let launch = ContainerLaunchSpec {
                mounts: vec![ContainerMount {
                    host: "/host".into(),
                    container: destination.into(),
                    access: MountAccess::ReadOnly,
                    shared: false,
                }],
                ..Default::default()
            };
            assert!(
                reject_pause_mount_conflicts(&launch).is_err(),
                "{destination}"
            );
        }
        assert!(
            reject_pause_mount_conflicts(&ContainerLaunchSpec::workspace("/host", "/workspace"))
                .is_ok()
        );
    }

    #[test]
    fn running_probe_distinguishes_absence_from_failed_queries() {
        use std::os::unix::process::ExitStatusExt;

        let cmd = Cmd::new("podman").args([
            "container",
            "inspect",
            "--format",
            "{{.State.Running}}",
            "borrowed-db",
        ]);
        let missing = "Error: no such container \"borrowed-db\"\n";
        let probe = |code, stdout: &str, stderr: &str| {
            parse_state_flag(
                "borrowed-db",
                "running",
                &cmd,
                &Output {
                    status: std::process::ExitStatus::from_raw(code << 8),
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: stderr.as_bytes().to_vec(),
                },
            )
        };
        assert!(probe(0, "true\n", "").unwrap());
        assert!(!probe(0, "false\n", "").unwrap());
        assert!(!probe(125, "", missing).unwrap());
        assert!(!probe(125, "", "Error: no such container borrowed-db\n").unwrap());
        for (code, stderr) in [
            (
                125,
                "Error: unable to connect to Podman socket: connection refused",
            ),
            (125, "Error: permission denied"),
            (125, "Error: context deadline exceeded"),
            (1, missing),
            (125, ""),
            (125, "Error: no such container \"other-db\""),
        ] {
            let err = probe(code, "false\n", stderr).unwrap_err();
            match err {
                OutrigError::Process {
                    program,
                    argv,
                    exit_code,
                    stderr_tail,
                } => {
                    assert_eq!(program, "podman");
                    assert!(argv.contains(&"borrowed-db".into()));
                    assert_eq!(exit_code, Some(code));
                    assert_eq!(stderr_tail, stderr);
                }
                other => panic!("expected process error, got {other}"),
            }
        }
        // A successful but malformed response is not proof of a stopped container.
        for stdout in ["", "<no value>\n", "TRUE\n"] {
            assert!(probe(0, stdout, "").is_err());
        }
    }

    /// The release, like the stop, names the container the engine made: a
    /// `podman start <name>` could start whatever has taken the name since.
    #[test]
    fn a_release_names_the_container_and_not_a_name_something_else_can_have() {
        let id = "2f8b1c0d".repeat(8);
        let mut container = Container::unstoppable();
        container.name = "outrig-a-name-that-can-come-round-again".to_string();
        container.id = engine_id(id.as_bytes());

        assert_eq!(
            container.release_cmd().render(),
            format!("podman start {id}")
        );
    }

    /// The stop names the container the engine made, not the name it was
    /// asked for. A handle kept for a retry -- which is what a failed stop
    /// leaves behind -- can outlive the name: the container goes away, the
    /// name is free, and something else takes it before teardown gets around
    /// to trying again. A retry aimed at the name stops *that* container. The
    /// removal has been scoped to the attempt label all along for the same
    /// reason; the stop had not been.
    #[test]
    fn a_stop_names_the_container_and_not_a_name_something_else_can_have() {
        let id = "2f8b1c0d".repeat(8);
        let mut container = Container::unstoppable();
        container.name = "outrig-a-name-that-can-come-round-again".to_string();
        container.id = engine_id(id.as_bytes());

        let asked = container.stop_cmd("2").render();
        assert!(
            asked.contains(&id),
            "the stop has to name the engine's id: {asked}"
        );
        assert!(
            !asked.contains("come-round-again"),
            "and not a name that can come round again: {asked}"
        );

        // A container outrig only borrowed has no id -- and never reaches a
        // stop either, since stopping one is a no-op it returns early from.
        let borrowed = Container::stops_cleanly();
        assert_eq!(borrowed.id, None);
    }

    /// Every verb that acts on the container names the id, for the reason the
    /// stop does: a handle that outlives its container must reach nothing
    /// rather than whatever is granted the name next.
    #[test]
    fn exec_and_inspect_name_the_id_for_an_owned_handle_and_the_name_for_a_borrowed_one() {
        let id = "2f8b1c0d".repeat(8);
        let mut owned = Container::unstoppable();
        owned.name = "outrig-a-name-that-can-come-round-again".to_string();
        owned.id = engine_id(id.as_bytes());
        owned.user_name = Some("tester".to_string());
        owned.home = Some("/home/tester".to_string());

        assert_eq!(owned.selector(), id);
        for argv in [
            owned.build_exec_argv(&["true".to_string()], &ExecOptions::default()),
            owned.inspect_cmd("{{.State.Pid}}"),
        ] {
            let asked = argv.render();
            assert!(asked.contains(&id), "must name the engine's id: {asked}");
            assert!(
                !asked.contains("come-round-again"),
                "and not a name that can come round again: {asked}"
            );
        }

        let mut borrowed = Container::stops_cleanly();
        borrowed.user_name = Some("tester".to_string());
        borrowed.home = Some("/home/tester".to_string());
        assert_eq!(borrowed.selector(), "outrig-test-borrowed");
        for argv in [
            borrowed.build_exec_argv(&["true".to_string()], &ExecOptions::default()),
            borrowed.inspect_cmd("{{.State.Pid}}"),
        ] {
            assert!(argv.render().contains("outrig-test-borrowed"));
        }
    }

    /// An id is what podman prints for a `create`, and nothing else counts as
    /// one. Taking any single token makes whatever a wrapper, a shim or an
    /// engine with another output format prints into a *container selector* --
    /// and that selector is what every stop this handle issues would name.
    #[test]
    fn an_engine_id_is_taken_only_from_output_that_is_one() {
        let real = "8a29737190d0a814b5930e4a5eb1a1dd4dbf0da72b40ad6ac7d6fd0f0bbf3ca1";
        assert_eq!(real.len(), PODMAN_ID_LEN);
        assert_eq!(
            engine_id(real.as_bytes()).as_ref().map(ContainerId::as_str),
            Some(real)
        );
        // Podman ends it with a newline, and a stray blank line is still it.
        assert_eq!(
            engine_id(format!("{real}\n\n").as_bytes())
                .as_ref()
                .map(ContainerId::as_str),
            Some(real)
        );

        for not_an_id in [
            // Nothing at all.
            String::new(),
            "   \n".to_string(),
            // A token, but not an id: this is what a wrapper script or an
            // engine with its own output format gets to inject.
            "some-other-container".to_string(),
            "--all".to_string(),
            // A short id. Podman would accept it as a selector, which is
            // exactly why it is not accepted as *this* one's identity.
            real[..12].to_string(),
            // Right length, wrong alphabet.
            "z".repeat(PODMAN_ID_LEN),
            // Right shape, but two of them.
            format!("{real} {real}"),
        ] {
            assert_eq!(
                engine_id(not_an_id.as_bytes()),
                None,
                "not an id: {not_an_id:?}"
            );
        }
        // Not text at all.
        assert_eq!(engine_id(&[0xff, 0xfe]), None);
    }

    /// The issue #370 shape, at the read that answers it: what a container is
    /// running is asked of the engine, not taken from the tag the handle
    /// carries. A borrowed container's tag was read out of an inspect at
    /// attach time and names whatever the last pull put there, so merging the
    /// servers *it* declares merges another image's.
    #[tokio::test]
    async fn the_running_image_is_asked_of_the_engine_not_taken_from_the_tag() {
        let _emitting = crate::process::process_tests::emitting().await;
        let digest = "7f1e9b2d5c4a3e8f0d1c2b3a49586770819243a5b6c7d8e9f0a1b2c3d4e5f607";
        let mut container = Container::stops_cleanly();
        container.image_tag = ImageTag::new("registry.example/x:latest");
        // `inspect_format` asks for the container's own id first and splits
        // it off, so the stand-in answers in that shape.
        container.engine_override = vec![(
            "inspect",
            Cmd::new("/bin/echo").arg(format!("the-container {digest}")),
        )];

        let id = container.image_id().await.expect("the engine answered");

        assert_eq!(id.as_str(), digest);
        assert_ne!(
            id.as_str(),
            container.image_tag().as_str(),
            "the tag is what a pull moves; the id is what the container runs"
        );
    }

    /// The answer is cached, like the PID and for the same reason: a
    /// container's image is fixed when it is created, so a second read cannot
    /// disagree with the first -- and startup takes several.
    #[tokio::test]
    async fn the_running_image_is_asked_for_once() {
        let _emitting = crate::process::process_tests::emitting().await;
        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let counter = tempfile::NamedTempFile::new().expect("counter file");
        let path = counter.path().to_string_lossy().into_owned();
        let mut container = Container::stops_cleanly();
        // Appends a line per run and prints the id, so the file length counts
        // the inspects this handle actually issued.
        container.engine_override = vec![(
            "inspect",
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("echo ran >> {path}; echo the-container {digest}")),
        )];

        let first = container.image_id().await.expect("first read");
        let second = container.image_id().await.expect("second read");

        assert_eq!(first, second);
        let runs = std::fs::read_to_string(counter.path()).expect("read counter");
        assert_eq!(runs.lines().count(), 1, "the engine was asked twice");
    }

    /// An inspect that answers with something that is not an id fails the
    /// read. The tempting fallback -- "use the tag, it is right nearly
    /// always" -- would silently answer about whatever the tag names now,
    /// which is exactly the case this read exists to tell apart.
    #[tokio::test]
    async fn an_inspect_that_names_no_image_does_not_fall_back_to_the_tag() {
        let _emitting = crate::process::process_tests::emitting().await;
        let mut container = Container::stops_cleanly();
        container.image_tag = ImageTag::new("registry.example/x:latest");
        // A container that is gone: podman prints nothing for it, so the
        // field where the image id belongs is empty.
        container.engine_override = vec![("inspect", Cmd::new("/bin/echo").arg("the-container "))];

        let err = container
            .image_id()
            .await
            .expect_err("no id means no answer");

        let message = err.to_string();
        assert!(
            message.contains("registry.example/x:latest"),
            "the message should name the tag the caller knows: {message}"
        );
        assert!(
            message.contains("did not report an image id"),
            "and say what was missing: {message}"
        );
    }

    /// A stop whose client never returns is given up on, and the container
    /// comes back. `-t` bounds how long podman waits for the container's
    /// *processes*; it says nothing about the client asking for it, so a
    /// wedged client or an engine that never answers used to hold this await
    /// for the rest of the session -- and this await is on the path of every
    /// sidecar compensation and every shutdown.
    #[tokio::test]
    async fn a_stop_client_that_never_returns_is_given_up_on() {
        // `stop` reaches `run_capture_logged`'s callsites with no subscriber
        // installed. See `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let mut container = Container::unstoppable();
        // Ten seconds, against a budget of one: long enough to be wedged
        // relative to the deadline under test, short enough that losing that
        // deadline costs the suite ten seconds and a failed assertion rather
        // than a hang. Real time, not a paused clock: a bounded call waiting
        // on a child leaves the runtime idle, and a paused clock fires every
        // deadline in the test at once, including the one belonging to the
        // call this is not about.
        container.engine_override = vec![("stop", Cmd::new("/bin/sleep").arg("10"))];
        container.engine_budget = Some(Duration::from_secs(1));

        let (why, kept) = container
            .stop_or_keep(Duration::from_secs(2))
            .await
            .expect("a stop that never answered is not a stop");
        let OutrigError::Canceled { argv, .. } = &why else {
            panic!("a wedged client is given up on, not failed: {why:?}");
        };
        assert_eq!(
            argv.first().map(|a| a.to_string_lossy().into_owned()),
            Some("stop".to_string()),
            "and it is the *stop* that was given up on: {argv:?}"
        );
        // Nothing here can tell whether the container stopped, so the handle
        // is the caller's to try again through.
        assert!(
            kept.stop(Duration::from_secs(1)).await.is_err(),
            "the handle has to still be the container"
        );
    }

    /// A container removed while its stop ran -- an entrypoint sidecar's `--rm` racing the stop
    /// its server's exit made moot -- is stopped, though podman reports it missing past
    /// `--ignore`: it was stopped by id, which nothing else can hold. Any other failure is not.
    #[tokio::test]
    async fn a_container_removed_while_it_is_stopped_is_stopped() {
        // Reaches `stop_inner`'s callsites with no subscriber installed. See
        // `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let missing = |stderr: &str| {
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("echo '{stderr}' >&2; exit 125"))
        };
        let mut container = Container::unstoppable();
        container.engine_override = vec![
            (
                "stop",
                missing("Error: no container with ID 0000 found in database: no such container"),
            ),
            ("rm", Cmd::new("/bin/true")),
        ];
        assert!(
            container
                .stop_or_keep(Duration::from_secs(1))
                .await
                .is_none(),
            "a container gone by id is stopped"
        );

        let mut container = Container::unstoppable();
        container.engine_override = vec![
            ("stop", missing("Error: something else went wrong")),
            ("rm", Cmd::new("/bin/true")),
        ];
        assert!(
            container
                .stop_or_keep(Duration::from_secs(1))
                .await
                .is_some(),
            "any other failure is not"
        );
    }

    /// A removal that never answers is not a removal either. It used to be
    /// handed to a detached retry and then reported as a completed stop --
    /// "gone, and the handle with it" about a container whose state was
    /// unknown, with nothing observable left if those retries also failed.
    #[tokio::test]
    async fn a_removal_that_never_returns_does_not_count_as_a_stop() {
        // Reaches `stop_inner`, and so `try_capture_logged_until`'s callsites,
        // with no subscriber installed. See `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let mut container = Container::unstoppable();
        // The stop is held still so the removal is reached at all, and so the
        // test needs no engine of its own.
        container.engine_override = vec![
            ("stop", Cmd::new("/bin/true")),
            ("rm", Cmd::new("/bin/sleep").arg("10")),
        ];
        container.engine_budget = Some(Duration::from_secs(1));

        let (why, _kept) = container
            .stop_or_keep(Duration::from_secs(2))
            .await
            .expect("an unconfirmed removal is not a completed stop");
        let OutrigError::Canceled { argv, .. } = &why else {
            panic!("a wedged removal is given up on, not failed: {why:?}");
        };
        assert_eq!(
            argv.first().map(|a| a.to_string_lossy().into_owned()),
            Some("rm".to_string()),
            "and it is the *removal* that was given up on: {argv:?}"
        );
    }

    /// A removal that ran and failed is not a removal. Reading every outcome
    /// but a timeout as success is how a container the engine refused to
    /// remove became nobody's: the handle was disposed of on the strength of
    /// it, so nothing retried and `Drop` had nothing left to do either.
    #[test]
    fn a_removal_that_did_not_work_is_not_read_as_success() {
        use std::os::unix::process::ExitStatusExt;

        let cmd = Cmd::new("podman").args(["rm", "-f"]);
        let output = |code: i32, stderr: &str| {
            Ok(Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: Vec::new(),
                stderr: stderr.as_bytes().to_vec(),
            })
        };

        // Nothing matched the filter, which is what `--rm` having already done
        // the work looks like.
        assert!(matches!(
            classify_engine_call(&cmd, output(0, "")),
            EngineOutcome::Done
        ));

        // The engine ran it and refused.
        let failed = classify_engine_call(&cmd, output(125, "Error: container is in use"));
        let EngineOutcome::Failed(e) = failed else {
            panic!("a non-zero removal must be reported");
        };
        assert!(
            e.to_string().contains("container is in use"),
            "and say what the engine said: {e}"
        );

        // It could not be run at all, which says nothing about the container.
        let failed =
            classify_engine_call(&cmd, Err(OutrigError::Configuration("no podman".into())));
        assert!(
            matches!(failed, EngineOutcome::Failed(_)),
            "a removal that never ran has not removed anything"
        );

        // The one outcome that is still owed to something else: the detached
        // retry the caller hands over, which is what lets it dispose.
        let timed_out = classify_engine_call(
            &cmd,
            Err(OutrigError::Canceled {
                program: "podman",
                argv: Vec::new(),
            }),
        );
        assert!(matches!(timed_out, EngineOutcome::TimedOut));
    }

    /// A stop that failed hands the container back. Every caller of this is
    /// compensating for an earlier failure, and one that dropped the handle
    /// would leave a container running with nothing that can retry stopping
    /// it -- only `Drop`'s detached removal, which reports nothing.
    #[tokio::test]
    async fn a_container_that_will_not_stop_comes_back_to_its_caller() {
        // `stop` reaches `run_capture_logged`'s callsites with no subscriber
        // installed. See `process_tests::TRACING_CALLSITES`.
        let _emitting = crate::process::process_tests::emitting().await;
        let container = Container::unstoppable();

        let kept = container
            .stop_or_keep(Duration::from_secs(1))
            .await
            .expect("a stop that cannot work has to hand the container back");
        let (_, kept) = kept;

        // And what comes back is usable: the point of keeping it is that
        // teardown can try the same container again.
        assert!(
            kept.stop(Duration::from_secs(1)).await.is_err(),
            "the handle has to be the container, not a husk of one"
        );
    }

    fn argv(cmd: Cmd) -> Vec<String> {
        std::iter::once(cmd.program.to_string())
            .chain(
                cmd.exec_args()
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned()),
            )
            .collect()
    }

    /// The removal a created container owes names *that* container, and a
    /// name is not a name of it: the same string can belong to a replacement
    /// by the time a detached removal runs.
    #[test]
    fn a_removal_for_a_created_container_is_scoped_to_its_attempt() {
        assert_eq!(
            argv(removal_cmd("outrig-test", Some("testtoken")).cmd),
            vec![
                "podman",
                "rm",
                "-f",
                "--filter",
                "label=org.outrig.attempt=testtoken",
            ],
            "the container's own name must not appear: it is what a \
             replacement would share with it"
        );
        assert_eq!(
            removal_cmd("outrig-test", Some("testtoken")).reissue,
            Reissue::Safe,
            "a per-attempt label still means this attempt however late it is used"
        );
    }

    /// Without an attempt there is nothing to scope to, so the name is all
    /// there is. Nothing that removes reaches this: `Drop` and `stop` both
    /// return early for an attached container, which is the only kind that
    /// has no attempt behind it.
    #[test]
    fn a_removal_without_an_attempt_falls_back_to_the_name() {
        assert_eq!(
            argv(removal_cmd("outrig-test", None).cmd),
            vec!["podman", "rm", "-f", "outrig-test"]
        );
        assert_eq!(
            removal_cmd("outrig-test", None).reissue,
            Reissue::Once,
            "a bare name may be reused, so this one must never be re-issued"
        );
    }

    /// Every removal the panic sweep would issue right now, as
    /// `(argv, reissue)`.
    fn swept() -> Vec<(Vec<String>, Reissue)> {
        // Through the blocking lock, not the sweep's `try_lock`. A test that
        // used `pending_removals` would read "another test is holding the
        // registry" as "nothing is owed" and fail at random in a parallel
        // binary; the sweep declines to wait because a dying process must not,
        // and a test has no such constraint. What is under test is the
        // mapping, and `removals_for` is exactly that half.
        removals_for(&tracked())
            .into_iter()
            .map(|removal| (argv(removal.cmd), removal.reissue))
            .collect()
    }

    /// The sweep narrowed to one attempt.
    ///
    /// `TRACKED` is process-wide and these tests run in parallel in one
    /// binary, so every *positive* assertion about the sweep goes through
    /// here. Asserting on `swept()` as a whole -- its length, or that it is
    /// empty -- would be asserting about obligations other tests own.
    fn swept_for(attempt: &str) -> Vec<(Vec<String>, Reissue)> {
        let selector = format!("label={ATTEMPT_LABEL}={attempt}");
        swept()
            .into_iter()
            .filter(|(argv, _)| argv.contains(&selector))
            .collect()
    }

    /// An `(attempt, name)` pair no other test in this binary can produce.
    ///
    /// The token is prefixed rather than hex so it cannot collide with a real
    /// `attempt_token()`, and counted so two calls -- here or in another test
    /// running at the same time -- never agree.
    fn unique_obligation(what: &str) -> (String, String) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);

        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        (
            format!("unit-{what}-{n}"),
            format!("outrig-unit-{what}-{n}"),
        )
    }

    /// The defect: the sweep held names and removed by them, so a panic while
    /// a start had collided force-removed whatever already held the name --
    /// a container outrig never created.
    ///
    /// Asserted without a panic, which is the point of `pending_removals`
    /// being separate from the hook.
    #[test]
    fn the_panic_sweep_removes_by_attempt_and_never_by_name() {
        let (attempt, name) = unique_obligation("sweep-selector");
        track(&attempt, &name);

        let swept_here = swept_for(&attempt);
        assert_eq!(swept_here.len(), 1, "one obligation, one removal");
        assert_eq!(
            swept_here[0].0,
            vec![
                "podman",
                "rm",
                "-f",
                "--filter",
                &format!("label=org.outrig.attempt={attempt}"),
            ],
            "the sweep must select by the attempt this obligation is keyed by"
        );
        assert_eq!(
            swept_here[0].1,
            Reissue::Safe,
            "a per-attempt label still means this attempt however late it runs"
        );

        // The load-bearing assertion, and the one place a test may look at the
        // whole sweep: `name` is unique to this test, so no obligation of
        // anyone else's could mention it. Nothing the sweep issues may.
        for (argv, _) in swept() {
            assert!(
                !argv.iter().any(|arg| arg.contains(&name)),
                "a swept removal named the container: {argv:?}"
            );
        }

        discharge(&attempt);
    }

    /// The second defect: `TRACKED` was a set of names, so two attempts
    /// reserving one name collapsed into a single entry and whichever
    /// finished first discharged the other's obligation -- leaving a
    /// container outrig had made with no last-resort cleanup behind it.
    ///
    /// Keying by attempt is what separates them, and this is the only place
    /// that can be shown: podman cannot tell the two apart by name, and
    /// neither can the fake in `tests/cancellation.rs`.
    #[test]
    fn two_reservations_of_one_name_are_two_obligations() {
        let (first, name) = unique_obligation("shared-name");
        let (second, _) = unique_obligation("shared-name");

        track(&first, &name);
        track(&second, &name);
        assert_eq!(swept_for(&first).len(), 1);
        assert_eq!(swept_for(&second).len(), 1);

        discharge(&first);
        assert!(
            swept_for(&first).is_empty(),
            "the discharged attempt owes nothing"
        );
        assert_eq!(
            swept_for(&second).len(),
            1,
            "one attempt finishing must not cancel the other's obligation"
        );
        assert!(
            is_tracked(&name),
            "the name is still spoken for while any attempt owes it"
        );

        discharge(&second);
        assert!(!is_tracked(&name));
    }

    /// The handoff from the guard to the handle has no gap: `release` hands
    /// the obligation on rather than lapsing it, so no instant exists in which
    /// the container podman made is owed nothing.
    ///
    /// It also pins the fact the whole design rests on and that nothing else
    /// asserts -- the obligation is keyed by the same string podman is told to
    /// stamp on the container.
    #[test]
    fn releasing_a_reservation_hands_the_obligation_on_without_dropping_it() {
        let (_, name) = unique_obligation("handoff");
        let guard = NameGuard::reserve(&name);

        let label = guard.attempt_label();
        let attempt = label
            .strip_prefix(&format!("{ATTEMPT_LABEL}="))
            .expect("the label is the attempt label")
            .to_string();
        assert_eq!(
            swept_for(&attempt).len(),
            1,
            "the obligation is keyed by the token podman is told to stamp"
        );
        assert!(is_tracked(&name));

        let released = guard.release();
        assert_eq!(released, attempt, "the handle adopts the same token");
        assert_eq!(
            swept_for(&attempt).len(),
            1,
            "releasing hands the obligation on; it must not lapse in between"
        );
        assert!(is_tracked(&name));

        discharge(&attempt);
        assert!(swept_for(&attempt).is_empty());
        assert!(!is_tracked(&name));
    }

    /// `Drop for Container` runs after a `stop` that already discharged, so
    /// discharging what is no longer owed has to be ordinary.
    #[test]
    fn a_discharged_obligation_leaves_the_sweep_nothing_and_discharging_twice_is_a_no_op() {
        let (attempt, name) = unique_obligation("double-discharge");
        track(&attempt, &name);

        discharge(&attempt);
        assert!(swept_for(&attempt).is_empty());

        discharge(&attempt);
        assert!(swept_for(&attempt).is_empty());
        assert!(!is_tracked(&name));
    }

    /// A borrowed container is nobody's here to remove, so it owes the sweep
    /// nothing -- before or after the handle goes away.
    #[test]
    fn an_attached_container_owes_the_sweep_nothing() {
        let (_, name) = unique_obligation("attached");
        let attached = Container::attach(name.clone(), ImageTag::new("outrig-test"), None, None);

        assert!(!is_tracked(&name));
        drop(attached);
        assert!(!is_tracked(&name));

        for (argv, _) in swept() {
            assert!(
                !argv.iter().any(|arg| arg.contains(&name)),
                "a borrowed container must never be swept: {argv:?}"
            );
        }
    }

    /// Run `f` under the panic sweep's trigger, with a sweep that only records
    /// that it ran: whether it did, and what `f` returned or unwound with.
    fn under_the_sweep<T>(f: impl FnOnce() -> T) -> (bool, std::thread::Result<T>) {
        let fired = std::cell::Cell::new(false);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            on_unwind(f, || fired.set(true))
        }));
        (fired.get(), outcome)
    }

    /// The runtime shape of the CLI's: tasks are polled on the thread that
    /// drives the session.
    fn current_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime builds")
    }

    /// A task that panics, as a subagent round, an MCP service, or a model
    /// load can. Spawned onto the runtime the caller is inside.
    fn panicking_task(message: &'static str) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move { panic!("{message}") })
    }

    /// A panic nothing inside the closure caught is ending the process, so it
    /// is swept -- and still reaches whatever is further out, intact.
    #[test]
    fn a_panic_that_leaves_the_closure_sweeps_and_keeps_unwinding() {
        let (fired, outcome) = under_the_sweep::<()>(|| panic!("the session is over"));

        assert!(
            fired,
            "a panic out of `main`'s body is the one to sweep for"
        );
        let payload = outcome.expect_err("the panic must carry on past the sweep");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"the session is over"),
            "the panic must arrive as it was raised"
        );
    }

    /// #349. A panic tokio's task harness contains is one the session goes on
    /// from, so it must not take the session's containers with it -- even on a
    /// `current_thread` runtime, where it is raised on the very thread that
    /// drives the session. The hook this replaced swept here.
    #[test]
    fn a_panic_a_task_catches_sweeps_nothing() {
        let (fired, outcome) = under_the_sweep(|| {
            current_thread_runtime()
                .block_on(async { panicking_task("a subagent round failed").await })
        });

        assert!(!fired, "a task's panic is not the process's");
        let joined = outcome.expect("the closure returned");
        assert!(joined.expect_err("the task panicked").is_panic());
    }

    /// A task's panic its caller hands on with `resume_unwind`, as the CLI's
    /// model registry does, ends the process without calling a panic hook a
    /// second time. That is why the sweep is not decided at the panic site: a
    /// hook that let the task's panic go -- rightly -- would never have seen
    /// this one.
    #[test]
    fn a_task_panic_its_caller_re_raises_sweeps() {
        let (fired, outcome) = under_the_sweep(|| {
            current_thread_runtime().block_on(async {
                if let Err(e) = panicking_task("a model load failed").await {
                    std::panic::resume_unwind(e.into_panic());
                }
            })
        });

        assert!(fired, "a re-raised panic that leaves the closure is fatal");
        assert!(outcome.is_err());
    }

    #[test]
    fn a_panic_caught_inside_the_closure_sweeps_nothing() {
        let (fired, outcome) = under_the_sweep(|| {
            std::panic::catch_unwind::<_, ()>(|| panic!("recovered from")).is_err()
        });

        assert!(!fired, "a panic the closure recovered from is not fatal");
        assert_eq!(outcome.ok(), Some(true));
    }

    #[test]
    fn a_closure_that_returns_sweeps_nothing_and_hands_back_its_value() {
        let (fired, outcome) = under_the_sweep(|| 42);

        assert!(!fired);
        assert_eq!(outcome.ok(), Some(42));
    }

    /// #272. A forked child inherits the registry and every trigger armed
    /// before its fork, so a sweep it ran would remove the containers of the
    /// parent that is waiting on it. The child reports whether the armed sweep
    /// fired in it.
    #[test]
    fn a_forked_child_never_sweeps() {
        use crate::nsfork::{Status, fork_collect, send_failure};

        let fired = std::cell::Cell::new(false);
        let armed = arm(|| fired.set(true));

        armed();
        assert!(fired.get(), "the process that armed the sweep runs it");

        fired.set(false);
        let (reply, _) = fork_collect(|sock| {
            armed();
            send_failure(sock, u32::from(fired.get()), 0);
        })
        .expect("fork_collect");
        assert_eq!(
            reply,
            Status::OK,
            "a forked child swept its parent's obligations"
        );
    }

    #[test]
    fn podman_run_args_include_workspace_then_extra_mounts() {
        let launch = ContainerLaunchSpec {
            workspace: Some(ContainerWorkspace {
                host: "/host/repo".into(),
                container: "/workspace".into(),
                access: MountAccess::ReadWrite,
            }),
            mounts: vec![
                ContainerMount {
                    host: "/host/docs".into(),
                    container: "/resources/docs".into(),
                    access: MountAccess::ReadOnly,
                    shared: false,
                },
                ContainerMount {
                    host: "/host/cache".into(),
                    container: "/resources/cache".into(),
                    access: MountAccess::ReadWrite,
                    shared: false,
                },
            ],
            capabilities: ContainerCapabilities::default(),
            labels: BTreeMap::new(),
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "-v",
                "/host/repo:/workspace:rw",
                "-v",
                "/host/docs:/resources/docs:ro",
                "-v",
                "/host/cache:/resources/cache:rw",
                "--userns=keep-id",
                "-w",
                "/workspace",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    /// A held primary is the run argv as a `podman create`, and nothing else
    /// but the resolver: the same reaping init and immediate stop signal,
    /// the same flags in the same order, the same command, and no
    /// `--interactive` or log driver, which would change
    /// what the image's process is handed. The resolver sits before the
    /// attempt label, where `build_podman_create_cmd` puts it.
    #[test]
    fn podman_held_args_are_the_run_args_as_a_create_with_the_resolver() {
        let launch = ContainerLaunchSpec {
            workspace: Some(ContainerWorkspace {
                host: "/host/repo".into(),
                container: "/workspace".into(),
                access: MountAccess::ReadWrite,
            }),
            ..Default::default()
        };

        let args = argv(build_podman_held_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "create",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "-v",
                "/host/repo:/workspace:rw",
                "--userns=keep-id",
                "-w",
                "/workspace",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--dns",
                "127.0.0.1",
                "--dns-option",
                "ndots:0",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    #[test]
    fn podman_run_args_include_labels_and_ro_workspace() {
        let launch = ContainerLaunchSpec {
            workspace: Some(ContainerWorkspace {
                host: "/host/repo".into(),
                container: "/workspace".into(),
                access: MountAccess::ReadOnly,
            }),
            mounts: Vec::new(),
            capabilities: ContainerCapabilities::default(),
            labels: BTreeMap::from([
                (
                    LABEL_SESSION.to_string(),
                    "20260711T000000-abcd".to_string(),
                ),
                (LABEL_SIDECAR.to_string(), "tools".to_string()),
            ]),
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-20260711T000000-abcd-tools",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-20260711T000000-abcd-tools",
                "--label",
                "org.outrig.session=20260711T000000-abcd",
                "--label",
                "org.outrig.sidecar=tools",
                "-v",
                "/host/repo:/workspace:ro",
                "--userns=keep-id",
                "-w",
                "/workspace",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    #[test]
    fn podman_run_args_apply_selinux_to_every_mount_without_workdir() {
        let launch = ContainerLaunchSpec {
            workspace: None,
            mounts: vec![ContainerMount {
                host: "/host/docs".into(),
                container: "/resources/docs".into(),
                access: MountAccess::ReadOnly,
                shared: false,
            }],
            capabilities: ContainerCapabilities::default(),
            labels: BTreeMap::new(),
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            true,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "-v",
                "/host/docs:/resources/docs:ro,Z",
                "--userns=keep-id",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    /// Under SELinux a shared mount takes `,z`, which every container may
    /// read, where the rest take `,Z`: one source that concurrent sessions all
    /// bind cannot be locked to any one of them.
    #[test]
    fn podman_run_args_relabel_a_shared_mount_for_every_container() {
        let launch = ContainerLaunchSpec {
            mounts: vec![
                ContainerMount::new("/host/docs", "/resources/docs", MountAccess::ReadOnly),
                ContainerMount::shared_read_only("/cache/python", "/outrig/python"),
            ],
            ..ContainerLaunchSpec::workspace("/host/repo", "/workspace")
        };
        let volumes = |selinux| {
            let args = argv(build_podman_run_cmd(
                &ImageTag::new("local:test"),
                "outrig-test",
                &launch,
                selinux,
                "org.outrig.attempt=testtoken",
                None,
            ));
            args.iter()
                .zip(args.iter().skip(1))
                .filter(|(flag, _)| *flag == "-v")
                .map(|(_, value)| value.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            volumes(false),
            vec![
                "/host/repo:/workspace:rw",
                "/host/docs:/resources/docs:ro",
                "/cache/python:/outrig/python:ro",
            ]
        );
        assert_eq!(
            volumes(true),
            vec![
                "/host/repo:/workspace:rw,Z",
                "/host/docs:/resources/docs:ro,Z",
                "/cache/python:/outrig/python:ro,z",
            ]
        );
    }

    #[test]
    fn podman_create_args_hold_entrypoint_with_env_and_dns() {
        let launch = ContainerLaunchSpec {
            workspace: None,
            mounts: Vec::new(),
            capabilities: ContainerCapabilities {
                profile: CapabilityProfile::NoNetRaw,
                cap_drop: Vec::new(),
                cap_add: Vec::new(),
            },
            labels: BTreeMap::from([
                (
                    LABEL_SESSION.to_string(),
                    "20260712T000000-abcd".to_string(),
                ),
                (LABEL_SIDECAR.to_string(), "fetch".to_string()),
            ]),
            ..Default::default()
        };
        let env = BTreeMap::from([
            ("A_FIRST".to_string(), "1".to_string()),
            ("TOKEN".to_string(), "secret value".to_string()),
        ]);

        let args = argv(build_podman_create_cmd(
            &ContainerCreateOptions::new(
                ImageTag::new("ghcr.io/example/mcp-fetch:2"),
                launch,
                "outrig-20260712T000000-abcd-fetch",
            )
            .with_env(env)
            .with_intercept_dns(true),
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "create",
                "--name",
                "outrig-20260712T000000-abcd-fetch",
                "--label",
                "org.outrig.session=20260712T000000-abcd",
                "--label",
                "org.outrig.sidecar=fetch",
                "--userns=keep-id",
                "--cap-drop=NET_RAW",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--dns",
                "127.0.0.1",
                "--dns-option",
                "ndots:0",
                "--env",
                "A_FIRST=1",
                "--env",
                "TOKEN=secret value",
                "--label",
                "org.outrig.attempt=testtoken",
                "--interactive",
                "--rm",
                "ghcr.io/example/mcp-fetch:2",
            ]
        );
    }

    #[test]
    fn podman_create_args_omit_dns_and_env_when_unused() {
        let args = argv(build_podman_create_cmd(
            &ContainerCreateOptions::new(
                ImageTag::new("local:test"),
                ContainerLaunchSpec::default(),
                "outrig-test-fetch",
            ),
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "create",
                "--name",
                "outrig-test-fetch",
                "--userns=keep-id",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "--interactive",
                "--rm",
                "local:test",
            ]
        );
    }

    /// Both launch paths turn off podman's proxy forwarding; see
    /// `append_launch_flags` (#455).
    #[test]
    fn no_container_takes_the_host_proxy() {
        let image = ImageTag::new("local:test");
        let run = argv(build_podman_run_cmd(
            &image,
            "outrig-test",
            &ContainerLaunchSpec::default(),
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));
        let create = argv(build_podman_create_cmd(
            &ContainerCreateOptions::new(image, ContainerLaunchSpec::default(), "outrig-test"),
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));
        for (path, args) in [("run", run), ("create", create)] {
            assert!(
                args.iter().any(|a| a == "--http-proxy=false"),
                "`podman {path}` would copy the host's proxy into the container: {args:?}"
            );
        }
    }

    /// The container log is named on the command line, and every piece of it
    /// goes before the image ref, where podman reads flags. The driver is
    /// pinned and the size capped, because the host's default driver is not
    /// one outrig can read back. A host `log_tag`, which conmon refuses with a
    /// file log, is kept off by two flags: the `json-file` driver, which older
    /// podmans spare it, and an empty `tag`, which podman 6 needs. Without a
    /// log the argv is the one it was before there was one (#422).
    #[test]
    fn a_container_log_is_pinned_to_a_capped_file_before_the_image() {
        let options = ContainerCreateOptions::new(
            ImageTag::new("docker.io/mcp/filesystem:latest"),
            ContainerLaunchSpec::default(),
            "outrig-test-fs",
        )
        .with_args(vec!["/workspace".to_string()]);

        let logged = argv(build_podman_create_cmd(
            &options,
            false,
            "org.outrig.attempt=testtoken",
            Some(Path::new("/run/user/1000/outrig-ctr-log-a1b2/ctr.log")),
        ));
        let rm = logged.iter().position(|arg| arg == "--rm").expect("--rm");
        assert_eq!(
            logged[rm + 1..rm + 6],
            [
                "--log-driver=json-file",
                "--log-opt=tag=",
                "--log-opt=max-size=1mb",
                "--log-opt=path=/run/user/1000/outrig-ctr-log-a1b2/ctr.log",
                "docker.io/mcp/filesystem:latest",
            ],
            "{logged:?}"
        );
        assert_eq!(logged.last().map(String::as_str), Some("/workspace"));

        let unlogged = argv(build_podman_create_cmd(
            &options,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));
        assert!(
            unlogged.iter().all(|arg| !arg.starts_with("--log-")),
            "{unlogged:?}"
        );
    }

    /// `args` is the trailing argv: strictly after the image ref, so podman
    /// hands it to the ENTRYPOINT rather than reading it as a flag.
    #[test]
    fn podman_create_args_append_entrypoint_argv_after_the_image() {
        let args = argv(build_podman_create_cmd(
            &ContainerCreateOptions::new(
                ImageTag::new("docker.io/mcp/filesystem:latest"),
                ContainerLaunchSpec::default(),
                "outrig-test-fs",
            )
            .with_env(BTreeMap::from([("MARKER".to_string(), "1".to_string())]))
            .with_args(vec!["/workspace".to_string(), "--read-only".to_string()]),
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "create",
                "--name",
                "outrig-test-fs",
                "--userns=keep-id",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--env",
                "MARKER=1",
                "--label",
                "org.outrig.attempt=testtoken",
                "--interactive",
                "--rm",
                "docker.io/mcp/filesystem:latest",
                "/workspace",
                "--read-only",
            ]
        );
    }

    /// A `view = "primary"` sidecar joins the primary's namespaces: the nsfs
    /// *directory* and the launcher bind in with a plain `:ro` (never `,Z`,
    /// even under SELinux), `--userns=container:` replaces `keep-id`, the mount
    /// caps are added, and the launcher is the `--entrypoint`. The launcher
    /// argv (graft-prefixed program + bare target arg) rides the trailing slot,
    /// and `HOME` names the primary's home rather than the sidecar image's.
    #[test]
    fn podman_create_args_for_primary_view_join_the_primary() {
        let launch = ContainerLaunchSpec {
            primary_view: Some(PrimaryView {
                primary_container: "outrig-abc-primary".to_string(),
                primary_pid: 4242,
                helper_host: PathBuf::from("/sess/outrig-enter"),
                payload_home: "/home/tgockel".to_string(),
            }),
            ..Default::default()
        };
        let launcher_argv: Vec<String> = [
            "--ns-file",
            "/target-ns/mnt",
            "--graft",
            "/mnt",
            "--cwd",
            "/workspace",
            "--",
            "/mnt/usr/local/bin/node",
            "/mnt/app/dist/index.js",
            "/workspace",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // selinux=true to prove the nsfs/helper binds stay a plain `:ro`.
        let args = argv(build_podman_create_cmd(
            &ContainerCreateOptions::new(
                ImageTag::new("docker.io/mcp/filesystem:latest"),
                launch,
                "outrig-abc-tools",
            )
            .with_args(launcher_argv),
            true,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "create",
                "--name",
                "outrig-abc-tools",
                "-v",
                "/proc/4242/ns:/target-ns:ro",
                "-v",
                "/sess/outrig-enter:/outrig-enter:ro",
                "--userns=container:outrig-abc-primary",
                "--cap-add=SYS_ADMIN",
                "--cap-add=SYS_PTRACE",
                "--security-opt=no-new-privileges",
                "--entrypoint",
                "/outrig-enter",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--env",
                "HOME=/home/tgockel",
                "--label",
                "org.outrig.attempt=testtoken",
                "--interactive",
                "--rm",
                "docker.io/mcp/filesystem:latest",
                "--ns-file",
                "/target-ns/mnt",
                "--graft",
                "/mnt",
                "--cwd",
                "/workspace",
                "--",
                "/mnt/usr/local/bin/node",
                "/mnt/app/dist/index.js",
                "/workspace",
            ]
        );
    }

    /// Every non-view container keeps the pre-change argv exactly: `keep-id`,
    /// no cap-adds, no nsfs bind, no `--entrypoint`.
    #[test]
    fn podman_create_args_without_view_are_byte_identical() {
        let args = argv(build_podman_create_cmd(
            &ContainerCreateOptions::new(
                ImageTag::new("local:test"),
                ContainerLaunchSpec::default(),
                "outrig-test-noview",
            ),
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));
        assert_eq!(
            args,
            vec![
                "podman",
                "create",
                "--name",
                "outrig-test-noview",
                "--userns=keep-id",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "--interactive",
                "--rm",
                "local:test",
            ]
        );
    }

    #[test]
    fn podman_run_args_include_no_net_raw_profile() {
        let launch = ContainerLaunchSpec {
            workspace: None,
            mounts: Vec::new(),
            capabilities: ContainerCapabilities {
                profile: CapabilityProfile::NoNetRaw,
                cap_drop: Vec::new(),
                cap_add: Vec::new(),
            },
            labels: BTreeMap::new(),
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "--userns=keep-id",
                "--cap-drop=NET_RAW",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    /// What podman gives a container is what decides, so each row is a
    /// `--cap-add`/`--cap-drop` spelling measured against podman 5.7 with
    /// `ip link add` in the container: `NET_ADMIN`, `ALL`, and either one in
    /// any case or with `CAP_` configure a link; `ALL` less `NET_ADMIN` (even
    /// beside an explicit `NET_ADMIN` add) and `SYS_ADMIN` do not.
    #[test]
    fn grants_net_admin_follows_what_podman_would_hand_the_container() {
        let caps = |profile, drop: &[&str], add: &[&str]| ContainerCapabilities {
            profile,
            cap_drop: drop.iter().map(|c| c.to_string()).collect(),
            cap_add: add.iter().map(|c| c.to_string()).collect(),
        };
        let default = CapabilityProfile::Default;

        for add in [
            "NET_ADMIN",
            "CAP_NET_ADMIN",
            "net_admin",
            "cap_net_admin",
            "Cap_Net_Admin",
            "ALL",
            "all",
            // Rendered as `--cap-add=ALL`: the prefix is stripped before
            // podman sees it, and config validation lets it through.
            "CAP_ALL",
        ] {
            assert!(
                caps(default, &[], &[add]).grants_net_admin(),
                "cap-add {add:?} grants it"
            );
        }
        // A profile only drops, and an explicit add is rendered after it.
        assert!(caps(CapabilityProfile::DropAll, &[], &["NET_ADMIN"]).grants_net_admin());
        assert!(caps(CapabilityProfile::NoNetRaw, &[], &["ALL"]).grants_net_admin());
        assert!(caps(default, &["NET_RAW"], &["ALL"]).grants_net_admin());

        // `ALL` is the base the drops come off.
        assert!(!caps(default, &["NET_ADMIN"], &["ALL"]).grants_net_admin());
        assert!(!caps(default, &["CAP_NET_ADMIN"], &["all"]).grants_net_admin());
        // An explicit add beside `ALL` is discarded, not restored over the drop.
        assert!(!caps(default, &["NET_ADMIN"], &["ALL", "NET_ADMIN"]).grants_net_admin());
        assert!(!caps(default, &["NET_ADMIN"], &["NET_ADMIN", "ALL"]).grants_net_admin());

        assert!(!ContainerCapabilities::default().grants_net_admin());
        assert!(!ContainerCapabilities::new(CapabilityProfile::DropAll).grants_net_admin());
        for add in ["SYS_ADMIN", "NET_RAW", "NET_BIND_SERVICE", "NET_BROADCAST"] {
            assert!(
                !caps(default, &[], &[add]).grants_net_admin(),
                "cap-add {add:?} does not"
            );
        }
        assert!(!caps(default, &["NET_ADMIN"], &[]).grants_net_admin());
    }

    /// What podman's Go template prints for a `[]string`, bracketed and
    /// space-separated, is what `caps_grant_net_admin` tokenizes --
    /// not a substring search, so a name it has never seen cannot false-match
    /// by containing `NET_ADMIN` as a piece of something longer (#549).
    #[test]
    fn caps_grant_net_admin_reads_podmans_bracketed_list() {
        assert!(caps_grant_net_admin(
            "[CAP_CHOWN CAP_NET_ADMIN CAP_SYS_CHROOT]"
        ));
        assert!(caps_grant_net_admin("[CAP_NET_ADMIN]"));
        assert!(!caps_grant_net_admin("[CAP_CHOWN CAP_SYS_CHROOT]"));
        assert!(!caps_grant_net_admin("[]"));
        assert!(!caps_grant_net_admin(""));
        // Not a substring match: a name that merely contains the text is not
        // the capability itself.
        assert!(!caps_grant_net_admin("[CAP_NET_ADMIN_SOMETHING_ELSE]"));
    }

    /// An owned container answers from the launch-derived flag alone: no
    /// engine call, which this proves by giving the container no
    /// `engine_override` and a `podman` that does not exist on this host's
    /// `PATH` in CI -- a stray inspect would fail the test rather than
    /// silently pass.
    #[tokio::test]
    async fn an_owned_container_reads_net_admin_from_its_launch_with_no_engine_call() {
        let container = Container::unstoppable();
        assert!(!container.holds_net_admin());

        let holds = container
            .attached_holds_net_admin()
            .await
            .expect("no engine call means nothing to fail");

        assert!(!holds, "an owned container's launch said no NET_ADMIN");
    }

    /// Both sets matter: a bounding-only capability can be regained even
    /// when the effective set is empty (#887). The stand-in only returns these
    /// sets when the engine query requests both.
    #[tokio::test]
    async fn a_borrowed_container_checks_effective_and_bounding_capabilities() {
        let _emitting = crate::process::process_tests::emitting().await;
        for (effective, bounding, expected) in [
            ("[CAP_CHOWN CAP_NET_ADMIN]", "[]", true),
            ("[]", "[CAP_CHOWN CAP_NET_ADMIN]", true),
            ("[CAP_NET_ADMIN]", "[CAP_NET_ADMIN]", true),
            ("[CAP_CHOWN]", "[CAP_CHOWN CAP_SYS_CHROOT]", false),
            ("[]", "[]", false),
            ("[]", "[CAP_NET_ADMIN_SOMETHING_ELSE]", false),
        ] {
            let container = Container::attached_reporting_caps(effective, bounding);
            let holds = container
                .attached_holds_net_admin()
                .await
                .expect("the stand-in engine answered");
            assert_eq!(
                holds, expected,
                "effective={effective}, bounding={bounding}"
            );
        }
    }

    #[tokio::test]
    async fn a_borrowed_container_propagates_capability_inspect_failure() {
        let _emitting = crate::process::process_tests::emitting().await;
        let mut container = Container::stops_cleanly();
        container.engine_override = vec![("inspect", Cmd::new("/bin/false"))];
        assert!(container.attached_holds_net_admin().await.is_err());
    }

    /// Podman reads a capability flag value as CSV -- measured against 5.7,
    /// `--cap-add=SYS_ADMIN,NET_ADMIN` grants `NET_ADMIN`, as does a quoted
    /// `--cap-add='"NET_ADMIN"'`, and a quoted drop takes it off `ALL` -- so
    /// an entry that is not one name is refused rather than read.
    #[test]
    fn a_capability_entry_that_is_not_one_name_is_refused() {
        let spec = |drop: &[&str], add: &[&str]| ContainerCapabilities {
            profile: CapabilityProfile::Default,
            cap_drop: drop.iter().map(|c| c.to_string()).collect(),
            cap_add: add.iter().map(|c| c.to_string()).collect(),
        };

        for entry in [
            "SYS_ADMIN,NET_ADMIN",
            "NET_RAW,",
            "\"NET_ADMIN\"",
            "\"SYS_ADMIN,NET_ADMIN\"",
            // podman rejects `CAP_CAP_NET_ADMIN` itself; stripping one prefix
            // on the way out would hand it `CAP_NET_ADMIN`, which it grants.
            "CAP_CAP_NET_ADMIN",
            "cap_cap_net_admin",
            "CAP_CAP_",
            " NET_ADMIN",
            "NET_ADMIN ",
            "NET_ADMIN\n",
            "NET ADMIN",
            "NET-ADMIN",
            "CAP_",
            "",
        ] {
            for (field, capabilities) in [
                ("cap-add", spec(&[], &[entry])),
                ("cap-drop", spec(&[entry], &["ALL"])),
            ] {
                let error = reject_malformed_capabilities(&capabilities)
                    .expect_err(&format!("{field} entry {entry:?} is refused"));
                let OutrigError::Configuration(message) = error else {
                    panic!("{field} entry {entry:?}: expected Configuration, got {error:?}");
                };
                assert!(
                    message.contains(field) && message.contains(&format!("{entry:?}")),
                    "names the field and the entry: {message}"
                );
            }
        }

        for entry in [
            "NET_ADMIN",
            "CAP_NET_ADMIN",
            "net_admin",
            "cap_net_admin",
            "ALL",
            "all",
            "SYS_ADMIN",
        ] {
            reject_malformed_capabilities(&spec(&[entry], &[entry]))
                .unwrap_or_else(|e| panic!("{entry:?} is one name: {e}"));
        }
        reject_malformed_capabilities(&ContainerCapabilities::default()).unwrap();
    }

    /// A `:` in either half of a bind mount renders as a four-field `-v`
    /// value, which podman refuses at launch, after the image is acquired and
    /// naming neither the mount nor where it came from (#365). Config
    /// validation refuses one; a hand-built spec is held to the same rule, so
    /// `append_bind_mount` can keep rendering with `format!`.
    #[test]
    fn a_bind_mount_path_with_a_colon_is_refused() {
        let workspace = |host: &str, container: &str| ContainerLaunchSpec {
            workspace: Some(ContainerWorkspace::new(
                host,
                container,
                MountAccess::ReadWrite,
            )),
            ..Default::default()
        };
        let extra = |host: &str, container: &str| ContainerLaunchSpec {
            mounts: vec![ContainerMount::new(host, container, MountAccess::ReadOnly)],
            ..Default::default()
        };

        for (what, field, launch) in [
            ("workspace", "host", workspace("/host/a:b", "/workspace")),
            ("workspace", "container", workspace("/host", "/work:space")),
            ("mount", "host", extra("/host/a:b", "/data")),
            ("mount", "container", extra("/host", "/data:extra")),
            // The options podman acts on live in the third field only, so
            // this cannot smuggle one in -- it is still a malformed value,
            // and still refused.
            ("mount", "container", extra("/host", "/data:rw,Z")),
        ] {
            let error = reject_bind_mount_separators(&launch)
                .expect_err(&format!("{what} {field} path with a colon is refused"));
            let OutrigError::Configuration(message) = error else {
                panic!("{what} {field}: expected Configuration, got {error:?}");
            };
            assert!(
                message.contains(what) && message.contains(field),
                "names what and which half: {message}"
            );
        }

        // The helper's host side is materialized into the session directory,
        // which `--session-dir` can put under a name with a `:` in it. Left
        // unchecked, this bind failed the sidecar after the primary was up.
        let primary_view = |helper_host: &str| ContainerLaunchSpec {
            primary_view: Some(PrimaryView::new(
                "outrig-primary",
                42,
                helper_host,
                "/home/agent",
            )),
            ..Default::default()
        };
        let error = reject_bind_mount_separators(&primary_view("/sessions/a:b/outrig-enter"))
            .expect_err("the helper bind carries the colon");
        let OutrigError::Configuration(message) = error else {
            panic!("expected Configuration, got {error:?}");
        };
        assert!(
            message.contains("primary-view helper") && message.contains("host"),
            "names the bind: {message}"
        );
        reject_bind_mount_separators(&primary_view("/sessions/clean/outrig-enter"))
            .expect("a clean session directory is fine");

        reject_bind_mount_separators(&ContainerLaunchSpec::workspace("/host", "/workspace"))
            .expect("no colon, nothing to refuse");
        reject_bind_mount_separators(&extra("/host/a-b.c_d", "/data"))
            .expect("other punctuation is not the separator");
        reject_bind_mount_separators(&ContainerLaunchSpec::default()).unwrap();
    }

    #[test]
    fn idle_mounts_must_leave_podmans_init_unobstructed() {
        for destination in [
            "/",
            "/run",
            "/run/",
            "//run/./",
            "/other/../run",
            "/run/user/..",
            "/run/podman-init",
            "/run/podman-init/child",
            "/var/run",
            "/var/run/",
            "/var/./run",
            "/var/run/user/..",
            "/var/run/podman-init",
            "/var/run/podman-init/child",
        ] {
            for workspace in [true, false] {
                let launch = if workspace {
                    ContainerLaunchSpec::workspace("/host/runtime", destination)
                } else {
                    ContainerLaunchSpec {
                        mounts: vec![ContainerMount::new(
                            "/host/runtime",
                            destination,
                            MountAccess::ReadOnly,
                        )],
                        ..Default::default()
                    }
                };
                let error = reject_init_mount_conflicts(&launch)
                    .expect_err("a bind overlapping the init must be refused");
                let OutrigError::Configuration(message) = error else {
                    panic!("expected Configuration, got {error:?}");
                };
                for expected in [
                    if workspace { "workspace" } else { "mount" },
                    "/host/runtime",
                    destination,
                    "--init",
                    "/run/podman-init",
                    "needed subdirectory",
                ] {
                    assert!(
                        message.contains(expected),
                        "missing {expected:?}: {message}"
                    );
                }
            }
        }

        for destination in [
            "/workspace",
            "/run/user",
            "/run/user/1000",
            "/run/podman",
            "/run/podman-init.d",
            "/runtime",
            "/run/../workspace",
            "/var",
            "/var/run/user",
            "/var/run/podman-init.d",
            "/var/runtime",
        ] {
            let mut launch = ContainerLaunchSpec::workspace("/host", destination);
            launch.mounts.push(ContainerMount::new(
                "/extra",
                destination,
                MountAccess::ReadOnly,
            ));
            reject_init_mount_conflicts(&launch).expect("unrelated destinations are allowed");
        }
        reject_init_mount_conflicts(&ContainerLaunchSpec::default()).unwrap();
    }

    /// The classifier and the flags are two readings of the same entry, so
    /// they must not drift: whatever spelling is accepted, podman is handed
    /// the one name the classifier compares. `podman_reads` is how podman
    /// takes a flag value, measured against 5.7: upper-cased, `CAP_` added
    /// when it is missing, and no `CAP_` stripped or doubled.
    #[test]
    fn every_accepted_capability_spelling_reaches_podman_as_the_name_compared() {
        let podman_reads = |value: &str| {
            let value = value.to_ascii_uppercase();
            if value.starts_with("CAP_") {
                value
            } else {
                format!("CAP_{value}")
            }
        };
        for (entry, name) in [
            ("NET_ADMIN", "NET_ADMIN"),
            ("CAP_NET_ADMIN", "NET_ADMIN"),
            ("net_admin", "NET_ADMIN"),
            ("cap_net_admin", "NET_ADMIN"),
            ("Cap_Net_Admin", "NET_ADMIN"),
            ("CAP_Net_Admin", "NET_ADMIN"),
            ("ALL", "ALL"),
            ("CAP_ALL", "ALL"),
            ("all", "ALL"),
        ] {
            for (flag, capabilities) in [
                (
                    "--cap-add=",
                    ContainerCapabilities {
                        cap_add: vec![entry.to_string()],
                        ..ContainerCapabilities::default()
                    },
                ),
                (
                    "--cap-drop=",
                    ContainerCapabilities {
                        cap_drop: vec![entry.to_string()],
                        ..ContainerCapabilities::default()
                    },
                ),
            ] {
                reject_malformed_capabilities(&capabilities)
                    .unwrap_or_else(|e| panic!("{entry:?} is accepted: {e}"));
                let args = argv(append_capability_flags(Cmd::new("podman"), &capabilities));
                let [_, emitted] = args.as_slice() else {
                    panic!("one flag for {entry:?}: {args:?}");
                };
                let value = emitted.strip_prefix(flag).expect("the flag asked for");
                assert_eq!(
                    podman_reads(value),
                    format!("CAP_{name}"),
                    "{flag}{entry} reaches podman as {name}"
                );
            }
        }
    }

    /// Neither launch path may reach podman with one: the refusal comes before
    /// anything is spawned, so this needs no engine.
    #[tokio::test]
    async fn both_launch_paths_refuse_a_capability_entry_that_is_not_one_name() {
        let launch = || ContainerLaunchSpec {
            capabilities: ContainerCapabilities {
                profile: CapabilityProfile::Default,
                cap_drop: Vec::new(),
                cap_add: vec!["SYS_ADMIN,NET_ADMIN".to_string()],
            },
            ..ContainerLaunchSpec::default()
        };
        let image = ImageTag::new("outrig-test-never-run");

        let error = Container::start_named(&image, launch(), "outrig-test-never".into(), None)
            .await
            .expect_err("start_named refuses it");
        assert!(matches!(error, OutrigError::Configuration(_)), "{error:?}");

        let options = ContainerCreateOptions::new(image, launch(), "outrig-test-never");
        let error = Container::create_initialized(options)
            .await
            .expect_err("create_initialized refuses it");
        assert!(matches!(error, OutrigError::Configuration(_)), "{error:?}");
    }

    #[test]
    fn podman_run_args_render_drop_all_before_explicit_adds() {
        let launch = ContainerLaunchSpec {
            workspace: None,
            mounts: Vec::new(),
            capabilities: ContainerCapabilities {
                profile: CapabilityProfile::DropAll,
                cap_drop: vec!["CAP_MKNOD".to_string()],
                cap_add: vec!["CAP_NET_BIND_SERVICE".to_string()],
            },
            labels: BTreeMap::new(),
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "--userns=keep-id",
                "--cap-drop=ALL",
                "--cap-drop=MKNOD",
                "--cap-add=NET_BIND_SERVICE",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    #[test]
    fn podman_run_args_render_devices_in_declaration_order() {
        let launch = ContainerLaunchSpec {
            devices: vec!["/dev/fuse".to_string(), "/dev/kvm".to_string()],
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "--userns=keep-id",
                "--device=/dev/fuse",
                "--device=/dev/kvm",
                "--security-opt=no-new-privileges",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    /// Each entry gets its own `--security-opt`, and `ALL` reaches podman as
    /// written -- an image asking for `/proc/*` must not be widened into it.
    #[test]
    fn podman_run_args_render_unmask_entries_in_declaration_order() {
        let launch = ContainerLaunchSpec {
            unmask: vec!["/proc/*".to_string(), "ALL".to_string()],
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "--userns=keep-id",
                "--security-opt=no-new-privileges",
                "--security-opt=unmask=/proc/*",
                "--security-opt=unmask=ALL",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    /// The measured recipe for a nested rootless podman, pinned whole so the
    /// combination cannot rot one flag at a time; `doc/concepts/containers.md`
    /// explains what each one buys. Note what is *not* here:
    /// `no_new_privileges` stays on.
    #[test]
    fn podman_run_args_carry_the_whole_nested_runtime_recipe() {
        let launch = ContainerLaunchSpec {
            capabilities: ContainerCapabilities {
                profile: CapabilityProfile::Default,
                cap_drop: Vec::new(),
                cap_add: vec!["SYS_ADMIN".to_string()],
            },
            devices: vec!["/dev/fuse".to_string(), "/dev/net/tun".to_string()],
            unmask: vec!["/proc/*".to_string()],
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "--userns=keep-id",
                "--cap-add=SYS_ADMIN",
                "--device=/dev/fuse",
                "--device=/dev/net/tun",
                "--security-opt=no-new-privileges",
                "--security-opt=unmask=/proc/*",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    /// Clearing `no_new_privileges` must remove exactly one flag. `--pull=never`
    /// and `--userns=keep-id` are the neighbors most at risk from an edit to the
    /// hardening tail, so this pins them explicitly.
    #[test]
    fn podman_run_args_drop_only_no_new_privileges_when_cleared() {
        let launch = ContainerLaunchSpec {
            no_new_privileges: false,
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "--userns=keep-id",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    #[test]
    fn podman_run_args_combine_devices_and_privileges_with_drop_all() {
        let launch = ContainerLaunchSpec {
            capabilities: ContainerCapabilities {
                profile: CapabilityProfile::DropAll,
                cap_drop: Vec::new(),
                cap_add: vec!["SYS_ADMIN".to_string()],
            },
            devices: vec!["/dev/fuse".to_string()],
            no_new_privileges: false,
            ..Default::default()
        };

        let args = argv(build_podman_run_cmd(
            &ImageTag::new("local:test"),
            "outrig-test",
            &launch,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "run",
                "-d",
                "--rm",
                "--init",
                "--stop-signal=SIGKILL",
                "--name",
                "outrig-test",
                "--userns=keep-id",
                "--cap-drop=ALL",
                "--cap-add=SYS_ADMIN",
                "--device=/dev/fuse",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "local:test",
                "sleep",
                "infinity",
            ]
        );
    }

    /// Sidecars go out through `podman create`, which shares
    /// `append_launch_flags`, so all three keys must reach them too. Clearing
    /// `no_new_privileges` here also pins that `unmask` stands on its own: it
    /// is emitted with no `--security-opt=no-new-privileges` ahead of it.
    #[test]
    fn podman_create_args_carry_devices_and_privileges() {
        let launch = ContainerLaunchSpec {
            devices: vec!["/dev/fuse".to_string()],
            no_new_privileges: false,
            unmask: vec!["/proc/*".to_string()],
            ..Default::default()
        };

        let args = argv(build_podman_create_cmd(
            &ContainerCreateOptions::new(ImageTag::new("local:test"), launch, "outrig-test-fetch"),
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert_eq!(
            args,
            vec![
                "podman",
                "create",
                "--name",
                "outrig-test-fetch",
                "--userns=keep-id",
                "--device=/dev/fuse",
                "--security-opt=unmask=/proc/*",
                "--http-proxy=false",
                "--image-volume=ignore",
                "--pull=never",
                "--label",
                "org.outrig.attempt=testtoken",
                "--interactive",
                "--rm",
                "local:test",
            ]
        );
    }

    /// Each `with_*` is the only path to its field, and a field that never
    /// reaches the command line is a silently-dropped knob -- the failure mode
    /// an options struct makes easy. Asserts against the same builder
    /// `create_initialized` calls.
    #[test]
    fn every_create_option_setter_reaches_the_podman_command() {
        let options = ContainerCreateOptions::new(
            ImageTag::new("docker.io/mcp/filesystem:latest"),
            ContainerLaunchSpec::default(),
            "outrig-test-fs",
        )
        .with_env(BTreeMap::from([(
            "TOKEN".to_string(),
            "secret".to_string(),
        )]))
        .with_intercept_dns(true)
        .with_args(vec!["/workspace".to_string()]);

        let args = argv(build_podman_create_cmd(
            &options,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));

        assert!(args.contains(&"outrig-test-fs".to_string()), "{args:?}");
        assert!(
            args.contains(&"docker.io/mcp/filesystem:latest".to_string()),
            "{args:?}"
        );
        assert!(args.contains(&"TOKEN=secret".to_string()), "{args:?}");
        assert!(
            args.contains(&crate::network::INTERCEPT_DNS_NAMESERVER.to_string()),
            "{args:?}"
        );
        assert_eq!(
            args.last().expect("argv is non-empty"),
            "/workspace",
            "entrypoint args come last: {args:?}"
        );
    }

    /// A post-bootstrap handle with fixed ids, so an exec argv is the same on
    /// every machine. `attach` rather than a struct literal: it is the public
    /// path to an un-owned handle, so `Drop` fires no `podman rm -f` for a
    /// container that was never created. Only the bootstrap-set fields are
    /// touched afterward, because nothing public sets them without podman.
    fn bootstrapped_container() -> Container {
        let mut container =
            Container::attach("outrig-test-exec", ImageTag::new("local:test"), None, None);
        container.user_name = Some("dev".to_string());
        container.home = Some("/home/dev".to_string());
        container.group_name = Some("dev".to_string());
        container.uid = 1000;
        container.gid = 1000;
        container
    }

    /// The home is the one bootstrap resolved, so a root caller's exec gets
    /// the image's own `/root` -- or whatever its entry names -- and not a
    /// `/home/root` rebuilt from the name (#399).
    #[test]
    fn a_root_handle_execs_with_the_home_bootstrap_resolved() {
        // The common case, which has not moved.
        assert_eq!(
            bootstrapped_container().home_dir().as_deref(),
            Some("/home/dev")
        );

        for home in ["/root", "/var/lib/root"] {
            let mut container = bootstrapped_container();
            container.user_name = Some("root".to_string());
            container.home = Some(home.to_string());
            container.uid = 0;
            container.gid = 0;

            assert_eq!(container.home_dir().as_deref(), Some(home));
            let args = argv(container.build_exec_argv(&["id".to_string()], &ExecOptions::new()));
            let home_env = format!("HOME={home}");
            assert_eq!(
                args,
                vec![
                    "podman",
                    "exec",
                    "-i",
                    "--user=0:0",
                    "--env",
                    home_env.as_str(),
                    "outrig-test-exec",
                    "id",
                ]
            );
        }
    }

    /// Before bootstrap there is no home to hand a sidecar, and an exec has no
    /// user to run as.
    #[test]
    #[should_panic(expected = "bootstrap_user must be called before build_exec_argv")]
    fn an_exec_before_bootstrap_panics() {
        let container =
            Container::attach("outrig-test-exec", ImageTag::new("local:test"), None, None);
        assert_eq!(container.home_dir(), None);
        container.build_exec_argv(&["true".to_string()], &ExecOptions::new());
    }

    /// `podman diff --format json` prints an object with the paths under each
    /// kind that has any, and `{}` for no change at all: `/etc/passwd` counts when
    /// it is listed, and only that exact path. Anything that is not such an object
    /// is not an answer, and shows nothing unchanged.
    #[test]
    fn the_diff_lists_passwd_when_it_is_added_or_changed() {
        for (diff, listed) in [
            ("{}", false),
            ("\n {}\n", false),
            (r#"{"changed":["/etc/group"],"added":["/data"]}"#, false),
            (r#"{"changed":["/etc","/etc/group","/etc/passwd"]}"#, true),
            (r#"{"added":["/etc/passwd"]}"#, true),
            (r#"{"changed":null,"added":[]}"#, false),
            (
                r#"{"changed":["/etc/passwd-","/usr/etc/passwd","/etc/passwd/x"]}"#,
                false,
            ),
            // Whatever the kinds are called.
            (r#"{"modified":["/etc/passwd"]}"#, true),
            // As podman 4.9.3 prints it, for an image with no account at uid 0.
            (
                "{\n     \"changed\": [\n          \"/etc/passwd\"\n     ],\n     \"added\": [\n          \"/data\"\n     ]\n}\n",
                true,
            ),
            ("", true),
            ("not json", true),
            ("[]", true),
            ("null", true),
            (r#""/etc/passwd""#, true),
        ] {
            assert_eq!(diff_lists_passwd(diff.as_bytes()), listed, "{diff:?}");
        }
    }

    /// The file counts as changed unless the diff says it did not: an engine that
    /// fails, or prints something else, cannot vouch for its entries.
    #[tokio::test]
    async fn passwd_is_changed_unless_the_diff_says_it_is_not() {
        let _emitting = crate::process::process_tests::emitting().await;
        for (diff, changed) in [
            (Some("{}"), false),
            (Some(r#"{"changed":["/etc/passwd"]}"#), true),
            (Some("not json"), true),
            (None, true),
        ] {
            let mut container = Container::stops_cleanly();
            container.engine_override = vec![(
                "diff",
                match diff {
                    Some(printed) => Cmd::new("/bin/echo").arg(printed),
                    None => Cmd::new("/bin/false"),
                },
            )];
            assert_eq!(container.passwd_changed().await, changed, "{diff:?}");
        }
    }

    #[test]
    fn podman_exec_args_without_workdir_are_byte_identical() {
        let args = argv(
            bootstrapped_container()
                .build_exec_argv(&["id".to_string(), "-un".to_string()], &ExecOptions::new()),
        );
        assert_eq!(
            args,
            vec![
                "podman",
                "exec",
                "-i",
                "--user=1000:1000",
                "--env",
                "HOME=/home/dev",
                "outrig-test-exec",
                "id",
                "-un",
            ]
        );
    }

    /// Same reasoning as `every_create_option_setter_reaches_the_podman_command`,
    /// plus it pins where `--workdir` sits: after the `--env` block and before
    /// the container name, so the no-workdir argv above stays a strict prefix
    /// of this one.
    #[test]
    fn every_exec_option_setter_reaches_the_podman_command() {
        let options = ExecOptions::new()
            .with_env(BTreeMap::from([
                ("ZONE".to_string(), "utc".to_string()),
                ("TOKEN".to_string(), "secret".to_string()),
            ]))
            .with_workdir("/workspace/sub");

        let args = argv(bootstrapped_container().build_exec_argv(&["pwd".to_string()], &options));

        assert_eq!(
            args,
            vec![
                "podman",
                "exec",
                "-i",
                "--user=1000:1000",
                "--env",
                "HOME=/home/dev",
                // BTreeMap order, not insertion order.
                "--env",
                "TOKEN=secret",
                "--env",
                "ZONE=utc",
                "--workdir",
                "/workspace/sub",
                "outrig-test-exec",
                "pwd",
            ]
        );
    }

    /// A `${VAR}` entry and a literal, resolved as the MCP and sidecar paths
    /// hand them over.
    fn resolved_env() -> BTreeMap<String, ResolvedEnvValue> {
        BTreeMap::from([
            (
                "TOKEN".to_string(),
                ResolvedEnvValue::assume(EnvValue::EnvRef("FETCH_TOKEN".to_string()), "s3cret"),
            ),
            ("ZONE".to_string(), ResolvedEnvValue::literal("utc")),
        ])
    }

    /// Options for a sidecar with no environment yet.
    fn create_options() -> ContainerCreateOptions {
        ContainerCreateOptions::new(
            ImageTag::new("local:test"),
            ContainerLaunchSpec::default(),
            "outrig-test-fs",
        )
    }

    /// `cmd` passes `TOKEN` by name: bare on the argv, its value only in the
    /// hidden environment, and shown as the reference.
    fn assert_token_passed_by_name(cmd: &Cmd) {
        let args = argv(cmd.clone());
        assert!(args.windows(2).any(|w| w == ["--env", "TOKEN"]), "{args:?}");
        assert!(args.iter().all(|arg| !arg.contains("s3cret")), "{args:?}");
        assert_eq!(
            cmd.hidden_env(),
            [("TOKEN".to_string(), "s3cret".to_string())]
        );
        let rendered = cmd.render();
        assert!(rendered.contains("'TOKEN=${FETCH_TOKEN}'"), "{rendered}");
        assert!(!rendered.contains("s3cret"), "{rendered}");
    }

    /// The exec-stdio client lives as long as the session, so this is the
    /// argv `ps` shows for all of it.
    #[test]
    fn a_resolved_reference_reaches_podman_exec_by_name() {
        let cmd = bootstrapped_container().build_exec_argv(
            &["pwd".to_string()],
            &ExecOptions::new().with_resolved_env(resolved_env()),
        );

        assert_eq!(
            argv(cmd.clone()),
            vec![
                "podman",
                "exec",
                "-i",
                "--user=1000:1000",
                "--env",
                "HOME=/home/dev",
                "--env",
                "TOKEN",
                "--env",
                "ZONE=utc",
                "outrig-test-exec",
                "pwd",
            ]
        );
        assert_eq!(
            cmd.hidden_env(),
            [("TOKEN".to_string(), "s3cret".to_string())]
        );
        let rendered = cmd.render();
        assert!(
            rendered.contains("--env 'TOKEN=${FETCH_TOKEN}' --env ZONE=utc"),
            "{rendered}"
        );
        assert!(!rendered.contains("s3cret"), "{rendered}");
    }

    #[test]
    fn a_resolved_reference_reaches_podman_create_by_name() {
        let options = create_options().with_resolved_env(resolved_env());
        assert_eq!(
            options.env["TOKEN"].value(),
            "s3cret",
            "env holds the values"
        );

        let cmd = build_podman_create_cmd(&options, false, "org.outrig.attempt=testtoken", None);

        assert_token_passed_by_name(&cmd);
        let args = argv(cmd);
        assert!(
            args.windows(2).any(|w| w == ["--env", "ZONE=utc"]),
            "{args:?}"
        );
    }

    /// Issue #476: `env` is what a caller moves between options objects, and
    /// the reference has to travel in it. Held as plain strings, a copy into
    /// the next object was passed and shown as the value.
    #[test]
    fn a_reference_copied_between_options_is_still_passed_by_name() {
        let exec = ExecOptions::new().with_resolved_env(resolved_env());
        let create = create_options().with_resolved_env(exec.env.clone());
        let exec_again = ExecOptions::new().with_resolved_env(create.env.clone());

        assert_token_passed_by_name(&build_podman_create_cmd(
            &create,
            false,
            "org.outrig.attempt=testtoken",
            None,
        ));
        assert_token_passed_by_name(
            &bootstrapped_container().build_exec_argv(&["pwd".to_string()], &exec_again),
        );
    }

    /// `with_env` takes strings the caller chose, so even one shaped like a
    /// reference is text: it is not looked up, and nothing is hidden.
    #[test]
    fn with_env_wraps_each_value_as_a_literal() {
        let plain = BTreeMap::from([
            ("LOOKS_LIKE_REF".to_string(), "${FETCH_TOKEN}".to_string()),
            ("TOKEN".to_string(), "s3cret".to_string()),
        ]);
        let exec = ExecOptions::new().with_env(plain.clone());
        let create = create_options().with_env(plain);

        let cmds = [
            bootstrapped_container().build_exec_argv(&["pwd".to_string()], &exec),
            build_podman_create_cmd(&create, false, "org.outrig.attempt=testtoken", None),
        ];
        for cmd in cmds {
            let args = argv(cmd.clone());
            assert!(
                args.contains(&"LOOKS_LIKE_REF=${FETCH_TOKEN}".to_string()),
                "{args:?}"
            );
            assert!(args.contains(&"TOKEN=s3cret".to_string()), "{args:?}");
            assert!(cmd.hidden_env().is_empty());
        }
    }

    #[test]
    fn options_debug_shows_a_reference_not_its_value() {
        let exec = format!("{:?}", ExecOptions::new().with_resolved_env(resolved_env()));
        let create = format!(
            "{:?}",
            ContainerCreateOptions::new(
                ImageTag::new("local:test"),
                ContainerLaunchSpec::default(),
                "outrig-test-fs",
            )
            .with_resolved_env(resolved_env())
        );

        for debug in [exec, create] {
            assert!(debug.contains("\"TOKEN\": \"${FETCH_TOKEN}\""), "{debug}");
            assert!(debug.contains("\"ZONE\": \"utc\""), "{debug}");
            assert!(!debug.contains("s3cret"), "{debug}");
        }
    }
}
