//! The session an owner holds: its rounds, its user channel, its interrupter,
//! and how it stops.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use super::application::{ApplicationIdentity, Prepared};
use super::assessment::{self, Advice, AssessOptions, Assessment, ChannelCount, Fact, LoopTasks};
use super::bindings::{Bindings, Brief};
use super::builder::{self, SessionBuilder};
use super::channels::{Channel, Channels};
use super::event::{AgentInstanceId, Payload, SessionState};
use super::history::{Conversation, UsageTotals};
use super::lifecycle::Lifecycle;
use super::mcp::McpServices;
use super::registry::ChannelSnapshot;
use super::report::{
    self, EventDelivery, ExecutionOutcome, ExecutionStatus, ShutdownReport, Stopped,
};
use super::root::{ConstructSpec, Owner, RootError, RootHandle};
use super::roster::Roster;
use super::services::Services;
use super::skills::{Catalog, SkillBrief};
use super::stop::{ModelRequests, RoundStop};
use super::{Closed, ClosedBy, Failure, SessionError, UserChannel};
use crate::Outrig;
use crate::agent::children::{self, Children, Exportable, NotChanged, NotExportable};
use crate::agent::ledger::{CallSlot, Ledger};
use crate::agent::orientation::Holdings;
use crate::agent::request_limit::{Change, RequestLimit};
use crate::agent::window::Windows;
use crate::agent::{Agent, AgentError, Pin, Prepared as Attached, ResolvedAgent};
use crate::config::{Config, Secrets};
use crate::python::host::{Interpreter, InterpreterError, PRIMARY, Waits, bindings_message};
use crate::python::hosted::Relay;
use crate::python::supervisor::STOP_GRACE;

/// How long an execution an interrupt reached has to end of its own accord --
/// run its `finally` blocks, report an error -- before the container stops.
const TERMINATE_GRACE: Duration = Duration::from_secs(1);

/// How long, once the container has stopped, the interpreter's exit is waited
/// for, so the session records it before its report: the host's own grace for
/// an exiting interpreter, and a second.
const EXIT_WAIT: Duration = Duration::from_secs(6);

/// Who publishes a session's records, and which payload schema they use.
/// These are also the fields of its first event, `session.producer`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct Producer {
    /// The publishing program: `outrig`.
    pub name: String,
    /// The publishing crate's version.
    pub version: String,
    /// The payload schema version; see [`super::event::SCHEMA`].
    pub schema: u32,
    /// The owner's opaque durable task identity, when given.
    pub task: Option<String>,
}

impl Producer {
    pub(crate) fn current(task: Option<String>) -> Self {
        Self {
            name: "outrig".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            schema: super::event::SCHEMA,
            task,
        }
    }
}

/// A running session: a container, the Python interpreter in it, and --
/// unless it was started with [`SessionBuilder::no_primary`] -- the primary
/// agent that acts by writing Python there, driven one round at a time.
///
/// Its owner drives rounds ([`Session::round`]), talks to the agent through
/// its `user` channel ([`Session::user_channel`]), watches it through the
/// subscriptions it was started with, and stops it with
/// [`Session::shutdown`], whose report says whether everything it started has
/// stopped. A round ending is not the work being done: Python a round started
/// can still be running, which its outcome names.
///
/// A session with no primary agent has everything else a session has -- its
/// container and interpreter, its bindings, admission, events and report --
/// and no rounds: [`Session::round`] returns [`SessionError::NoPrimary`], and
/// [`Session::user_channel`], [`Session::interrupter`] and [`Session::model`]
/// return `None`. It is idle from its start until it closes.
pub struct Session {
    id: String,
    resumed: std::sync::Mutex<Option<super::ResumeOutcome>>,
    restore_steps: std::collections::BTreeMap<&'static str, Duration>,
    /// The resumed root's history and reset notice, retained until construction succeeds.
    pending_resume: std::sync::Mutex<Option<(Option<Conversation>, String)>>,
    /// Serialize attempts only while the resumed root has not been constructed.
    resume_construct_gate: tokio::sync::Mutex<()>,
    resume_context: Option<super::resume::Prepared>,
    storage: Option<Arc<dyn super::Storage>>,
    mount_captures: Vec<super::mount_capture::Registration>,
    cadence: Option<super::SaveCadence>,
    cadence_rounds: u64,
    cadence_since: tokio::time::Instant,
    cadence_last: Arc<std::sync::Mutex<Option<serde_json::Value>>>,
    saves: Arc<tokio::sync::Mutex<()>>,
    staging:
        Arc<std::sync::Mutex<Option<tokio::sync::watch::Receiver<Option<super::SaveOutcome>>>>>,
    publish_slots: Arc<tokio::sync::Semaphore>,
    staged_slots: Arc<tokio::sync::Semaphore>,
    sleep_guard: tokio::sync::Mutex<Option<save::SaveHolds>>,
    sleep_unresolved: std::sync::atomic::AtomicBool,
    save_sequence: std::sync::atomic::AtomicU64,
    last_save: Arc<std::sync::Mutex<Option<serde_json::Value>>>,
    committed: Arc<std::sync::Mutex<Option<CommittedState>>>,
    publications: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    publication_receivers: Arc<
        std::sync::Mutex<std::collections::HashMap<super::Checkpoint, super::PublicationHandle>>,
    >,
    close_publications: Arc<std::sync::Mutex<Vec<super::Checkpoint>>>,
    /// The primary agent, when the session has one.
    agent: Option<Agent>,
    interpreter: Interpreter,
    container: Option<Outrig>,
    container_name: String,
    lifecycle: Arc<Lifecycle>,
    bindings: Bindings,
    /// The services its owner gave, and their calls.
    services: Services,
    /// The MCP services it placed, bound among `services`.
    mcp: McpServices,
    /// The external channels its owner declared.
    channels: Channels,
    selections: super::continuation::Selections,
    /// The application code it runs, when its owner gave any.
    application: Option<ApplicationIdentity>,
    /// Every model call the session makes, whichever agent makes it.
    ledger: Ledger,
    /// The child agents its agents launch.
    children: Children,
    /// Its owner, as the parent of the roots it constructs, once it has
    /// constructed one.
    owner: OnceLock<Arc<Owner>>,
    /// The root its builder constructed as it started, if it asked for one.
    constructed: Option<RootHandle>,
    /// Why its shutdown is to say it is not proven stopped, for a test.
    #[cfg(test)]
    fail_stop: Option<String>,
}

/// Dropping a resumed construction before its answer cannot prove whether its first round
/// ran. Close admission rather than let another root silently reuse that continuation.
struct ResumeConstruction {
    lifecycle: Arc<Lifecycle>,
    answered: bool,
}

impl Drop for ResumeConstruction {
    fn drop(&mut self) {
        if !self.answered {
            self.lifecycle.close(ClosedBy::Owner);
        }
    }
}

/// The one publication acknowledged by storage that a forced stop may rely on.
#[derive(Clone)]
pub(crate) struct CommittedState {
    pub(crate) checkpoint: super::Checkpoint,
    pub(crate) turns: std::collections::BTreeMap<String, usize>,
    pub(crate) files: Vec<super::CapturedFile>,
    pub(crate) designation: super::Designation,
}

fn changed_paths(
    selections: &super::continuation::Selections,
    state: &CommittedState,
    now: &super::Designation,
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: std::time::Instant,
    unverified: &mut Vec<String>,
) -> Vec<String> {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    let mut changed = Vec::new();
    for entry in &state.files {
        if cancelled.load(std::sync::atomic::Ordering::Acquire)
            || std::time::Instant::now() >= deadline
        {
            unverified.push(entry.path.display().to_string());
            continue;
        }
        let observed = (|| -> Result<String, String> {
            let root = state
                .designation
                .paths
                .iter()
                .filter(|root| entry.path.starts_with(&root.path))
                .max_by_key(|root| root.path.components().count())
                .ok_or("file no longer has a designated mount")?;
            let pinned = selections.open_selected(root)?;
            let relative = entry
                .path
                .strip_prefix(&root.path)
                .map_err(|e| e.to_string())?;
            let mut file = if relative.as_os_str().is_empty() {
                pinned
            } else {
                super::cut::open_beneath(&pinned, relative)?
            };
            let metadata = file.metadata().map_err(|e| e.to_string())?;
            let mut digest = blake3::Hasher::new();
            if entry.directory && metadata.is_dir() {
                let mut names = std::fs::read_dir(format!("/proc/self/fd/{}", file.as_raw_fd()))
                    .map_err(|e| e.to_string())?
                    .take(10_001)
                    .map(|row| row.map(|row| row.file_name()).map_err(|e| e.to_string()))
                    .collect::<Result<Vec<_>, _>>()?;
                if names.len() > 10_000 {
                    return Err("directory exceeds verification bound".into());
                }
                names.sort();
                for name in names {
                    if cancelled.load(std::sync::atomic::Ordering::Acquire)
                        || std::time::Instant::now() >= deadline
                    {
                        return Err("verification deadline passed".into());
                    }
                    digest.update(&(name.as_bytes().len() as u64).to_le_bytes());
                    digest.update(name.as_bytes());
                }
            } else if !entry.directory && metadata.is_file() {
                if metadata.len() != entry.size {
                    return Err("selected size changed".into());
                }
                let mut remaining = entry.size;
                let mut buffer = [0u8; 64 << 10];
                while remaining > 0 {
                    if cancelled.load(std::sync::atomic::Ordering::Acquire)
                        || std::time::Instant::now() >= deadline
                    {
                        return Err("verification deadline passed".into());
                    }
                    let limit = remaining.min(buffer.len() as u64) as usize;
                    let count = file.read(&mut buffer[..limit]).map_err(|e| e.to_string())?;
                    if count == 0 {
                        return Err("selected file shrank".into());
                    }
                    remaining -= count as u64;
                    digest.update(&buffer[..count]);
                }
                let mut extra = [0u8];
                if file.read(&mut extra).map_err(|e| e.to_string())? != 0 {
                    return Err("selected file grew".into());
                }
            } else {
                return Err("file kind changed".into());
            }
            Ok(digest.finalize().to_hex().to_string())
        })();
        match observed {
            Ok(digest) if digest != entry.digest => changed.push(entry.path.display().to_string()),
            Err(reason)
                if matches!(
                    reason.as_str(),
                    "selected size changed"
                        | "selected file shrank"
                        | "selected file grew"
                        | "file kind changed"
                ) || reason.contains("No such file or directory")
                    || reason.contains("os error 2") =>
            {
                changed.push(entry.path.display().to_string())
            }
            Err(_) => unverified.push(entry.path.display().to_string()),
            _ => {}
        }
    }
    for selected in &now.paths {
        if !state
            .designation
            .paths
            .iter()
            .any(|saved| saved.path == selected.path && saved.host_path == selected.host_path)
        {
            changed.push(selected.path.display().to_string());
        }
    }
    for saved in &state.designation.paths {
        if !now
            .paths
            .iter()
            .any(|selected| selected.path == saved.path && selected.host_path == saved.host_path)
        {
            changed.push(saved.path.display().to_string());
        }
    }
    changed.sort();
    changed.dedup();
    unverified.sort();
    unverified.dedup();
    changed
}

fn unverified_paths(state: &CommittedState, now: &super::Designation) -> Vec<String> {
    let mut paths: Vec<_> = state
        .files
        .iter()
        .map(|entry| entry.path.display().to_string())
        .chain(
            state
                .designation
                .paths
                .iter()
                .map(|path| path.path.display().to_string()),
        )
        .chain(now.paths.iter().map(|path| path.path.display().to_string()))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// What a session's child agents are made from: the configuration and the
/// secrets the session was started with, the session's agent, whose limits
/// apply, the workspace their instructions name, and the session's skills,
/// which the root its owner constructs is told of.
pub(crate) struct ChildSetup {
    pub(crate) config: Arc<Config>,
    pub(crate) secrets: Arc<dyn Secrets>,
    pub(crate) agent: Option<String>,
    pub(crate) workspace: Option<PathBuf>,
    pub(crate) skills: Vec<SkillBrief>,
    pub(crate) selections: Option<super::continuation::Selections>,
}

impl Session {
    /// A session over what its start launched: `interpreter`, in `container`
    /// when there is one, moving through `lifecycle`, beside `bindings`. The
    /// interpreter's admission is the session's, and its exit closes it. It
    /// has no primary agent until [`Session::build_primary`] builds one. Its
    /// agents' children are made from `setup`, under the limits its
    /// configuration sets for its agent, and told of `services` as of
    /// `bindings`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: String,
        interpreter: Interpreter,
        container: Option<Outrig>,
        container_name: String,
        lifecycle: Arc<Lifecycle>,
        bindings: Bindings,
        services: Services,
        mcp: McpServices,
        channels: Channels,
        setup: ChildSetup,
    ) -> Self {
        lifecycle.attach(interpreter.gate());
        // Weak: the interpreter outlives nothing the session holds, and a strong
        // reference from it back to the session would.
        let weak: Weak<Lifecycle> = Arc::downgrade(&lifecycle);
        interpreter.on_exit(move || {
            if let Some(lifecycle) = weak.upgrade() {
                lifecycle.exited();
            }
        });
        let selections = setup
            .selections
            .unwrap_or_else(|| super::continuation::Selections::new(Vec::new()));
        selections.serve(&interpreter);
        let limits = setup.config.limits(setup.agent.as_deref());
        let ledger = Ledger::new(
            lifecycle.events().clone(),
            Some(limits.model_concurrency_max as usize),
            limits.token_budget,
        );
        let children = Children::new(
            interpreter.clone(),
            ledger.clone(),
            Arc::clone(&lifecycle),
            children::Settings {
                config: setup.config,
                secrets: setup.secrets,
                agent: setup.agent,
                limits,
                workspace: setup.workspace,
                windows: Windows::default(),
                bindings: bindings.briefs(),
                services: services.briefs(),
                skills: setup.skills,
                container: container_name.clone(),
                channels: channels.clone(),
            },
        );
        channels.lend(children.rounds());
        let publication_receivers: Arc<
            std::sync::Mutex<
                std::collections::HashMap<super::Checkpoint, super::PublicationHandle>,
            >,
        > = Arc::new(std::sync::Mutex::default());
        let close_publications = Arc::new(std::sync::Mutex::new(Vec::new()));
        let pending = Arc::clone(&publication_receivers);
        let closed = Arc::clone(&close_publications);
        // Closers run before the close signal fires, so a publication only the close
        // would settle -- a sleep waiting for its answer -- is still unsettled here.
        lifecycle.on_close(Arc::new(move |_| {
            let registry = pending.lock().unwrap_or_else(|e| e.into_inner());
            let at_close: Vec<_> = registry
                .iter()
                .filter(|(_, handle)| handle.receiver.borrow().is_none())
                .map(|(checkpoint, _)| checkpoint.clone())
                .collect();
            *closed.lock().unwrap_or_else(|e| e.into_inner()) = at_close;
        }));
        Self {
            id,
            restore_steps: Default::default(),
            resumed: std::sync::Mutex::new(None),
            pending_resume: std::sync::Mutex::new(None),
            resume_construct_gate: tokio::sync::Mutex::new(()),
            resume_context: None,
            storage: None,
            mount_captures: Vec::new(),
            cadence: None,
            cadence_rounds: 0,
            cadence_since: tokio::time::Instant::now(),
            cadence_last: Arc::new(std::sync::Mutex::new(None)),
            saves: Arc::new(tokio::sync::Mutex::new(())),
            staging: Arc::new(std::sync::Mutex::new(None)),
            publish_slots: Arc::new(tokio::sync::Semaphore::new(1)),
            staged_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            sleep_guard: tokio::sync::Mutex::new(None),
            sleep_unresolved: std::sync::atomic::AtomicBool::new(false),
            save_sequence: std::sync::atomic::AtomicU64::new(0),
            last_save: Arc::new(std::sync::Mutex::new(None)),
            committed: Arc::new(std::sync::Mutex::new(None)),
            publications: std::sync::Mutex::new(Vec::new()),
            publication_receivers,
            close_publications,
            agent: None,
            interpreter,
            container,
            container_name,
            lifecycle,
            bindings,
            services,
            mcp,
            channels,
            selections,
            application: None,
            ledger,
            children,
            owner: OnceLock::new(),
            constructed: None,
            #[cfg(test)]
            fail_stop: None,
        }
    }

    /// Install host-decoded recovery data before a primary opens or a root constructor runs.
    pub(crate) async fn install_resume(
        &mut self,
        outcome: super::ResumeOutcome,
        restored: serde_json::Map<String, serde_json::Value>,
        manifest: serde_json::Value,
        history: Option<Conversation>,
        clock: &mut super::resume::ResumeClock,
    ) -> Result<(), SessionError> {
        let saved = &manifest["saved"]["obligations"];
        let high = ["user_messages", "accepted_results"]
            .iter()
            .flat_map(|key| saved[*key].as_array().into_iter().flatten())
            .filter_map(|item| item["id"].as_u64())
            .max()
            .unwrap_or(0);
        self.interpreter.reserve_ids_through(high);
        self.interpreter
            .restore_continuation(restored, manifest)
            .await
            .map_err(|error| SessionError::Start(Failure(AgentError::from(error))))?;
        *self
            .pending_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((history, outcome.notice.clone()));
        self.restore_steps = clock.finish_install();
        self.lifecycle.events().emit(Payload::ContinuationResumed {
            step_durations: self.restore_steps.clone(),
            outcome: outcome.clone(),
        });
        *self.resumed.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
        Ok(())
    }

    /// Keep immutable checkpoint inputs for association refresh before a late root and for
    /// continuation obligations carried into the next save.
    pub(crate) fn resume_context(&mut self, prepared: super::resume::Prepared) {
        self.resume_context = Some(prepared);
    }

    /// What this session resumed, including its first-round reset and reconciliation notice.
    pub fn resumed(&self) -> Option<super::ResumeOutcome> {
        self.resumed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Seed saved external-channel positions before any first round.
    pub(crate) fn restore_channels(&self, descriptors: &[serde_json::Value]) -> Result<(), String> {
        self.channels.restore(descriptors)
    }

    /// Current associations, never saved clients, tokens, proxies or sockets.
    pub(crate) fn resume_obligations(&self) -> serde_json::Value {
        serde_json::json!({
            "application": self.application.as_ref().map(|app| serde_json::json!({
                "digest": app.digest, "label": app.label, "requires": app.requires,
            })),
            "facilities": self.services.briefs().into_iter().map(|brief| brief.name).collect::<Vec<_>>(),
            "service_identities": self.services.identities(),
            "bindings": self.bindings.briefs().into_iter().chain(self.children.injected_briefs()).map(|brief| brief.name).collect::<Vec<_>>(),
            "channels": self.channels.names(),
            "positions": self.channels.restore_descriptors(),
            "mcp": self.mcp.outcomes().into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
        })
    }

    fn register_publication(
        &self,
        checkpoint: super::Checkpoint,
        handle: super::PublicationHandle,
    ) {
        let mut registry = self
            .publication_receivers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        registry.insert(checkpoint.clone(), handle);
        if self.lifecycle.closed().is_some() {
            self.close_publications
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(checkpoint);
        }
    }

    pub(crate) fn with_cadence(mut self, cadence: Option<super::SaveCadence>) -> Self {
        self.cadence = cadence;
        self
    }

    pub(crate) fn with_mount_captures(
        mut self,
        captures: Vec<super::mount_capture::Registration>,
    ) -> Self {
        self.mount_captures = captures;
        self
    }

    pub(crate) fn with_storage(mut self, storage: Option<Arc<dyn super::Storage>>) -> Self {
        self.storage = storage;
        self
    }

    /// The session, whose shutdown says it is not proven stopped for
    /// `reason`, when one is given.
    #[cfg(test)]
    pub(crate) fn failing(mut self, reason: Option<String>) -> Self {
        self.fail_stop = reason;
        self
    }

    /// Open the primary agent's kernel, on the interpreter's main thread, and
    /// build the agent `resolved` names over it, in a container whose
    /// workspace is `workspace`, told of the session's skills, `catalog`, and
    /// sent directives naming them: its spend recorded in the session's
    /// ledger, its rounds moving the session's state, and its conversation
    /// seeded with `attached` when the owner attached one.
    pub(crate) async fn build_primary(
        &mut self,
        resolved: &mut ResolvedAgent,
        workspace: Option<&Path>,
        catalog: &Arc<Catalog>,
        attached: Option<Attached>,
    ) -> Result<(), AgentError> {
        self.interpreter.open(PRIMARY).await?;
        // After the kernel is open, so a start that fails before it asks
        // nothing; the session goes on whatever the provider says.
        self.children.windows().fill(&mut resolved.candidates).await;
        let limit = RequestLimit::new(self.children.limit_config());
        if let Some(saved) = attached.as_ref().and_then(Attached::model_requests) {
            limit.restore(saved);
        }
        // Before the agent is built, which names the model its first call
        // starts at.
        let pin = Pin::new(
            resolved,
            attached.as_ref().and_then(Attached::selection),
            None,
        );
        let mut agent = Agent::build(
            resolved,
            self.interpreter.clone(),
            &self.container_name,
            workspace,
            Holdings {
                bindings: &self.bindings.briefs(),
                services: &self.services.briefs(),
                skills: &catalog.briefs(),
                catalog: Some(catalog),
                channels: &self.channels.manifest_of(PRIMARY),
            },
            CallSlot::new(self.ledger.clone(), self.interpreter.events().clone(), None)
                .limited(limit)
                .pinned(pin),
            Arc::clone(&self.lifecycle),
            self.resumed().map(|outcome| outcome.notice),
        )
        .await?;
        if let Some(attached) = attached {
            agent.attach(attached);
        }
        self.children.root(
            PRIMARY,
            1,
            &resolved.model,
            agent.slot().clone(),
            Some(agent.history.clone()),
        );
        agent.watch_requests(self.children.registry());
        self.pending_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.agent = Some(agent);
        Ok(())
    }

    /// Provision `application` into the interpreter before any kernel opens:
    /// tell it the code, as it sees it, and import the modules it names, each
    /// within `bound`, recording each step.
    pub(crate) async fn provision(
        &mut self,
        application: Prepared,
        bound: Duration,
    ) -> Result<(), InterpreterError> {
        let events = self.lifecycle.events();
        let in_container = self.container.is_some();
        let provisioned = application.provision(&self.interpreter, events, bound, in_container);
        self.application = Some(provisioned.await?);
        Ok(())
    }

    /// Tell the interpreter the session's channels, once its application code is there and
    /// before any agent is built, waiting within `bound` for each to be made, then push each
    /// one's initial items. `Err` says why the session cannot start.
    pub(crate) async fn declare_channels(&self, bound: Duration) -> Result<(), String> {
        self.channels.declare(&self.interpreter, bound).await
    }

    /// The session has started: idle.
    pub(crate) fn idle(&self) {
        self.lifecycle.set(SessionState::Idle);
    }

    /// Stop what the start launched, which failed after the session was put
    /// together: its bindings, then its container. Nothing is reported.
    pub(crate) async fn abandon(self) {
        let Self {
            container,
            mut bindings,
            mcp,
            ..
        } = self;
        mcp.close().await;
        builder::stop(container, &mut bindings).await;
    }

    /// Start a session of `agent` over `config`, with every default: keys from
    /// the process environment, no subscriber, nothing recorded, and a
    /// container described by `config` alone.
    ///
    /// That container runs the agent's `image`, or `default-image`, as its
    /// `[images.<name>]` block describes, its MCP servers and their sidecars
    /// started by the session as services (see
    /// [`container_spec`](super::container_spec)). It mounts a workspace
    /// only if `[workspace] host-path` declares one; repository-relative paths
    /// resolve against the current directory. Its logs go under
    /// `session-root`, or a directory of the system's temporary directory,
    /// as `<root>/<session id>/logs`. Its image is not pulled under the
    /// block's name: one `image-name` names must be present already.
    pub async fn start(
        config: Config,
        agent: Option<&str>,
        model: Option<&str>,
    ) -> Result<Session, SessionError> {
        SessionBuilder::new(config, agent, model).start().await
    }

    /// The session's id, which names its container `outrig-<id>` and its
    /// events' `source`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The producer facts published first in this session's stream, available even
    /// when no subscription was made or the first event has been lost to lag.
    pub fn producer(&self) -> &Producer {
        &self.lifecycle.producer
    }

    /// The `[models.<name>]` row the primary agent's next model call is tried
    /// against first, or `None` for a session with no primary agent. An alias
    /// has already been resolved to its models, so this never names an alias:
    /// it is the first of them this build can reach, or, on an alias whose
    /// `selection` is `sticky`, the member the agent's calls stay on, which a
    /// call can move. A call that fails there moves to the next, and the
    /// session's events name the model that answered each call.
    pub fn model(&self) -> Option<&str> {
        self.agent.as_ref().map(Agent::model)
    }

    /// The Python version the interpreter reported when it started, such as
    /// `3.13.15`.
    pub fn python_version(&self) -> &str {
        self.interpreter.version()
    }

    /// The name of the container the interpreter runs in.
    pub fn container_name(&self) -> &str {
        &self.container_name
    }

    /// Which application code the session runs -- its digest, its label and its requirement
    /// set -- or `None` when its owner gave none (see
    /// [`SessionBuilder::application`]).
    pub fn application(&self) -> Option<&ApplicationIdentity> {
        self.application.as_ref()
    }

    /// The user's end of the primary agent's `user` channel: how what the
    /// user types reaches the agent, and how what the agent sends reaches
    /// them. Every call hands out the same channel. `None` for a session with
    /// no primary agent, which has no user channel.
    pub fn user_channel(&self) -> Option<UserChannel> {
        self.agent.as_ref().and_then(Agent::user_channel)
    }

    /// The owner's end of the external channel `name`, which
    /// [`SessionBuilder::channel`] declared: how the owner pushes its holder
    /// items, closes it, and reads who holds it. Every call hands out the same
    /// channel. `None` for a name the session does not declare.
    pub fn channel(&self, name: &str) -> Option<Channel> {
        self.channels.handle(name)
    }

    /// Each external channel [`SessionBuilder::channel`] declared, as the
    /// session's registry holds it now, in the order they were declared: who
    /// holds it, what waits unread, what its holder consumed and its backend
    /// acknowledged, the requests received and outstanding, the sends whose
    /// outcome is uncertain, and what each agent sent in its latest rounds.
    /// Read from what the session keeps as items cross, never from its
    /// events, and of one moment: each id is in one place in it. The built-in
    /// `QUESTION_CHANNEL` route is included; it has no single holder, since
    /// each primary or owner-constructed root can ask its session owner.
    pub fn channels(&self) -> Vec<ChannelSnapshot> {
        self.channels.snapshot()
    }

    /// A function that stops the Python the current round is waiting on --
    /// what Ctrl-C does -- callable from another task while
    /// [`Session::round`] runs.
    ///
    /// The first call cancels that execution, and interrupts it too if its
    /// event loop has stopped turning; the model then reads how it ended, and
    /// the round goes on. A second call on the same execution stops waiting
    /// for it: it keeps the interpreter until it finishes, and its result
    /// reaches the model later. Each returns what it did, as a sentence for
    /// the user.
    ///
    /// It returns `None` when no call is waiting on Python -- the model is
    /// being called, or no round is -- and does nothing. Dropping the round's
    /// future is how to stop one there. Python left holding the interpreter
    /// with nothing waiting on it, after a second call or a dropped round, is
    /// [`Session::stop_held`]'s, between rounds.
    ///
    /// `None` for a session with no primary agent, which has no rounds to wait
    /// on Python.
    pub fn interrupter(&self) -> Option<impl Fn() -> Option<String> + Send + Sync + 'static> {
        self.agent.as_ref().map(Agent::interrupter)
    }

    /// Stop the execution left holding the interpreter with nothing waiting
    /// for it -- what Ctrl-C at the prompt does -- and say so, as a sentence
    /// for the user; `None`, doing nothing, when there is none.
    ///
    /// A second [`Session::interrupter`] call leaves one that way, as does
    /// dropping a round's future while a call waits on it; every submission is
    /// refused behind it until it ends. This cancels it and interrupts it,
    /// which ends one suspended on an await or blocked in a call of its own.
    /// For one that never started, because code an earlier execution left
    /// running holds the event loop, the interrupt lands in that code instead,
    /// as a first [`Session::interrupter`] call's would, and ending it is what
    /// lets the execution start. Code that catches both keeps the interpreter:
    /// call again, or end the session. How it ended reaches the model with the
    /// next call's result. A session with no primary agent holds none.
    pub fn stop_held(&self) -> Option<String> {
        self.agent.as_ref().and_then(Agent::stop_held)
    }

    /// Close the session to new work, at once: from now on [`Session::round`]
    /// returns [`SessionError::Closed`], and every submission is refused. A
    /// round already running runs on until its model yields, each submission
    /// it makes refused with the reason as its result, so the model can say
    /// why its code did not run. What is already running is left to finish,
    /// or to [`Session::shutdown`] to stop.
    ///
    /// Not a request the agent can see or refuse, and it waits on nothing.
    pub fn close_admission(&self) {
        self.lifecycle.close(ClosedBy::Owner);
    }

    /// What closes the session's admission from another task while a round
    /// runs, as [`Session::interrupter`] interrupts one.
    pub fn closer(&self) -> Closer {
        Closer(Arc::clone(&self.lifecycle))
    }

    /// What lists the `runtime.wait`s the session's agents' code is suspended
    /// in -- the primary's and each child's, what each waits on and since
    /// when -- from another task while [`Session::round`] runs. It is read
    /// from what the interpreter has said, so it never waits on the
    /// interpreter, and it lists no wait until it has lasted a second.
    pub fn waits(&self) -> Waits {
        self.interpreter.waits()
    }

    /// Bind the live object `brief` describes, which the program on the host
    /// that owns the session holds and serves, in every kernel: in each one's
    /// `outrig.bindings`, and as a global where its name is free. Returns once
    /// every kernel has it; a child made later is oriented with it, and each
    /// made before is told of it in its next result. Refused once admission
    /// has closed, in a session that takes no live object, and for a name the
    /// session binds already: a binding's, a service's -- an MCP service's
    /// among them, whether or not it started -- or a live object's.
    ///
    /// The name is admitted and sent to the interpreter at the call, in the
    /// order calls come; only the wait for every kernel is the returned
    /// future's. A cut that holds the interpreter holds that wait, so a
    /// caller that must go on serving the cut -- the owner's command loop,
    /// which carries its storage replies -- awaits it apart.
    pub(crate) fn inject(
        &self,
        brief: Brief,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
        let _admission = self.lifecycle.cut_admission();
        let admitted = self.admit_live(brief);
        async move { admitted?.await }
    }

    /// [`Session::inject`]'s admission and send: what waits for the bind.
    fn admit_live(
        &self,
        brief: Brief,
    ) -> Result<impl std::future::Future<Output = Result<(), String>> + Send + 'static, String>
    {
        if let Some(by) = self.lifecycle.closed() {
            return Err(Closed::from(by).to_string());
        }
        let name = &brief.name;
        let bound = self
            .bindings
            .briefs()
            .iter()
            .any(|bound| bound.name == *name)
            || self
                .services
                .briefs()
                .iter()
                .any(|served| served.name == *name)
            || self
                .mcp
                .outcomes()
                .iter()
                .any(|(service, _)| service == name)
            || self.bindings.live().is_some_and(|live| live.holds(name));
        if bound {
            return Err(format!("the session already binds {name:?}"));
        }
        let Some(live) = self.bindings.live() else {
            return Err("this session takes no live object: this build carries no RPyC".into());
        };
        live.add(&brief.name);
        self.lifecycle.events().emit(Payload::BindingInjected {
            binding: brief.name.clone(),
            type_name: brief.type_name.clone(),
        });
        self.children.inject(brief.clone());
        Ok(self.interpreter.bind(bindings_message(&[brief], [])))
    }

    /// What carries hosted calls to the live objects of the program on the
    /// host that owns the session, when it may inject any.
    pub(crate) fn live(&self) -> Option<Relay> {
        self.bindings.live().cloned()
    }

    /// Construct, in a kernel of its own, the root `spec` describes: an
    /// instance of a class the session's application code holds
    /// ([`SessionBuilder::application`]), constructed with `spec`'s arguments
    /// -- data, and the session's facilities by their bound names -- whose
    /// `__init__`, `__outrig_attach__` and attachment run in that kernel, where
    /// the instance is `self`. Returns once the kernel has answered, before the
    /// root's orienting round: [`RootHandle::ready`] says how the launch went,
    /// a failure included -- a class that does not import, an argument that
    /// does not decode, a constructor that raises, an unknown model,
    /// `children-max`, the session's close. A root whose construction failed
    /// called no model, and its kernel has ended.
    ///
    /// The root is a child of the session's owner, at depth 1, counted by
    /// `children-max` and `requests-max` as any child. Its rounds open through
    /// its own runner, on its orienting round and on each request; the owner
    /// never drives one, and [`Session::round`] stays
    /// [`SessionError::NoPrimary`]. A class with no request channel is
    /// constructed too: its work reaches it some other way, such as a
    /// facility it was given.
    ///
    /// On resume, the first successfully constructed root receives the checkpoint history and
    /// reset notice. A rejected model or constructor leaves those pending for another explicit
    /// attempt. Dropping that construction before its answer closes session admission: its
    /// first round may already have run, so a second root cannot safely claim the continuation.
    /// Associations supplied after session start are refreshed before that root's notice.
    /// Saving or sleeping refuses until this required root is constructed successfully;
    /// its pending checkpoint history must not be replaced by an empty checkpoint.
    ///
    /// [`SessionError::Primary`] for a session with a primary agent, whose
    /// owner is the user at its `user` channel.
    pub async fn construct(&self, mut spec: ConstructSpec) -> Result<RootHandle, SessionError> {
        if self.agent.is_some() {
            return Err(SessionError::Primary);
        }
        let _resume_gate = self.resume_root_gate().await;
        let notice = self.prepare_resumed_root(&mut spec, true)?;
        let mut construction = self.resuming_construction(notice.as_deref());
        let owner = self
            .owner
            .get_or_init(|| Owner::attach(self.children.clone()));
        let root = owner.construct(&spec, notice.as_deref()).await;
        self.resumed_root_answered(&mut construction, root.id().is_some());
        Ok(root)
    }

    /// Python-owner root spawns share the same resume boundary as Rust ConstructSpec roots.
    /// The existing owner stream carries the spawn answer; never attach a competing reader.
    pub(crate) async fn owner_agent_line(&self, mut line: serde_json::Value) {
        if line["t"] != "agent.spawn" {
            self.children.owner_line(line);
            return;
        }
        let _resume_gate = self.resume_root_gate().await;
        // Normal owner protocol traffic keeps its established spawn/task handling.
        if self
            .pending_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            self.children.owner_line(line);
            return;
        }
        let mut policy = ConstructSpec::new("", line["model"].as_str().unwrap_or_default());
        if !line["history"].is_null() {
            match Conversation::from_json(line["history"].clone()) {
                Ok(history) => policy.history = Some(history),
                Err(error) => {
                    self.children
                        .refuse_owner_spawn(&line, "other", error.to_string());
                    return;
                }
            }
        }
        policy.model_request_limit =
            crate::agent::request_limit::count_of(&line["model_requests"]["limit"]);
        policy.model_request_warnings =
            line["model_requests"]["warnings"]
                .as_array()
                .map(|warnings| {
                    warnings
                        .iter()
                        .filter_map(crate::agent::request_limit::count_of)
                        .collect()
                });
        let notice = match self.prepare_resumed_root(&mut policy, line["construct"].is_object()) {
            Ok(notice) => notice,
            Err(error) => {
                self.children
                    .refuse_owner_spawn(&line, "other", error.to_string());
                return;
            }
        };
        line["history"] =
            serde_json::to_value(&policy.history).expect("conversation encodes as JSON");
        line["resume_notice"] = serde_json::json!(notice);
        let mut construction = self.resuming_construction(notice.as_deref());
        let closing = self.lifecycle.closing();
        let request = line.clone();
        tokio::select! {
            launched = self.children.owner_spawn(line) => {
                self.resumed_root_answered(&mut construction, launched);
            }
            () = closing.cancelled() => {
                // The owner actor drains these tasks before resource shutdown. A stalled
                // constructor must not hold that drain, nor leave its protocol call unanswered.
                self.children.refuse_owner_spawn(&request, "closed",
                    "the session closed during resumed root construction".into());
            }
        }
    }

    /// A checkpoint must not omit required root history, whether it is still pending or
    /// its last live owner root was released without a replacement. Check before preparation
    /// and again with the final cut-admission fence. The pending latch clears only after
    /// launch registered the root and its history; ordinary roster/history fencing then
    /// protects that handoff. A replacement restores cut eligibility, not a lost old result.
    pub(crate) fn pending_resume_cut_blocker(&self) -> Option<String> {
        if self
            .pending_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Some("required resumed root is still pending; construct it successfully before saving or sleeping".into());
        }
        if self.resume_context.is_some()
            && self.agent.is_none()
            && !self
                .roster()
                .agents
                .iter()
                .any(|row| matches!(row.kind, super::roster::AgentKind::Root { .. }))
        {
            return Some("required resumed root was released; construct a replacement before saving or sleeping".into());
        }
        None
    }

    async fn resume_root_gate(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let pending = self
            .pending_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if pending {
            Some(self.resume_construct_gate.lock().await)
        } else {
            None
        }
    }

    fn prepare_resumed_root(
        &self,
        spec: &mut ConstructSpec,
        constructed_in_kernel: bool,
    ) -> Result<Option<String>, SessionError> {
        let pending = {
            let pending = self
                .pending_resume
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let (Some((Some(saved), _)), Some(supplied)) =
                (pending.as_ref(), spec.history.as_ref())
                && saved != supplied
            {
                return Err(SessionError::Start(Failure(AgentError::from(
                    crate::error::OutrigError::Configuration(
                        "a resumed root cannot replace its checkpoint history with another conversation".into(),
                    ),
                ))));
            }
            pending.clone()
        };
        let notice = pending.map(|(history, mut notice)| {
            if let Some(context) = &self.resume_context {
                let refreshed = context.outcome(&self.resume_obligations(), None);
                notice = refreshed.notice.clone();
                *self.resumed.lock().unwrap_or_else(|e| e.into_inner()) = Some(refreshed);
            }
            // A builder may already have attached the same history through ConstructSpec.
            if spec.history.is_none() {
                spec.history = history;
            }
            if let Ok((metadata, fallback)) = self
                .children
                .resumed_root_metadata(spec, constructed_in_kernel)
            {
                // Replace provisional saved-policy lines with the actual late-root policy.
                notice = notice
                    .lines()
                    .filter(|line| {
                        !line.starts_with("Model requests:")
                            && !line.starts_with("Saved alias member ")
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                // The bounded package notice reserves room for metadata only knowable now.
                notice.push('\n');
                notice.push_str(&metadata);
                let mut resumed = self.resumed.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(outcome) = resumed.as_mut() {
                    outcome.notice = notice.clone();
                    outcome.alias_fallback = fallback;
                    self.lifecycle.events().emit(Payload::ContinuationResumed {
                        step_durations: self.restore_steps.clone(),
                        outcome: outcome.clone(),
                    });
                }
            }
            notice
        });
        Ok(notice)
    }

    fn resuming_construction(&self, notice: Option<&str>) -> Option<ResumeConstruction> {
        notice.map(|_| ResumeConstruction {
            lifecycle: Arc::clone(&self.lifecycle),
            answered: false,
        })
    }

    fn resumed_root_answered(&self, construction: &mut Option<ResumeConstruction>, launched: bool) {
        if let Some(construction) = construction {
            construction.answered = true;
            if launched {
                self.pending_resume
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
            }
            // A rejection leaves the checkpoint pending for the next explicit attempt.
        }
    }

    /// The root this session's owner constructed whose instance is `id`, while
    /// it is launched and not released.
    pub fn root(&self, id: AgentInstanceId) -> Option<RootHandle> {
        self.owner.get()?.root(id)
    }

    /// The session's agents at this moment: for each, its id, what it is, its name, what
    /// launched it and how deep, what it is doing, the latest state at rest it came to, its
    /// model, and the requests made of it that have not ended (see [`Roster`]).
    ///
    /// Read in one hold of the lock the session's record of its agents is changed under, so it
    /// lags any change by that one lock at most and never mixes two moments -- save each row's
    /// `member`, which the agent's own calls move outside that lock; it waits on
    /// nothing -- not the interpreter, not a kernel busy in code that never yields -- and no event
    /// subscription, or the lack of one, changes it. Taken once admission has closed, what it
    /// lists outstanding is in the [`ShutdownReport`]'s `requests`, each ended `closed` or, if the
    /// interpreter died first, `terminated`; the report, read last, is the last word.
    pub fn roster(&self) -> Roster {
        self.children.roster()
    }

    /// A cloneable reader of agent records, usable while a round borrows the session.
    pub fn reader(&self) -> SessionReader {
        SessionReader {
            children: self.children.clone(),
            interpreter: self.interpreter.downgrade(),
        }
    }

    /// Read every agent with lists, released agents included, from the host's record.
    /// Use [`Self::reader`] to read the same records while a round runs.
    /// Takes the roster's lock once, consults no event subscription, and awaits no kernel.
    /// Includes archived lists; item statuses are declarations, not observed lifecycle.
    pub fn plans(&self) -> Vec<super::PlanSnapshot> {
        self.children.plans()
    }

    /// Read one agent's host record, even after release. Unknown ids return None;
    /// a known agent with no lists returns an empty snapshot. No interpreter round trip.
    pub fn plan(&self, agent: &str) -> Option<super::PlanSnapshot> {
        self.children.plan(agent)
    }

    /// Read a stamped roster and the runtime's known calls, slots, channels, writers and loop
    /// tasks, within `options.deadline`. A kernel that does not answer is timed out, never
    /// guessed at; admission closing ends unread facts as unavailable. By default this is a
    /// passive read: no model call, turn, preparation or save. With `options.hook`, ask each
    /// agent's instance for application context on its loop. With `options.consult`, open one
    /// advisory model round on the primary, or each root if there is none; an unanswered round
    /// continues after the owner stops waiting, without changing the request-warning baseline.
    pub async fn assess(&self, options: AssessOptions) -> Assessment {
        let end = tokio::time::Instant::now() + options.deadline.min(Duration::from_secs(60));
        let close = self.lifecycle.closing();
        let roster = self.roster();
        let sequence = self.interpreter.events().tally().last;
        let at = std::time::SystemTime::now();
        let child_requests = self.children.request_positions();
        let hosted = self.bindings.open_calls();
        let live_objects = self.bindings.live_objects();
        let services = self.services.in_flight();
        let mcp = self.mcp.outcomes();
        let mcp_writers = self.mcp.writers();
        let bindings_group = if let Some(pid) = self.bindings.pid() {
            let probe = tokio::task::spawn_blocking(move || {
                std::fs::read_dir("/proc").map(|_| {
                    crate::python::supervisor::group_members(pid)
                        .into_iter()
                        .map(|member| member.to_string())
                        .collect::<Vec<_>>()
                })
            });
            match assessment::bounded(&close, end, probe).await {
                Ok(Ok(Ok(members))) => Fact::Present(Some(members)),
                Ok(Ok(Err(error))) => Fact::Unavailable {
                    why: error.to_string(),
                },
                Ok(Err(error)) => Fact::Unavailable {
                    why: error.to_string(),
                },
                Err(fact) => assessment::missing(fact),
            }
        } else {
            Fact::Present(None)
        };
        let slots = self
            .interpreter
            .occupied_slots()
            .into_iter()
            .map(|(agent, id)| (agent, id.public()))
            .collect();
        let loops = futures_util::future::join_all(roster.agents.iter().map(|row| async {
            let kernel = self.interpreter.for_agent(&row.id);
            let closing = self.lifecycle.closed().is_some();
            let tasks = async {
                if closing {
                    return (
                        Fact::Unavailable {
                            why: "the session is closing".into(),
                        },
                        None,
                    );
                }
                match assessment::bounded(&close, end, kernel.tasks()).await {
                    Ok(Ok(tasks)) => (Fact::Present(tasks.names), Some(tasks.more)),
                    Ok(Err(error)) => (
                        Fact::Unavailable {
                            why: error.to_string(),
                        },
                        None,
                    ),
                    Err(fact) => (assessment::missing(fact), None),
                }
            };
            let channels = async {
                if closing {
                    return Fact::Unavailable {
                        why: "the session is closing".into(),
                    };
                }
                match assessment::bounded(&close, end, kernel.pending()).await {
                    Ok(Ok(channels)) => Fact::Present(
                        channels
                            .into_iter()
                            .map(|(channel, counts)| ChannelCount {
                                channel,
                                delivered: counts.delivered,
                                unread: counts.pending,
                            })
                            .collect(),
                    ),
                    Ok(Err(error)) => Fact::Unavailable {
                        why: error.to_string(),
                    },
                    Err(fact) => assessment::missing(fact),
                }
            };
            let application = async {
                if !options.hook {
                    return (None, Some(false));
                }
                if closing {
                    return (
                        Some(Fact::Unavailable {
                            why: "the session is closing".into(),
                        }),
                        None,
                    );
                }
                match assessment::bounded(&close, end, kernel.assess()).await {
                    Ok(Ok(result)) => {
                        let fact = match result.error {
                            Some(why) => Fact::Unavailable { why },
                            None => Fact::Present(result.data),
                        };
                        (Some(fact), Some(result.ran))
                    }
                    Ok(Err(error)) => (
                        Some(Fact::Unavailable {
                            why: error.to_string(),
                        }),
                        None,
                    ),
                    Err(fact) => (Some(assessment::missing(fact)), None),
                }
            };
            let ((tasks, more), channels, (application, hook_ran)) =
                tokio::join!(tasks, channels, application);
            LoopTasks {
                agent: row.id.clone(),
                tasks,
                more,
                channels,
                application,
                hook_ran,
            }
        }))
        .await;
        let advice = if options.consult {
            let consult = |agent: String, reply: Result<String, String>| Advice {
                agent,
                text: match reply {
                    Ok(text) => Fact::Present(text),
                    Err(why) => Fact::Unavailable { why },
                },
            };
            if let Some(primary) = &self.agent {
                // The owned clone keeps a timed-out consultation round alive. Normal rounds
                // share its gate, history and ledger, so they cannot race its conversation.
                let result = if close.is_cancelled() {
                    Err("the session is closing".into())
                } else {
                    let agent = primary.consultation();
                    let running = tokio::spawn(async move {
                        agent
                            .consult(true)
                            .await
                            .map(|finished| finished.reply)
                            .map_err(|error| error.to_string())
                    });
                    match assessment::bounded(&close, end, running).await {
                        Ok(Ok(reply)) => reply,
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(Fact::Unavailable { why }) => Err(why),
                        Err(_) => {
                            Err("the model did not answer before the assessment deadline".into())
                        }
                    }
                };
                vec![consult(PRIMARY.into(), result)]
            } else {
                let roots = roster
                    .agents
                    .iter()
                    .filter(|row| matches!(row.kind, super::roster::AgentKind::Root { .. }));
                futures_util::future::join_all(roots.map(|root| async {
                    let result = if close.is_cancelled() {
                        Err("the session is closing".into())
                    } else {
                        match self.children.consult(&root.id) {
                            Some(receiver) => {
                                match assessment::bounded(&close, end, receiver).await {
                                    Ok(Ok(reply)) => reply.map(|reply| reply.reply),
                                    Ok(Err(_)) => {
                                        Err("the root was released before it answered".into())
                                    }
                                    Err(Fact::Unavailable { why }) => Err(why),
                                    Err(_) => Err(
                                        "the model did not answer before the assessment deadline"
                                            .into(),
                                    ),
                                }
                            }
                            None => Err("the root is no longer running".into()),
                        }
                    };
                    consult(root.id.clone(), result)
                }))
                .await
            }
        } else {
            Vec::new()
        };
        self.lifecycle.events().emit(Payload::ContinuationAssessed {
            sequence,
            consulted: options.consult && !advice.is_empty(),
            hook: loops.iter().any(|row| row.hook_ran == Some(true)),
        });
        Assessment {
            sequence,
            at,
            roster,
            child_requests,
            slots,
            hosted,
            live_objects,
            services,
            mcp,
            mcp_writers,
            bindings_group,
            loops,
            designation: Fact::Present(serde_json::json!(self.selections.snapshot())),
            last_restoration: (!self.restore_steps.is_empty())
                .then(|| self.restore_steps.values().sum()),
            last_save: match self
                .last_save
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                Some(saved) => Fact::Present(saved),
                None => Fact::Unavailable {
                    why: "no checkpoint has been committed".into(),
                },
            },
            cadence: match self
                .cadence_last
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                Some(value) => Fact::Present(value),
                None => Fact::Unavailable {
                    why: if self.cadence.is_some() {
                        "cadence has not attempted a save yet".into()
                    } else {
                        "cadence is disabled".into()
                    },
                },
            },
            advice,
        }
    }

    /// Read the session's explicit recovery selections. This never scans or captures files.
    pub fn designated(&self) -> super::Designation {
        self.selections.snapshot()
    }

    /// Ask the primary, or every root without a primary, to prepare selected recovery state.
    ///
    /// This does not save, pause or stop the session. By default a save asks again; an explicit
    /// `refresh: false` reuses only an unchanged selection with a completed review (including
    /// reviewed none). Proactive designation alone is not a review. Sleep always asks; the first
    /// save asks even if state was designated earlier. Failed refreshes revoke reuse eligibility.
    ///
    /// The deadline bounds this owner's wait, not a model round's life. On timeout or close the
    /// result is missing, never a claim that preparation finished. Queued/running rounds run on,
    /// keep their history and effects, and emit `continuation.designated` when they end. A later
    /// cut must independently prove quiescence and match the returned selection revision.
    /// Natural replies alone do not certify concurrent changes: `reviewed_at` stays unset if
    /// the latest revision was not observed by a participating foreground review execution.
    /// Concurrent preparations are serialized.
    pub async fn prepare(&self, options: super::PrepareOptions) -> Fact<super::Preparation> {
        use super::continuation::{self, PreparationKind};
        let close = self.lifecycle.closing();
        let end = tokio::time::Instant::now() + options.deadline.min(Duration::from_secs(60));
        if close.is_cancelled() {
            return Fact::Unavailable {
                why: "the session is closing".into(),
            };
        }
        let selections = self.selections.clone();
        let primary = self.agent.as_ref().map(Agent::consultation);
        let children = self.children.clone();
        let lifecycle = Arc::clone(&self.lifecycle);
        let running = tokio::spawn(async move {
            let _guard = selections.preparation.lock().await;
            let start = selections.begin_refusals();
            let previous = selections.snapshot();
            let refreshed = options.kind == PreparationKind::Sleep
                || options.refresh
                || previous.reviewed_at.is_none();
            let mut rounds = Vec::new();
            if lifecycle.closing().is_cancelled() {
                return super::Preparation {
                    designation: previous,
                    refusals: Vec::new(),
                    refusals_omitted: 0,
                    rounds: vec![Advice {
                        agent: PRIMARY.into(),
                        text: Fact::Unavailable {
                            why: "the session is closing".into(),
                        },
                    }],
                    refreshed: false,
                };
            }
            let mut review_window = None;
            if refreshed {
                let roots: Vec<_> = if primary.is_none() {
                    children
                        .roster()
                        .agents
                        .into_iter()
                        .filter(|row| matches!(row.kind, super::roster::AgentKind::Root { .. }))
                        .map(|root| root.id)
                        .collect()
                } else {
                    Vec::new()
                };
                let participants = if primary.is_some() {
                    vec![PRIMARY.to_string()]
                } else {
                    roots.clone()
                };
                let review = selections.begin_review(&participants);
                let opening = continuation::opening(options.kind, &review.initial);
                if let Some(primary) = primary {
                    let result = primary
                        .prepare_round(true, &opening, review.round(PRIMARY))
                        .await
                        .map(crate::agent::children::HostReply::from)
                        .map_err(|e| e.to_string())
                        .and_then(crate::agent::children::HostReply::reviewed);
                    rounds.push(Advice {
                        agent: PRIMARY.into(),
                        text: match result {
                            Ok(text) => Fact::Present(text),
                            Err(why) => Fact::Unavailable { why },
                        },
                    });
                } else {
                    // Queue every root before waiting for any of them.
                    let replies: Vec<_> = roots
                        .into_iter()
                        .map(|id| {
                            let reply =
                                children.prepare_round(&id, opening.clone(), review.round(&id));
                            (id, reply)
                        })
                        .collect();
                    for (agent, reply) in replies {
                        let text = match reply {
                            Some(reply) => match reply.await {
                                Ok(Ok(reply)) => match reply.reviewed() {
                                    Ok(text) => Fact::Present(text),
                                    Err(why) => Fact::Unavailable { why },
                                },
                                Ok(Err(why)) => Fact::Unavailable { why },
                                Err(_) => Fact::Unavailable {
                                    why: "the root was released before preparation ended".into(),
                                },
                            },
                            None => Fact::Unavailable {
                                why: "the root is no longer running".into(),
                            },
                        };
                        rounds.push(Advice { agent, text });
                    }
                }
                review_window = Some(review);
            }
            // A mutation after this atomic snapshot invalidates eligibility for the next
            // operation; it cannot be certified merely because the model replied naturally.
            let designation = match review_window {
                Some(review) => review.finish(
                    rounds
                        .iter()
                        .all(|round| matches!(round.text, Fact::Present(_))),
                ),
                None => previous,
            };
            let refusals = selections.finish_refusals(start);
            lifecycle.events().emit(Payload::ContinuationDesignated {
                operation: options.kind,
                paths: designation.paths.clone(),
                data: designation
                    .data
                    .iter()
                    .map(|datum| super::DesignatedDatumSummary {
                        name: datum.name.clone(),
                        r#type: datum.r#type.clone(),
                        agent: datum.agent.clone(),
                    })
                    .collect(),
                revision: designation.revision,
                at: designation.at,
                reviewed_at: designation.reviewed_at,
                refusals: refusals.entries.clone(),
                refusals_omitted: refusals.omitted,
                refreshed,
            });
            super::Preparation {
                designation,
                refusals: refusals.entries,
                refusals_omitted: refusals.omitted,
                rounds,
                refreshed,
            }
        });
        match assessment::bounded(&close, end, running).await {
            Ok(Ok(result)) => Fact::Present(result),
            Ok(Err(error)) => Fact::Unavailable {
                why: error.to_string(),
            },
            Err(fact) => assessment::missing(fact),
        }
    }

    /// Agent `agent`'s conversation -- the primary agent's, `primary`, or any
    /// child's, by the id its events and [`Session::roster`] name -- in the
    /// form of OutRig's own ([`history`](super::history)), for the owner to keep
    /// and attach to an agent of a later session: every turn under its id, the
    /// turns it promoted, what each of its model calls was sent, what its
    /// model requests used, and its count of them.
    ///
    /// Taken where nothing of the agent runs: refused with
    /// [`SessionError::Busy`], naming what runs, while a round of its is open
    /// or an execution of its holds its interpreter. Another agent may run.
    /// Each turn is read as the agent's store holds it, under the lock it
    /// commits under, never from `runtime.history`, which holds less, nor from
    /// events. Released agents remain exportable as historical records once their kernels
    /// have ended. [`SessionError::NoAgent`] names an id the session never held.
    pub fn export_history(&self, agent: &str) -> Result<Conversation, SessionError> {
        self.export_history_at_cut(agent, false)
    }

    pub(crate) fn export_history_at_cut(
        &self,
        agent: &str,
        held_sleep: bool,
    ) -> Result<Conversation, SessionError> {
        // A consultation can outlive its owner's wait without occupying the Python slot.
        // Keep its conversation gate until the export finishes, not just until the busy check.
        let _primary_guard = if agent == PRIMARY {
            self.agent
                .as_ref()
                .map(|primary| {
                    primary.export_guard().ok_or_else(|| {
                        SessionError::Busy(
                            "the primary agent has a round open; export it between its rounds"
                                .into(),
                        )
                    })
                })
                .transpose()?
        } else {
            None
        };
        let Exportable {
            history,
            slot,
            record,
        } = self.children.exportable_at_cut(agent, held_sleep).map_err(
            |refused| match refused {
                NotExportable::NoAgent(why) => SessionError::NoAgent(why),
                NotExportable::Busy(why) => SessionError::Busy(why),
            },
        )?;
        let sequence = self.interpreter.events().tally().last;
        let mut conversation = history.export(&self.id);
        let attempts = slot.attempts();
        let earlier = conversation.usage.take();
        let earlier = earlier.as_ref();
        let used = [
            self.ledger.total(&attempts),
            earlier.and_then(|earlier| earlier.usage),
        ];
        conversation.usage = Some(UsageTotals {
            attempts: attempts.len() as u64 + earlier.map_or(0, |earlier| earlier.attempts),
            usage: used
                .iter()
                .any(Option::is_some)
                .then(|| used.into_iter().flatten().sum()),
            other: earlier
                .map(|earlier| earlier.other.clone())
                .unwrap_or_default(),
        });
        conversation.sequence = Some(sequence);
        conversation.agent = Some(record);
        conversation.continuation.model_requests = Some(slot.limit().read());
        // An agent on no sticky alias keeps whatever selection it was attached
        // with, unapplied.
        if let Some(selection) = slot.pin().read() {
            conversation.continuation.selection = Some(selection);
        }
        self.interpreter
            .events()
            .for_agent(agent)
            .emit(Payload::HistoryExported {
                turns: conversation.turns.len() as u64,
                sequence,
            });
        Ok(conversation)
    }

    /// The count of agent `agent`'s model requests, its limit and its warning
    /// thresholds -- the primary agent's, `primary`, or any child's, by the id
    /// its events and [`Session::roster`] name -- or `None` for an id the
    /// session does not hold. Read from the agent's own count, under the lock
    /// it changes under, never from events.
    pub fn model_requests(&self, agent: &str) -> Option<ModelRequests> {
        self.children.model_requests(agent)
    }

    /// Set agent `agent`'s count of model requests to zero, keeping its limit,
    /// or replacing it with `limit`. An agent at its limit goes on: a child
    /// opens its next round on what arrives, and the primary's next
    /// [`Session::round`] tells it what waits. Its model is told of the reset
    /// once, in the next result it reads or its next round's opening. What
    /// warrants a reset is the owner's to decide; OutRig resets on nothing.
    ///
    /// Refused, changing nothing, once admission has closed
    /// ([`SessionError::Closed`]), and for an id the session does not hold or
    /// an agent it released ([`SessionError::NoAgent`]). The count and the
    /// limit after.
    pub fn reset_model_requests(
        &self,
        agent: &str,
        limit: Option<NonZeroU32>,
    ) -> Result<ModelRequests, SessionError> {
        self.change_model_requests(agent, Change::Reset(limit))
    }

    /// Replace agent `agent`'s model-request limit with `limit`, keeping its
    /// count: as [`Session::reset_model_requests`] does, otherwise. A limit at
    /// or below the count leaves the agent at its limit.
    pub fn raise_model_request_limit(
        &self,
        agent: &str,
        limit: NonZeroU32,
    ) -> Result<ModelRequests, SessionError> {
        self.change_model_requests(agent, Change::Raise(limit))
    }

    fn change_model_requests(
        &self,
        agent: &str,
        change: Change,
    ) -> Result<ModelRequests, SessionError> {
        self.children
            .change_model_requests(agent, change)
            .map_err(|refused| match refused {
                NotChanged::Closed(by) => Closed::from(by).into(),
                other => SessionError::NoAgent(other.to_string()),
            })
    }

    /// The root [`SessionBuilder::construct`] constructed as the session
    /// started, or `None` when it asked for none.
    pub fn constructed(&self) -> Option<RootHandle> {
        self.constructed.clone()
    }

    /// Construct the root the builder asked for, as the session starts: a
    /// root that was not launched fails the start, saying why.
    pub(crate) async fn construct_at_start(
        &mut self,
        spec: ConstructSpec,
    ) -> Result<(), SessionError> {
        let class = spec.class().to_string();
        let root = self.construct(spec).await?;
        if root.agent().is_none() {
            let error = match root.ready().await {
                Err(error) => error,
                Ok(()) => RootError::Other("it was not launched".into()),
            };
            return Err(SessionError::Construct {
                class,
                error: Box::new(error),
            });
        }
        self.constructed = Some(root);
        Ok(())
    }

    /// The session's child agents, for a program on the host that owns it,
    /// whose agent class instances are root children: held through its
    /// shutdown, which a request may meet.
    pub(crate) fn children(&self) -> Children {
        self.children.clone()
    }

    /// Drive one round for newly arrived messages or outstanding inbound
    /// external requests: the model, told how many items wait -- never what
    /// they say -- and whatever Python it submits, then its reply.
    /// [`RoundOutcome::NothingNew`], without calling the model, when no
    /// unannounced message or open request needs a round.
    ///
    /// Inbound requests follow the runner's warning-then-cancel rule: a request
    /// taken and left unanswered earns a round naming it, and an unchanged
    /// set of open requests earns a warning round. On the next call, requests
    /// unchanged by that warning are host-cancelled, their ends heard before
    /// another round opens, and their backends notified. A reply in the warning
    /// round stands. Plain messages (including `user`) are never cancelled.
    /// Failed or dropped rounds do not advance the warning. Cancellation ends
    /// the request, not the agent's execution.
    ///
    /// The owner must keep calling until `NothingNew` to drive this rule; no
    /// background task opens rounds or enforces it while the owner is away.
    ///
    /// A message arriving while the round runs is announced in the next result
    /// the model reads, and ends a `runtime.wait` the round's code is in: that
    /// call returns, and the round goes on. One arriving after the last of them
    /// is left for the next call, which is why a caller asks again once a round
    /// ends.
    ///
    /// The reply is the model's own text: commentary, where a message the agent
    /// means the user to have is one it sends. A round cut short -- the
    /// tool-call cap, or a turn too large for the model's window -- keeps what
    /// it managed, and says why it stopped. A round whose final message held
    /// only reasoning carries the reasoning.
    ///
    /// Each model call is sent this round, any turn the agent's code promoted
    /// and has not demoted, and the conversation's first two rounds and the
    /// six before this one -- as much of that as fits the model's context
    /// window, after room for the reply. What does not fit goes in that order
    /// reversed: the window first, nearest the part already left out, then
    /// promotions, oldest first, then this round's earlier turns. The rest
    /// stays in the interpreter, where the agent's code reads all of it, and
    /// the opening line says how many turns were left out.
    ///
    /// The conversation belongs to the session rather than to the round, which
    /// commits each turn as it completes. An error leaves the conversation as
    /// it was if the round had run no Python. If it had, the completed tool
    /// calls and their results are kept, because what they did stands --
    /// nothing is rolled back. Either way the messages the round did not read
    /// are still waiting, and the next round announces them again.
    ///
    /// A round whose future is dropped before it returns keeps everything
    /// before it and its completed tool calls the same way. Python it was
    /// waiting on keeps running, and holds the interpreter until it ends;
    /// [`Session::stop_held`] stops it.
    ///
    /// A session with no primary agent runs no round, open or closed:
    /// [`SessionError::NoPrimary`].
    pub async fn round(&mut self) -> Result<RoundOutcome, SessionError> {
        let Some(agent) = &mut self.agent else {
            return Err(SessionError::NoPrimary);
        };
        if let Some(by) = self.lifecycle.closed() {
            return Err(Closed::from(by).into());
        }
        if self.lifecycle.paused() {
            return Err(SessionError::Paused);
        }
        let result = match agent.round().await {
            Ok(None) => Ok(RoundOutcome::NothingNew),
            Ok(Some((finished, tasks))) => Ok(RoundOutcome::Ended(RoundEnd {
                reply: finished.reply,
                stopped: finished.stopped,
                reasoning: finished.reasoning,
                still_running: StillRunning {
                    tasks: match tasks {
                        Some(tasks) => Tasks::Listed {
                            names: tasks.names,
                            more: tasks.more,
                        },
                        None => Tasks::CouldNotTell,
                    },
                },
            })),
            Err(AgentError::Paused) => Err(SessionError::Paused),
            Err(AgentError::Closed(closed)) => Err(closed.into()),
            Err(e) => Err(SessionError::Round(Failure(e))),
        };
        if matches!(result, Ok(RoundOutcome::Ended(_))) {
            self.cadence_rounds += 1;
            if let Some(cadence) = &self.cadence {
                let now = tokio::time::Instant::now();
                let due_round = cadence
                    .rounds
                    .is_some_and(|count| self.cadence_rounds.is_multiple_of(count.get()));
                let due_time = cadence
                    .interval
                    .is_some_and(|interval| now.duration_since(self.cadence_since) >= interval);
                if due_round || due_time {
                    let since = self.cadence_since;
                    self.cadence_since = now;
                    let options = super::SaveOptions {
                        preparation: None,
                        cadence: true,
                        ..Default::default()
                    };
                    let _outcome = self.save(options).await;
                    let mut last = self.cadence_last.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(last) = last.as_mut() {
                        last["delayed"] =
                            serde_json::json!(cadence.interval.is_some_and(|interval| {
                                tokio::time::Instant::now().duration_since(since) > interval
                            }));
                    }
                }
            }
        }
        result
    }

    /// Stop the session, and report what it found.
    ///
    /// Admission closes first, if the owner has not closed it. Executions
    /// already running are then left to finish until `deadline` has passed --
    /// [`DEFAULT_DRAIN`](super::DEFAULT_DRAIN) is a few seconds -- and one
    /// still running is interrupted and given a second to end of its own
    /// accord. A hosted call the bindings process was sent drains with them,
    /// until `deadline` and through that second. The process holding the
    /// bindings is then sent `SIGTERM` with its process group, and `SIGKILL`
    /// after a grace of five seconds, which ends every program a binding's
    /// library started; and then the container is stopped, which ends the
    /// interpreter and whatever an interrupt could not reach. Nothing waits on
    /// a subscriber.
    ///
    /// Returns a bounded time after `deadline`: typically a few seconds, while
    /// the container stops and the event log is finished; at worst the
    /// bindings' grace and the container engine's own time limits, about a
    /// minute.
    pub async fn shutdown(self, deadline: Duration) -> ShutdownReport {
        let mut open_work = self
            .cut_deadline_blockers()
            .into_iter()
            .skip(1)
            .collect::<Vec<_>>();
        if self
            .publications
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|job| !job.is_finished())
        {
            open_work.push("checkpoint publication in flight at close".into());
        }
        if self
            .sleep_unresolved
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            open_work.push("sleep publication unacknowledged at forced stop".into());
        }
        let Self {
            id: _,
            resumed: _,
            restore_steps: _,
            pending_resume: _,
            resume_construct_gate: _,
            resume_context: _,
            agent,
            interpreter,
            container,
            container_name: _,
            lifecycle,
            mut bindings,
            services,
            mcp,
            channels,
            application: _,
            ledger: _,
            children,
            owner: _,
            constructed: _,
            selections,
            storage: _,
            mount_captures: _,
            cadence: _,
            cadence_rounds: _,
            cadence_since: _,
            cadence_last: _,
            saves: _,
            staging: _,
            publish_slots: _,
            staged_slots: _,
            sleep_guard,
            sleep_unresolved: _,
            save_sequence: _,
            last_save: _,
            committed,
            publications,
            publication_receivers,
            close_publications,
            #[cfg(test)]
            fail_stop,
        } = self;
        lifecycle.close(ClosedBy::Owner);
        // A close a `Closer` won on another thread may still be telling its closers, the one
        // recording what was publishing among them; the close signal fires once all are told.
        // Not told within the drain's time, every publication not known committed is reported
        // instead, never the record as it stands.
        let told = tokio::time::timeout(deadline, lifecycle.closing().cancelled())
            .await
            .is_ok();
        let mut at_close = if told {
            close_publications
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        } else {
            publication_receivers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(_, handle)| {
                    !matches!(
                        *handle.receiver.borrow(),
                        Some(super::PublicationOutcome::Committed { .. })
                    )
                })
                .map(|(checkpoint, _)| checkpoint.clone())
                .collect()
        };
        at_close.sort_by(|a, b| {
            (&a.session, a.sequence, &a.digest).cmp(&(&b.session, b.sequence, &b.digest))
        });
        at_close.dedup();
        let pending_publications: Vec<_> = {
            let registry = publication_receivers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            at_close
                .iter()
                .filter_map(|checkpoint| registry.get(checkpoint).cloned())
                .collect()
        };
        if !at_close.is_empty()
            && !open_work
                .iter()
                .any(|work| work.contains("publication in flight"))
        {
            open_work.push("checkpoint publication in flight at close".into());
        }
        if let Some(mut held) = sleep_guard.into_inner() {
            let _ = held.release().await;
        }
        // No child makes another model call; their requests end as the
        // interpreter hears of the close.
        children.stop();
        // Each message uncertain at the close has its backend asked once, in
        // the drain, what became of it.
        channels.resolve_uncertain();
        let until = tokio::time::Instant::now() + deadline;
        let events = lifecycle.events();
        let pending = std::mem::take(&mut *publications.lock().unwrap_or_else(|e| e.into_inner()));
        for mut publication in pending {
            if tokio::time::timeout_at(until, &mut publication)
                .await
                .is_err()
            {
                publication.abort(); // The immutable staged package remains recoverable.
                let _ = publication.await;
            }
        }
        let publication_outcomes = futures_util::future::join_all(
            pending_publications
                .into_iter()
                .map(|mut handle| async move { handle.outcome().await }),
        )
        .await;
        let gate = interpreter.gate();
        {
            // What the drain waits for: the executions running at the close,
            // the hosted calls the bindings process was sent, the calls of the
            // session's services, and the sends and notices its channels'
            // backends have not answered.
            let (gate, hosted) = (&gate, &bindings);
            let drained = move || async move {
                gate.drained().await;
                hosted.drained().await;
            };
            let all = async {
                drained().await;
                services.drained().await;
                channels.drained().await;
            };
            if tokio::time::timeout_at(until, all).await.is_err() {
                // A service call is told first, so its reason is the close and
                // not the interrupt its caller is about to get; it has its
                // grace, and is then abandoned. A send its channel's backend
                // has not answered is given up on, `uncertain`.
                services.terminate();
                channels.terminate();
                // Interrupted first, which agent code can answer: a `finally`
                // runs, the execution ends `error` rather than `unknown`, and a
                // hosted call whose coroutine callback the interrupt wakes is
                // answered with it, so the call ends `raised`.
                interpreter.stop_live();
                let _ = tokio::join!(
                    tokio::time::timeout(TERMINATE_GRACE, drained()),
                    tokio::time::timeout(services.grace() + TERMINATE_GRACE, services.drained()),
                );
            }
        }
        // After the drain, so a hosted call still running had its time, and
        // before the container, as `lifecycle.md`'s terminating step orders
        // them.
        let binding_stop = bindings.stop(STOP_GRACE).await;
        let mut failed: Vec<String> = binding_stop
            .iter()
            .filter(|stop| !stop.group_empty)
            .map(|stop| {
                format!(
                    "the bindings process's group is not proven empty: {}",
                    stop.survivors.join(", ")
                )
            })
            .collect();
        // Nothing the engine owns runs these, so nothing it does can end them.
        failed.extend(bindings.seal_live());
        // After the drain, so no call of theirs is still running, and before
        // the container, whose interceptor their sidecars must leave first.
        failed.extend(mcp.close_until(until).await);
        let gone = interpreter.gone();
        interpreter.expect_exit();
        let before = failed.len();
        match container {
            Some(outrig) => {
                failed.extend(outrig.stop().await);
                // Recorded before the report, so the log says so too.
                let _ = tokio::time::timeout(EXIT_WAIT, gone).await;
            }
            // A host session: its interpreter is stopped once it is seen to
            // exit after its input closes.
            None => {
                interpreter.hang_up();
                if tokio::time::timeout(EXIT_WAIT, gone).await.is_err() {
                    failed.push(format!("the interpreter did not exit within {EXIT_WAIT:?}"));
                }
            }
        }
        #[cfg(test)]
        failed.extend(fail_stop);
        // A server in the session's container is stopped as that is.
        let mcp_services = mcp.closed(failed.len() == before).await;
        drop(mcp);
        // Last, once the interpreter has stopped too, so the calls it never
        // sent are in: nothing hosted is published after.
        let hosted = bindings.report();
        let service_calls = services.report();
        // After the report, which ends what was still in flight.
        let mcp_uncertain = services.uncertain();
        let channel_close = channels.report();
        let mut stopped = match failed.is_empty() {
            true => Stopped::Proven,
            false => Stopped::NotProven {
                reason: failed.join("; "),
            },
        };
        let executions: Vec<ExecutionOutcome> = gate
            .live_at_close()
            .into_iter()
            .map(|(id, end)| ExecutionOutcome {
                id: id.public(),
                status: end.unwrap_or(ExecutionStatus::Unknown),
            })
            .collect();
        let closed_by = gate.closed().unwrap_or(ClosedBy::Owner);
        let mut requests = children.report();
        // Suspension precedes close, including outbound requests that have no local child
        // registry entry. Keep the top-level terminal summary alongside channel acknowledgements.
        for channel in &channel_close {
            for request in &channel.requests {
                if request.end == crate::harness::event::RequestEnd::Suspended
                    && !requests.iter().any(|row| row.request == request.request)
                {
                    requests.push(crate::harness::RequestOutcome {
                        request: request.request,
                        child: if request.direction == crate::harness::Direction::Outbound {
                            "backend".into()
                        } else {
                            channel
                                .holder
                                .clone()
                                .unwrap_or_else(|| "unattached".into())
                        },
                        channel: Some(channel.channel.clone()),
                        outcome: request.end,
                    });
                }
            }
        }
        requests.sort_by_key(|row| row.request.get());
        let committed_state = committed.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut verification_unproven = false;
        let changed = if let Some(state) = committed_state.as_ref() {
            let selected = selections.snapshot();
            let mut unverified = Vec::new();
            if state.files.is_empty() {
                let changed = changed_paths(
                    &selections,
                    state,
                    &selected,
                    &std::sync::atomic::AtomicBool::new(false),
                    until.into_std(),
                    &mut unverified,
                );
                (changed, unverified)
            } else if tokio::time::Instant::now() >= until {
                (Vec::new(), unverified_paths(state, &selected))
            } else {
                let fallback = unverified_paths(state, &selected);
                let worker_state = state.clone();
                let worker_selections = selections.clone();
                let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let worker_stop = Arc::clone(&cancelled);
                let mut worker = tokio::task::spawn_blocking(move || {
                    let mut unverified = Vec::new();
                    let changed = changed_paths(
                        &worker_selections,
                        &worker_state,
                        &selected,
                        &worker_stop,
                        until.into_std(),
                        &mut unverified,
                    );
                    (changed, unverified)
                });
                match tokio::time::timeout_at(until, &mut worker).await {
                    Ok(Ok(paths)) => paths,
                    _ => {
                        cancelled.store(true, std::sync::atomic::Ordering::Release);
                        verification_unproven = !worker.is_finished();
                        worker.abort();
                        (Vec::new(), fallback)
                    }
                }
            }
        } else {
            (Vec::new(), Vec::new())
        };
        if verification_unproven {
            let reason = match &stopped {
                Stopped::Proven => "selected-state verification worker not proven stopped".into(),
                Stopped::NotProven { reason, .. } => {
                    format!("{reason}; selected-state verification worker not proven stopped")
                }
            };
            stopped = Stopped::NotProven { reason };
        }
        let continuation = committed_state.map(|state| {
            let mut turns_since = 0u64;
            let mut turns_unknown = Vec::new();
            for (id, history) in children.effect_histories() {
                match history.try_len() {
                    Some(count) => {
                        turns_since = turns_since.saturating_add(
                            count.saturating_sub(*state.turns.get(&id).unwrap_or(&0)) as u64,
                        );
                    }
                    None => turns_unknown.push(id),
                }
            }
            super::ContinuationReliance {
                checkpoint: state.checkpoint.clone(),
                turns_since,
                turns_unknown,
                changed_paths: changed.0,
                unverified_paths: changed.1,
                open_work,
            }
        });
        let plans = children.plan_summary();
        drop(children);
        if let Some(agent) = agent {
            drop(agent);
            events.emit(Payload::AgentStopped {});
        }
        events.emit(Payload::SessionReport {
            closed_by: closed_by.clone(),
            stopped: stopped.clone(),
            executions: executions.clone(),
            hosted: hosted.clone(),
            services: service_calls.clone(),
            bindings: binding_stop.clone(),
            requests: requests.clone(),
            plans: plans.clone(),
            channels: channel_close.clone(),
            mcp_services: mcp_services.clone(),
            mcp_uncertain: mcp_uncertain.clone(),
            continuation: continuation.clone().map(Box::new),
            publications: publication_outcomes.clone(),
            verdict: report::verdict(
                &stopped,
                &executions,
                &hosted,
                &service_calls,
                &channel_close,
                &mcp_uncertain,
                &publication_outcomes,
            ),
        });
        let log = events
            .close_after(Payload::SessionState {
                state: SessionState::Reported,
            })
            .await
            .err();
        let tally = events.tally();
        ShutdownReport {
            closed_by,
            stopped,
            executions,
            hosted,
            services: service_calls,
            bindings: binding_stop,
            requests,
            plans,
            channels: channel_close,
            mcp_services,
            mcp_uncertain,
            continuation,
            publications: publication_outcomes,
            events: EventDelivery {
                last_sequence: tally.last,
                missed: tally.missed,
                log,
            },
        }
    }

    /// The MCP services the session placed: how each one's start ended, and
    /// the control a cut quiesces them with. See
    /// [`SessionBuilder::mcp`](super::SessionBuilder::mcp).
    pub fn mcp(&self) -> &McpServices {
        &self.mcp
    }

    /// The session's interpreter, for a test.
    #[cfg(test)]
    pub(crate) fn interpreter(&self) -> &Interpreter {
        &self.interpreter
    }

    /// The session's services, for a test.
    #[cfg(test)]
    pub(crate) fn services(&self) -> &Services {
        &self.services
    }

    /// The session's primary agent, for a test of a session that has one.
    #[cfg(test)]
    pub(crate) fn primary(&self) -> &Agent {
        self.agent
            .as_ref()
            .expect("the session has a primary agent")
    }

    /// [`Session::primary`], to change.
    #[cfg(test)]
    pub(crate) fn primary_mut(&mut self) -> &mut Agent {
        self.agent
            .as_mut()
            .expect("the session has a primary agent")
    }

    /// The session's bindings, for a test.
    #[cfg(test)]
    pub(crate) fn bindings(&self) -> &Bindings {
        &self.bindings
    }

    /// The session's ledger, for a test.
    #[cfg(test)]
    pub(crate) fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// The session's container, for a test.
    #[cfg(all(test, feature = "e2e"))]
    pub(crate) fn outrig(&self) -> Option<&Outrig> {
        self.container.as_ref()
    }
}

/// What closes a session's admission from wherever its owner holds it, while
/// a round runs. Cheap to clone.
#[derive(Clone)]
pub struct Closer(Arc<Lifecycle>);

impl Closer {
    /// [`Session::close_admission`].
    pub fn close_admission(&self) {
        self.0.close(ClosedBy::Owner);
    }
}

/// How a round went.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoundOutcome {
    /// No unannounced message or open inbound request needed a round, so
    /// the model was not called. Requests unchanged after their warning may
    /// have been cancelled by this call.
    NothingNew,
    /// The round ran, and ended.
    Ended(RoundEnd),
}

/// How a round that ran ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RoundEnd {
    /// The model's closing text: commentary, where a message the agent means
    /// the user to have is one it sends.
    pub reply: String,
    /// Why a limit stopped the round, when one did: the tool-call cap, a turn
    /// too large for the model's window, the token budget, or the agent's
    /// model-request limit. `None` when the model yielded.
    pub stopped: Option<RoundStop>,
    /// The reasoning in the round's final message, when it held no text: a
    /// turn the model spent thinking, likely cut off at its output ceiling.
    pub reasoning: Option<String>,
    /// What the round's code left running.
    pub still_running: StillRunning,
}

/// What a round left running when it ended. A round ending is the model
/// yielding, not the work being done.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StillRunning {
    /// The tasks still running on the agent's event loop.
    pub tasks: Tasks,
}

impl StillRunning {
    /// Whether nothing is known to be running.
    pub fn is_empty(&self) -> bool {
        matches!(&self.tasks, Tasks::Listed { names, more: 0 } if names.is_empty())
    }
}

/// The tasks running on an agent's event loop -- those its code started with
/// `asyncio.create_task`, say -- by name. An unnamed task is `Task-N`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Tasks {
    /// The first of them, sorted, and how many more there are.
    #[non_exhaustive]
    Listed {
        /// Their names, sorted, at most the first 50.
        names: Vec<String>,
        /// How many there are past those named.
        more: usize,
    },
    /// The interpreter did not say: its event loop was not turning.
    CouldNotTell,
}

/// Read-only access to host agent records while a session round runs.
/// Reads await no interpreter and do not depend on event delivery.
#[derive(Clone)]
pub struct SessionReader {
    children: Children,
    interpreter: Interpreter,
}

/// Outstanding execution boundaries, read without waiting on an interpreter.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExecutionSnapshot {
    /// The last allocated execution id, including executions no longer running.
    /// Queued submission events at or below this id cannot replace this snapshot.
    pub through: u64,
    /// Each occupied kernel slot: its agent id and execution id.
    pub running: Vec<(String, super::event::ExecId)>,
}

impl SessionReader {
    /// Execution boundaries at this moment, with a watermark for ignoring stale events.
    /// Read this before [`Self::plans`] when recovering both after event loss, so
    /// the plans include writes from any executions already completed here.
    pub fn executions(&self) -> ExecutionSnapshot {
        let (through, running) = self.interpreter.execution_snapshot();
        ExecutionSnapshot {
            through,
            running: running
                .into_iter()
                .map(|(agent, id)| (agent, id.public()))
                .collect(),
        }
    }

    /// The live roster, as in [`Session::roster`].
    pub fn roster(&self) -> Roster {
        self.children.roster()
    }

    /// Every agent with lists, including released agents, as in [`Session::plans`].
    pub fn plans(&self) -> Vec<super::PlanSnapshot> {
        self.children.plans()
    }
}

#[cfg(test)]
mod reliance_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn registration_after_a_close_still_reports_the_unanswered_identity() {
        use crate::python::testing::within;
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .start_on_host(),
        )
        .await
        .unwrap();
        session.close_admission();
        let checkpoint = super::super::Checkpoint {
            session: "test".into(),
            sequence: 1,
            since: 0,
            digest: "digest".into(),
            resumed_from: None,
        };
        let (send, receiver) = tokio::sync::watch::channel(None);
        session.register_publication(
            checkpoint.clone(),
            super::super::PublicationHandle {
                receiver,
                checkpoint: checkpoint.clone(),
            },
        );
        drop(send);
        let report = within(session.shutdown(Duration::from_millis(50))).await;
        assert!(matches!(report.publications.as_slice(),
            [super::super::PublicationOutcome::Uncertain { checkpoint: id, .. }]
                if id == &checkpoint));
    }

    #[test]
    fn changed_designated_files_are_named_and_unchanged_ones_are_not() {
        let workspace = tempfile::tempdir().unwrap();
        let host = workspace.path().join("state");
        std::fs::write(&host, b"saved").unwrap();
        let container = PathBuf::from("/workspace/state");
        let selections = super::super::continuation::Selections::new(vec![(
            PathBuf::from("/workspace"),
            workspace.path().to_path_buf(),
        )]);
        let state = CommittedState {
            checkpoint: super::super::Checkpoint::for_package(
                "unused".into(),
                1,
                None,
                &serde_json::from_value(serde_json::json!({
                    "manifest": {"version": 1, "identity": "unused-1", "sequence": 1,
                        "designation": super::super::Designation::default(), "files": [],
                        "unsupported": [], "quiesced": [], "uncontrolled": [],
                        "obligations": {}, "dispositions": [], "uncertainty": []},
                    "histories": {}, "files": {}
                }))
                .unwrap(),
            ),
            turns: BTreeMap::new(),
            designation: super::super::Designation {
                paths: vec![super::super::DesignatedPath {
                    path: container.clone(),
                    host_path: host.clone(),
                    agent: "primary".into(),
                }],
                ..Default::default()
            },
            files: vec![super::super::CapturedFile {
                path: container.clone(),
                host_path: host.clone(),
                digest: blake3::hash(b"saved").to_hex().to_string(),
                size: 5,
                directory: false,
            }],
        };
        assert!(
            changed_paths(
                &selections,
                &state,
                &state.designation,
                &std::sync::atomic::AtomicBool::new(false),
                std::time::Instant::now() + Duration::from_secs(1),
                &mut Vec::new(),
            )
            .is_empty()
        );
        assert_eq!(
            changed_paths(
                &selections,
                &state,
                &super::super::Designation::default(),
                &std::sync::atomic::AtomicBool::new(false),
                std::time::Instant::now() + Duration::from_secs(1),
                &mut Vec::new(),
            ),
            [container.display().to_string()],
            "withdrawn designation must be reported"
        );
        let mut unverified = Vec::new();
        assert!(
            changed_paths(
                &selections,
                &state,
                &state.designation,
                &std::sync::atomic::AtomicBool::new(false),
                std::time::Instant::now() - Duration::from_millis(1),
                &mut unverified
            )
            .is_empty()
        );
        assert_eq!(unverified, [container.display().to_string()]);
        std::fs::write(&host, b"changed").unwrap();
        assert_eq!(
            changed_paths(
                &selections,
                &state,
                &state.designation,
                &std::sync::atomic::AtomicBool::new(false),
                std::time::Instant::now() + Duration::from_secs(1),
                &mut Vec::new(),
            ),
            [container.display().to_string()]
        );
        std::fs::OpenOptions::new()
            .write(true)
            .open(&host)
            .unwrap()
            .set_len(1 << 33)
            .unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            changed_paths(
                &selections,
                &state,
                &state.designation,
                &std::sync::atomic::AtomicBool::new(false),
                std::time::Instant::now() + Duration::from_secs(1),
                &mut Vec::new(),
            ),
            [container.display().to_string()]
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "size mismatch must not scan a huge sparse file"
        );
        std::fs::remove_file(&host).unwrap();
        assert_eq!(
            changed_paths(
                &selections,
                &state,
                &state.designation,
                &std::sync::atomic::AtomicBool::new(false),
                std::time::Instant::now() + Duration::from_secs(1),
                &mut Vec::new(),
            ),
            [container.display().to_string()]
        );
    }
}

#[path = "save.rs"]
mod save;
pub use save::{PausedSession, SleepOutcome, SleepPreparation};
