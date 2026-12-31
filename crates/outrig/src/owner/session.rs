//! One session a host program asked for: started from its request, driven by its commands, and
//! ended -- by the program, or by the engine once the program is gone.
//!
//! The start is one future -- the program's paths checked, the image ensured, the session
//! started -- raced against its interruption: the program gone, or a shutdown it sent before the
//! start answered, which is an entry it gave up on. Interrupted, the start is dropped where it
//! stands. Each of its steps arms the cleanup for what it creates before it creates it -- the
//! container's removal by its attempt, buildah's, the network attachment's undo, the bindings'
//! group -- and the drop hands that cleanup over to `supervise`, which this waits on until it has
//! run: nothing the start made is left when the session's task ends, or the engine says what may
//! be. A start that fails on its own runs its failure path, and what that path hands over is
//! waited for the same way, before the program is told why.
//!
//! Once started, the session answers the program's commands in order, each after it is applied,
//! and pushes its events, from `starting` on; a start that did not finish pushes only their end.
//! A shutdown the program asked for still answers `admission.close` while it runs, and holds the
//! program's grace (`program.rs`) while it does, as does the cleanup of an entry it gave up on.
//!
//! The program is also the parent of its agent class instances' children, root children of the
//! session: its lines about them go to the session's children, in order, through its shutdown,
//! and what they tell it is pushed to it in order, all of it before the shutdown's answer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

use super::connection::Out;
use super::{LeftOpen, SessionEnd};
use crate::agent::children::Children;
use crate::config::{
    Config, EnvValue, EventsMode, MCP_CALL_TIMEOUT_SECS_CEILING, McpTrust, MountAccess,
    MountConfig, SidecarWorkspaceAccess, Workspace, validate_session_paths,
};
use crate::events::Record;
use crate::harness::bindings::Brief;
use crate::harness::event::{Received, Subscription};
use crate::harness::mcp::check_connect_budget;
use crate::harness::{
    ApplicationSpec, AssessOptions, Closer, ContainerSpec, DEFAULT_DRAIN, McpPlacement, McpPolicy,
    McpServiceSpec, Session, SessionBuilder, SessionError, ShutdownReport, Stopped, TrustAnchor,
    container_spec,
};
use crate::image;
use crate::supervise::{Owed, Tracked};
use crate::{MountSpec, SidecarServerSpec, SidecarSpec};

/// How long the engine waits for what an interrupted or failed start handed over to be
/// cleaned up: past the reaper's own bound on a wedged cleanup and its retries.
const SETTLE: Duration = Duration::from_secs(90);
/// How many session ids are tried before the session root is taken to be unusable: an id
/// another session took first is minted again.
const ID_ATTEMPTS: usize = 16;
/// What the program is told of a start the engine stopped part way.
const INTERRUPTED: &str = "the session's start was interrupted";

/// What every session a program asks for is started from.
pub(crate) struct Context {
    pub(crate) config: Config,
    pub(crate) skill_sources: Vec<(String, Arc<dyn crate::harness::SkillSource>)>,
    pub(crate) repo_root: PathBuf,
    /// How many shutdowns the program asked for are running; its grace waits while any is.
    pub(crate) shutdowns: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(crate) testing: super::tests::Sessions,
}

/// A program's `session.start`.
pub(crate) struct Request {
    /// The program's number for the session.
    pub(crate) handle: u64,
    pub(crate) task: Option<String>,
    pub(crate) audience: crate::harness::event::Audience,
    /// The request's id, which its answer carries.
    pub(crate) reply: Value,
    pub(crate) mounts: Vec<MountRequest>,
    /// The interpreter's working directory, in one of the mounts; the image's when `None`.
    pub(crate) cwd: Option<PathBuf>,
    /// The application code the program's agent classes are in, when it gave any.
    pub(crate) application: Option<ApplicationRequest>,
    /// The live objects the program injected before entry, installed at the start.
    pub(crate) live: Vec<Live>,
    /// The MCP servers the program declared, placed as services.
    pub(crate) mcp: Vec<McpRequest>,
    /// How they start, when the program said.
    pub(crate) mcp_policy: Option<McpPolicyRequest>,
    /// The program's identity headers, for the URL services it declares.
    pub(crate) mcp_identity: BTreeMap<String, String>,
    pub(crate) storage: bool,
    pub(crate) mount_captures: Vec<super::capture::Registration>,
    pub(crate) resume: Option<ResumeRequest>,
}

/// A fresh session's source and the owner's authoritative newer records.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResumeRequest {
    pub(crate) source: crate::harness::ResumeSource,
    #[serde(default)]
    pub(crate) reconciliation: crate::harness::Reconciliation,
}

/// An MCP server a program declares: its bound name, where it runs, and what it is given. Each
/// `env` value is a literal or a `${VAR}` the engine resolves; no value reaches the program.
#[derive(Debug, Deserialize)]
#[serde(tag = "placement", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum McpRequest {
    /// Exec'd in the primary container.
    Command {
        name: String,
        command: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, EnvValue>,
        call_timeout_secs: Option<u64>,
        description: Option<String>,
    },
    /// In a sidecar of its own: exec'd as `command`, or the image's entrypoint given `args`.
    Sidecar {
        name: String,
        image: String,
        command: Option<Vec<String>>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, EnvValue>,
        #[serde(default)]
        workspace: SidecarWorkspaceAccess,
        #[serde(default)]
        mounts: Vec<MountRequest>,
        call_timeout_secs: Option<u64>,
        description: Option<String>,
    },
    /// The image's entrypoint, in a sidecar that sees the primary's filesystem.
    PrimaryView {
        name: String,
        image: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, EnvValue>,
        call_timeout_secs: Option<u64>,
        description: Option<String>,
    },
    /// Dialed at `url`, over streamable HTTP.
    Url {
        name: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, EnvValue>,
        trust_anchor: Option<TrustAnchorRequest>,
        #[serde(default)]
        trust: McpTrust,
        #[serde(default = "taken")]
        allow_stateless: bool,
        call_timeout_secs: Option<u64>,
        description: Option<String>,
    },
}

/// A URL server's trust anchor, as a program sends it: a path on the host, or the PEM.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TrustAnchorRequest {
    Path(PathBuf),
    Pem(String),
}

/// What an unset `allow_stateless` is: a server that issues no session is taken.
fn taken() -> bool {
    true
}

impl McpRequest {
    /// Its name, and the declaration the builder takes, in a session working
    /// in `cwd` with the mounts `session`; or why it cannot be one.
    fn declaration(
        self,
        cwd: Option<&Path>,
        session: &[MountRequest],
    ) -> Result<(String, McpServiceSpec), String> {
        let (name, placement, call_timeout_secs, description) = match self {
            Self::Command {
                name,
                command,
                env,
                call_timeout_secs,
                description,
            } => (
                name,
                McpPlacement::Command { command, env },
                call_timeout_secs,
                description,
            ),
            Self::Sidecar {
                name,
                image,
                command,
                args,
                env,
                workspace,
                mounts,
                call_timeout_secs,
                description,
            } => {
                let server = match command {
                    Some(command) => SidecarServerSpec::exec(command),
                    None => SidecarServerSpec::entrypoint(args),
                };
                let mut sidecar = SidecarSpec::from_image(name.clone(), image)
                    .with_mounts(mounts.into_iter().map(|mount| {
                        MountSpec::new(mount.host_path.clone(), mount.host_path, mount.access)
                    }))
                    .with_server_spec(name.clone(), server.with_env(env));
                if let Some(access) = workspace.mount_access() {
                    sidecar = sidecar.with_mounts(working_directory(&name, access, cwd, session)?);
                }
                (
                    name,
                    McpPlacement::Sidecar(sidecar),
                    call_timeout_secs,
                    description,
                )
            }
            Self::PrimaryView {
                name,
                image,
                args,
                env,
                call_timeout_secs,
                description,
            } => (
                name,
                McpPlacement::PrimaryView { image, args, env },
                call_timeout_secs,
                description,
            ),
            Self::Url {
                name,
                url,
                headers,
                trust_anchor,
                trust,
                allow_stateless,
                call_timeout_secs,
                description,
            } => (
                name,
                McpPlacement::Url {
                    url,
                    headers,
                    trust_anchor: trust_anchor.map(|anchor| match anchor {
                        TrustAnchorRequest::Path(path) => TrustAnchor::Path(path),
                        TrustAnchorRequest::Pem(pem) => TrustAnchor::Pem(pem.into_bytes()),
                    }),
                    trust,
                    allow_stateless,
                },
                call_timeout_secs,
                description,
            ),
        };
        let spec = McpServiceSpec {
            placement,
            call_timeout_secs,
            description,
        };
        Ok((name, spec))
    }
}

/// The mounts a program's sidecar asking for `access` to the workspace gets:
/// a program's session has no workspace of its own, so its working directory
/// `cwd`, at its host path, as it is in the session's container -- never more
/// than the session's `mounts` grant there, or anywhere inside it.
fn working_directory(
    name: &str,
    access: MountAccess,
    cwd: Option<&Path>,
    mounts: &[MountRequest],
) -> Result<Vec<MountSpec>, String> {
    let Some(cwd) = cwd else {
        return Err(format!(
            "the MCP service `{name}` asks for the workspace, which in a program's session is its \
             working directory, and the session has no `cwd`"
        ));
    };
    let granted = mounts
        .iter()
        .filter(|mount| cwd.starts_with(&mount.host_path))
        .max_by_key(|mount| mount.host_path.components().count())
        .map(|mount| mount.access);
    match (granted, access) {
        (None, _) => Err(format!(
            "the MCP service `{name}` asks for the working directory {}, which none of the \
             session's mounts holds",
            cwd.display()
        )),
        (Some(MountAccess::ReadOnly), MountAccess::ReadWrite) => Err(format!(
            "the MCP service `{name}` asks for `rw` access to the working directory {}, which \
             the session mounts read-only",
            cwd.display()
        )),
        _ => {
            // A read-only mount inside it stays read-only, as it is in the
            // session's container: the directory's own grant does not reach
            // past it. Shallowest first, so each lands over its parent.
            let mut inside: Vec<&MountRequest> = mounts
                .iter()
                .filter(|mount| {
                    access == MountAccess::ReadWrite
                        && mount.access == MountAccess::ReadOnly
                        && mount.host_path.starts_with(cwd)
                        && mount.host_path != cwd
                })
                .collect();
            inside.sort_by_key(|mount| mount.host_path.components().count());
            Ok(std::iter::once(MountSpec::new(cwd, cwd, access))
                .chain(inside.into_iter().map(|mount| {
                    MountSpec::new(&mount.host_path, &mount.host_path, MountAccess::ReadOnly)
                }))
                .collect())
        }
    }
}

/// How a program's MCP services start: what it said, the defaults for the rest.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpPolicyRequest {
    connect_budget_secs: Option<f64>,
    reconnect_max: Option<u32>,
}

impl McpPolicyRequest {
    /// The policy, with `config`'s budget where the program gave none; or why
    /// the budget it gave cannot be one.
    fn policy(self, config: &Config) -> Result<McpPolicy, String> {
        let mut policy = McpPolicy::for_config(config);
        if let Some(secs) = self.connect_budget_secs {
            let budget = Duration::try_from_secs_f64(secs)
                .map_err(|e| e.to_string())
                .and_then(|budget| check_connect_budget(budget).map(|()| budget))
                .map_err(|_| {
                    format!(
                        "mcp_policy's connect_budget_secs is from 1 to \
                         {MCP_CALL_TIMEOUT_SECS_CEILING} seconds, not {secs}"
                    )
                })?;
            policy.connect_budget = budget;
        }
        if let Some(max) = self.reconnect_max {
            policy.reconnect_max = max;
        }
        Ok(policy)
    }
}

/// One mount a program asks for, which the container sees at its host path, read-only unless it
/// says otherwise.
#[derive(Debug, Deserialize)]
pub(crate) struct MountRequest {
    host_path: PathBuf,
    #[serde(default)]
    access: MountAccess,
}

/// The application code a program gives its session: a directory or a wheel on the host, what it
/// requires, and the modules imported as the session starts.
#[derive(Debug, Deserialize)]
pub(crate) struct ApplicationRequest {
    path: PathBuf,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    imports: Vec<String>,
}

impl ApplicationRequest {
    /// Whether `path` is a wheel: a file whose name ends `.whl`, as every wheel's does.
    fn is_wheel(&self) -> bool {
        self.path.is_file() && self.path.extension().is_some_and(|ext| ext == "whl")
    }

    /// What the session builder takes.
    fn spec(self) -> ApplicationSpec {
        let spec = if self.is_wheel() {
            ApplicationSpec::wheel(self.path)
        } else {
            ApplicationSpec::directory(self.path)
        };
        spec.requires(self.requires).imports(self.imports)
    }
}

/// A live object the program injects, which its own process serves: its binding's name, the
/// qualified name of its type, its class docstring's first line, and whether its calls take
/// turns.
#[derive(Debug, Deserialize)]
pub(crate) struct Live {
    name: String,
    #[serde(rename = "type")]
    type_name: String,
    doc: String,
    serialize: bool,
}

impl Live {
    /// What agents are told of it.
    fn brief(self) -> Brief {
        let doc = match self.doc.trim() {
            "" => ".".to_string(),
            doc => format!(": {doc}"),
        };
        Brief {
            description: format!("a `{}` the host program holds{doc}", self.type_name),
            name: self.name,
            type_name: self.type_name,
            serialize: self.serialize,
        }
    }
}

/// A program's request about a session it asked for.
pub(crate) enum Command {
    /// Settle an owner question.
    Question(Value),
    Close {
        reply: Value,
    },
    Shutdown {
        reply: Value,
        grace: Duration,
    },
    /// A line about its agent class instances, the session's root children: see
    /// [`Children::owner_line`].
    Agent(Value),
    /// A live object to bind in every kernel.
    Inject {
        reply: Value,
        live: Live,
    },
    /// Read the session's advisory facts, with a bounded optional application hook.
    Assess {
        reply: Value,
        options: AssessOptions,
    },
    Save {
        reply: Value,
        options: crate::harness::SaveOptions,
    },
    Sleep {
        reply: Value,
        options: crate::harness::SaveOptions,
    },
    ContinueSleep {
        reply: Value,
    },
    Publication {
        reply: Value,
        checkpoint: crate::harness::Checkpoint,
    },
    ReadPackage {
        reply: Value,
        identity: String,
    },
    Storage(Value),
    CancelSave {
        call: Value,
    },
    /// Export an agent's conversation: see [`Session::export_history`].
    Export {
        reply: Value,
        agent: String,
    },
    /// A line its serving module wrote about its live objects: see
    /// [`Relay::program_line`](crate::python::hosted::Relay::program_line).
    Live(Value),
}

/// Start the session `request` asks for and serve its commands until it has ended. What the
/// program did not see the end of is returned, for the engine to report.
pub(crate) async fn run(
    request: Request,
    mut commands: mpsc::UnboundedReceiver<Command>,
    context: Arc<Context>,
    out: Out,
) -> Option<LeftOpen> {
    let Request {
        handle,
        task,
        audience,
        reply,
        mounts,
        cwd,
        application,
        live: injected,
        mcp,
        mcp_policy,
        mcp_identity,
        storage: has_storage,
        mount_captures,
        resume,
    } = request;
    let prepared = prepare(
        &context,
        &mounts,
        cwd.as_deref(),
        application.as_ref(),
        &injected,
    )
    .and_then(|config| {
        let declared = mcp
            .into_iter()
            .map(|declared| declared.declaration(cwd.as_deref(), &mounts))
            .collect::<Result<Vec<_>, _>>()?;
        let policy = mcp_policy
            .map(|policy| policy.policy(&config))
            .transpose()?;
        let (id, logs) = session_dir(&config)?;
        Ok((config, declared, policy, id, logs))
    });
    let (config, declared, policy, id, logs) = match prepared {
        Ok(prepared) => prepared,
        Err(why) => {
            out.send(json!({"t": "events.end", "session": handle}))
                .await;
            out.refuse(reply, why).await;
            refuse_the_rest(commands, &out).await;
            return None;
        }
    };
    let requests_max = config.limits(None).requests_max;
    let configured: Vec<String> = config.bindings.keys().cloned().collect();

    let (question_backend, mut questions) = crate::harness::QuestionBackend::new();
    let mut builder = SessionBuilder::new(config.clone(), None, None)
        .question_backend(question_backend)
        .no_primary()
        .repo_root(&context.repo_root)
        .program(cwd);
    if let Some(task) = task {
        builder = builder.task(task);
    }
    for (name, source) in &context.skill_sources {
        builder = builder.shared_skill_source(name.clone(), Arc::clone(source));
    }
    if let Some(application) = application {
        builder = builder.application(application.spec());
    }
    if config.events.mode() == EventsMode::Record {
        builder = builder.record_events();
    }
    for (name, spec) in declared {
        builder = builder.mcp(name, spec);
    }
    if let Some(policy) = policy {
        builder = builder.mcp_policy(policy);
    }
    builder = builder.mcp_identity(mcp_identity);
    let storage = super::storage::Adapter::new(handle, out.clone());
    for registration in mount_captures {
        builder = builder.mount_capture(
            registration.mount,
            registration.guarantee,
            Arc::new(super::capture::Adapter(Arc::clone(&storage))),
        );
    }
    if has_storage {
        builder = builder.storage(storage.clone());
    }
    if let Some(resume) = resume {
        builder = builder.resume(resume.source, resume.reconciliation);
    }
    let events = builder.subscribe_as(audience);
    #[cfg(test)]
    let builder = context.testing.adjust(builder, handle, &id, &logs);

    let mut start = Tracked::new(start(
        Arc::clone(&context),
        builder,
        config,
        id.clone(),
        logs,
        injected,
    ));
    // How the start ended: with the session, or without it -- failed, saying why, or interrupted
    // by the program's shutdown, answered with its `reply`, or by the program's end.
    let mut closes = Vec::new();
    let began = loop {
        tokio::select! {
            started = &mut start => break started.map_err(|why| (why, None)),
            command = commands.recv() => match command {
                // A checkpoint source is read through the owner's freshly supplied adapter
                // while start is still pending. Its reply must reach that waiting read.
                Some(Command::Storage(line)) => storage.answer(line),
                Some(Command::Close { reply }) => closes.push(reply),
                Some(Command::Shutdown { reply, .. }) => {
                    break Err((INTERRUPTED.to_string(), Some(reply)));
                }
                Some(other) => refuse(other, &out).await,
                None => break Err((INTERRUPTED.to_string(), None)),
            },
            () = out.gone().cancelled() => break Err((INTERRUPTED.to_string(), None)),
        }
    };

    let session = match began {
        Ok(session) => {
            drop(start.owed());
            session
        }
        Err((why, asked)) => {
            // What the start made is stopped before the program is told. A shutdown the program
            // asks for meanwhile -- an entry it gave up on -- holds its grace while this waits,
            // as one of a session that runs does.
            let mut asked: Vec<Value> = asked.into_iter().collect();
            let mut held = (!asked.is_empty()).then(|| Asked::new(&context.shutdowns));
            #[cfg(test)]
            context.testing.settling(handle);
            let settling = settled(start.owed());
            tokio::pin!(settling);
            let stopped = loop {
                tokio::select! {
                    stopped = &mut settling => break stopped,
                    Some(command) = commands.recv() => match command {
                        Command::Storage(line) => storage.answer(line),
                        Command::Close { reply } => closes.push(reply),
                        Command::Shutdown { reply, .. } => {
                            held.get_or_insert_with(|| Asked::new(&context.shutdowns));
                            asked.push(reply);
                        }
                        other => refuse(other, &out).await,
                    },
                }
            };
            drop(held);
            let why = match &stopped {
                Stopped::NotProven { reason } => {
                    format!("{why}; and what its start had made is not proven stopped: {reason}")
                }
                Stopped::Proven => why,
            };
            out.send(json!({"t": "events.end", "session": handle}))
                .await;
            let mut told = out.refuse(reply, why).await;
            for asked in asked {
                let line = json!({"t": "session.shutdown", "id": asked, "stopped": stopped});
                told &= out.send(line).await;
            }
            refuse_all(closes, &out, "the session did not start").await;
            refuse_the_rest(commands, &out).await;
            // An end the program was told of is its own, unless what the start made is not
            // proven stopped.
            return (!told || matches!(stopped, Stopped::NotProven { .. })).then_some(LeftOpen {
                id,
                end: SessionEnd::NotStarted(stopped),
            });
        }
    };

    let session = Arc::new(session);
    let mut assessments = JoinSet::new();
    let mut saving = std::collections::HashMap::<String, crate::harness::SaveCancellation>::new();
    // Collection holds the session. Reply delivery does not: a blocked owner pipe must not
    // keep shutdown from taking the session and stopping its resources.
    let (assess_tx, mut assess_rx) = mpsc::unbounded_channel::<Value>();
    let assessment_delivery = {
        let out = out.clone();
        tokio::spawn(async move {
            while let Some(line) = assess_rx.recv().await {
                out.send(line).await;
            }
        })
    };
    let live = session.live();
    if let Some(relay) = &live {
        tokio::spawn(to_program(handle, relay.attach_program(), out.clone()));
    }
    // Where the program imports RPyC from to serve its live objects, and what it may not name one.
    let rpyc = crate::python::payload::rpyc_dir().await.ok();
    // How each MCP service's start ended, for `session.mcp`: each outcome, named.
    let mcp: Vec<Value> = session
        .mcp()
        .outcomes()
        .into_iter()
        .map(|(service, outcome)| {
            let mut row = serde_json::to_value(outcome).unwrap_or_else(|_| json!({}));
            row["service"] = json!(service);
            row
        })
        .collect();
    let session_line = json!({
        "id": id, "requests_max": requests_max, "bindings": configured, "rpyc": rpyc, "mcp": mcp,
        "resumed": session.resumed(),
        "producer": session.producer(),
    });
    out.send(json!({"t": "session.start", "id": reply, "session": session_line}))
        .await;
    // Its events, from `session.producer` on, once the program knows the session.
    let source = format!("/outrig/session/{id}");
    let pump = tokio::spawn(pump(handle, events, out.clone(), source));
    let children = session.children();
    let told = tokio::spawn(forward(handle, children.attach_owner(), out.clone()));
    #[cfg(test)]
    context.testing.started(handle, &session);
    let question_channel = session
        .channel(crate::harness::QUESTION_CHANNEL)
        .expect("built-in questions");
    let closer = session.closer();
    for reply in closes {
        close(&closer, reply, &out).await;
    }
    loop {
        tokio::select! {
            Some(result) = assessments.join_next(), if !assessments.is_empty() => {
                if let Err(error) = result { tracing::warn!("assessment task failed: {error}"); }
            }
            Some(notice) = questions.recv() => {
                use crate::harness::QuestionNotice;
                let line = match notice {
                    QuestionNotice::Asked(item) => json!({"t": "question.asked", "session": handle, "request": item.request, "asker": item.sender, "chain": item.chain, "body": item.body}),
                    QuestionNotice::Withdrawn(notice) => json!({"t": "question.closed", "session": handle, "request": notice.request}),
                    QuestionNotice::Settled(notice) => json!({"t": "question.closed", "session": handle, "request": notice.request}),
                };
                out.send(line).await;
            }
            command = commands.recv() => match command {
                Some(Command::Close { reply }) => close(&closer, reply, &out).await,
                Some(Command::Question(line)) => {
                    let channel = question_channel.clone();
                    let out = out.clone();
                    tokio::spawn(async move { answer_question(&channel, line, &out).await; });
                }
                Some(Command::Agent(line)) if line["t"] == "agent.spawn" && session.resumed().is_some() => {
                    // Resume may need to attach saved history and resolve the root's model.
                    // Keep serving storage, questions, and the owner's other commands meanwhile.
                    let session = Arc::clone(&session);
                    assessments.spawn(async move { session.owner_agent_line(line).await; });
                }
                Some(Command::Agent(line)) => children.owner_line(line),
                Some(Command::Inject { reply, live }) => {
                    // Admitted here, in the program's order. Its bind waits on the interpreter,
                    // which a save holds while this loop must carry that save's storage replies.
                    let bound = session.inject(live.brief());
                    let answers = assess_tx.clone();
                    assessments.spawn(async move {
                        let line = match bound.await {
                            Ok(()) => json!({"t": "inject", "id": reply}),
                            Err(why) => json!({"t": "error", "id": reply, "error": why}),
                        };
                        let _ = answers.send(line);
                    });
                }
                Some(Command::Live(line)) => {
                    if let Some(relay) = &live {
                        relay.program_line(line);
                    }
                }
                Some(Command::Storage(line)) => storage.answer(line),
                Some(Command::CancelSave { call }) => {
                    if let Some(token) = saving.remove(&call.to_string()) { token.cancel(); }
                }
                Some(Command::Save { reply, options }) => {
                    saving.retain(|_, token| !token.is_cancelled());
                    saving.insert(reply.to_string(), options.cancellation.clone());
                    let session = Arc::clone(&session);
                    let answers = assess_tx.clone();
                    assessments.spawn(async move {
                        let token = options.cancellation.clone();
                        let result = session.save(options).await;
                        token.cancel();
                        let _ = answers.send(json!({"t": "session.save", "id": reply,
                            "outcome": save_json(result)}));
                    });
                }
                Some(Command::Sleep { reply, options }) => {
                    saving.retain(|_, token| !token.is_cancelled());
                    saving.insert(reply.to_string(), options.cancellation.clone());
                    let session = Arc::clone(&session);
                    let answers = assess_tx.clone();
                    assessments.spawn(async move {
                        let token = options.cancellation.clone();
                        let outcome = session.prepare_sleep(options).await;
                        token.cancel();
                        let result = match outcome {
                            crate::harness::SleepPreparation::NotStaged { cut } => json!({
                                "state": "not_staged", "cut": save_json(cut),
                            }),
                            crate::harness::SleepPreparation::Paused { cut, publication } => json!({
                                "state": "paused", "cut": save_json(cut), "publication": publication,
                            }),
                            crate::harness::SleepPreparation::Committed { checkpoint, publication } => json!({
                                "state": "committed", "checkpoint": checkpoint,
                                "publication": publication,
                            }),
                        };
                        let _ = answers.send(json!({"t": "session.sleep", "id": reply, "outcome": result}));
                    });
                }
                Some(Command::ContinueSleep { reply }) => {
                    let session = Arc::clone(&session);
                    let answers = assess_tx.clone();
                    assessments.spawn(async move {
                        let failures = session.continue_sleep().await;
                        let _ = answers.send(json!({"t": "session.sleep.continue", "id": reply,
                            "failures": failures}));
                    });
                }
                Some(Command::Publication { reply, checkpoint }) => {
                    let session = Arc::clone(&session);
                    let answers = assess_tx.clone();
                    assessments.spawn(async move {
                        let line = match session.publication(&checkpoint).await {
                            Ok(outcome) => json!({"t": "session.publication", "id": reply, "outcome": outcome}),
                            Err(error) => json!({"t": "error", "id": reply, "error": error}),
                        };
                        let _ = answers.send(line);
                    });
                }
                Some(Command::ReadPackage { reply, identity }) => {
                    let session = Arc::clone(&session);
                    let answers = assess_tx.clone();
                    assessments.spawn(async move {
                        let result = session.read_package(&identity).await;
                        let line = match result {
                            Ok(package) => json!({"t": "storage.read", "id": reply, "package": package}),
                            Err(error) => json!({"t": "error", "id": reply, "error": error}),
                        };
                        let _ = answers.send(line);
                    });
                }
                Some(Command::Assess { reply, options }) => {
                    let session = Arc::clone(&session);
                    let answers = assess_tx.clone();
                    assessments.spawn(async move {
                        let assessment = session.assess(options).await;
                        let _ = answers.send(json!({"t": "session.assess", "id": reply,
                            "assessment": assessment.json()}));
                    });
                }
                Some(Command::Export { reply, agent }) => {
                    let line = match session.export_history(&agent) {
                        Ok(history) => json!({"t": "history.export", "id": reply, "history": history}),
                        Err(why) => {
                            let kind = match why {
                                SessionError::NoAgent(_) => "released",
                                SessionError::Busy(_) => "busy",
                                _ => "other",
                            };
                            json!({
                                "t": "history.export",
                                "id": reply,
                                "error": {"kind": kind, "message": why.to_string()},
                            })
                        }
                    };
                    out.send(line).await;
                }
                Some(Command::Shutdown { reply, grace }) => {
                    session.close_admission();
                    while assessments.join_next().await.is_some() {}
                    drop(assess_tx);
                    let session = Arc::try_unwrap(session)
                        .unwrap_or_else(|_| panic!("an assessment still holds the session"));
                    let shutdowns = &context.shutdowns;
                    let ongoing = (pump, children, told, assessment_delivery);
                    let ended =
                        shut_down(session, grace, reply, commands,
                            ShutdownIo { out: &out, storage: &storage }, ongoing, shutdowns).await;
                    return ended.map(|report| LeftOpen { id, end: SessionEnd::ShutDown(report) });
                }
                None => break,
            },
            () = out.gone().cancelled() => break,
        }
    }
    // The program is gone, and left the session open: its live objects went with it.
    session.close_admission();
    while assessments.join_next().await.is_some() {}
    drop(assess_tx);
    let session = Arc::try_unwrap(session)
        .unwrap_or_else(|_| panic!("an assessment still holds the session"));
    if let Some(relay) = &live {
        relay.program_gone();
    }
    let report = session.shutdown(DEFAULT_DRAIN).await;
    let _ = assessment_delivery.await;
    children.detach_owner().await;
    let _ = pump.await;
    Some(LeftOpen {
        id,
        end: SessionEnd::ShutDown(report),
    })
}

/// A shutdown the program asked for, counted while it runs.
struct Asked<'a>(&'a AtomicUsize);

impl<'a> Asked<'a> {
    fn new(shutdowns: &'a AtomicUsize) -> Self {
        shutdowns.fetch_add(1, Ordering::Relaxed);
        Self(shutdowns)
    }
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct ShutdownIo<'a> {
    out: &'a Out,
    storage: &'a super::storage::Adapter,
}

/// Shut `session` down for the program, with `grace` as the drain deadline, answering an
/// `admission.close` that arrives meanwhile, and then every shutdown asked for with the report;
/// the program's grace is held while the shutdown runs, counted in `shutdowns`. The report, when
/// the program was gone before it could be answered. `pumps` push its events, and what its
/// `children` tell the program, which goes on hearing them until the shutdown is done; and its
/// live objects' calls end as the program says, until it is gone.
async fn shut_down(
    session: Session,
    grace: Duration,
    reply: Value,
    mut commands: mpsc::UnboundedReceiver<Command>,
    io: ShutdownIo<'_>,
    (pump, children, told, assessment_delivery): (
        JoinHandle<()>,
        Children,
        JoinHandle<()>,
        JoinHandle<()>,
    ),
    shutdowns: &AtomicUsize,
) -> Option<ShutdownReport> {
    let ShutdownIo { out, storage } = io;
    let mut replies = vec![reply];
    let closer = session.closer();
    let live = session.live();
    let mut abandoned = false;
    let report = {
        let _asked = Asked::new(shutdowns);
        let stopping = session.shutdown(grace);
        tokio::pin!(stopping);
        loop {
            tokio::select! {
                report = &mut stopping => break report,
                Some(command) = commands.recv() => match command {
                    Command::Close { reply } => close(&closer, reply, out).await,
                    Command::Agent(line) => children.owner_line(line),
                    Command::Shutdown { reply, .. } => replies.push(reply),
                    Command::Storage(line) => storage.answer(line),
                    Command::Live(line) => {
                        if let Some(relay) = &live {
                            relay.program_line(line);
                        }
                    }
                    other => refuse(other, out).await,
                },
                // A program gone takes its calls with it.
                () = out.gone().cancelled(), if !abandoned => {
                    abandoned = true;
                    if let Some(relay) = &live {
                        relay.program_gone();
                    }
                }
            }
        }
    };
    // Everything the children told the program, and every event and the end of them, before the
    // answer.
    children.detach_owner().await;
    let _ = told.await;
    let _ = pump.await;
    // All queued assessment answers are framed before the final shutdown reply, but resource
    // teardown above never waited on the owner's pipe capacity.
    let _ = assessment_delivery.await;
    let answer = report_json(&report);
    let mut delivered = !out.gone().is_cancelled();
    for reply in replies {
        let line = json!({"t": "session.shutdown", "id": reply, "report": answer});
        delivered &= out.send(line).await;
    }
    commands.close();
    while let Some(command) = commands.recv().await {
        match command {
            // Admission is closed: the session is shut down.
            Command::Close { reply } => {
                out.send(json!({"t": "admission.close", "id": reply})).await;
            }
            Command::Shutdown { reply, .. } => {
                let line = json!({"t": "session.shutdown", "id": reply, "report": answer});
                out.send(line).await;
            }
            Command::Storage(line) => storage.answer(line),
            other => refuse(other, out).await,
        }
    }
    (!delivered).then_some(report)
}

/// Close the session's admission, and say so to `reply` once it is closed.
async fn close(closer: &Closer, reply: Value, out: &Out) {
    closer.close_admission();
    out.send(json!({"t": "admission.close", "id": reply})).await;
}

/// Answer each request in `replies` with `why`.
async fn refuse_all(replies: Vec<Value>, out: &Out, why: &str) {
    for reply in replies {
        out.refuse(reply, why).await;
    }
}

/// Answer every command still queued, and every one sent later, with why none will run.
async fn refuse_the_rest(mut commands: mpsc::UnboundedReceiver<Command>, out: &Out) {
    commands.close();
    while let Some(command) = commands.recv().await {
        refuse(command, out).await;
    }
}

fn save_json(result: crate::harness::SaveOutcome) -> Value {
    json!({
        "status": result.status, "identity": result.identity,
        "checkpoint": result.checkpoint, "staged": result.staged,
        // Whether the cut was handed to the adapter: one that staged and then failed to
        // release keeps `staged` and its checkpoint, and has no publication to await.
        "publishing": result.publication.is_some(),
        "blockers": result.blockers, "effects": result.effects,
        "preparation": result.preparation.map(|prepared| json!({
            "designation": prepared.designation, "rounds": prepared.rounds.iter().map(|round|
                json!({"agent": round.agent, "text": format!("{:?}", round.text)}))
                .collect::<Vec<_>>()
        })),
    })
}

/// Answer `command`, which the session is not running for, when it is a request: a line about
/// the program's agent class instances that carries an id, or any other but its serving
/// module's. A notice is not answered.
async fn refuse(command: Command, out: &Out) {
    let id = match command {
        Command::Agent(line) | Command::Question(line) => line["id"].clone(),
        Command::Close { reply }
        | Command::Shutdown { reply, .. }
        | Command::Inject { reply, .. }
        | Command::Export { reply, .. }
        | Command::Save { reply, .. }
        | Command::Sleep { reply, .. }
        | Command::ContinueSleep { reply }
        | Command::Publication { reply, .. }
        | Command::ReadPackage { reply, .. }
        | Command::Assess { reply, .. } => reply,
        Command::Live(_) | Command::Storage(_) | Command::CancelSave { .. } => Value::Null,
    };
    if !id.is_null() {
        out.refuse(id, "the session is not running").await;
    }
}

/// Write to the program, naming the session, what `lines` brings it for its live objects. Stops
/// once the program is gone.
async fn to_program(handle: u64, mut lines: mpsc::Receiver<Value>, out: Out) {
    while let Some(mut line) = lines.recv().await {
        line["session"] = json!(handle);
        if !out.send(line).await {
            return;
        }
    }
}

/// Push to the program, in order, what the session's children tell it of its agent class
/// instances and their requests, until they tell it nothing more. Stops once the program is gone.
async fn forward(handle: u64, mut told: mpsc::UnboundedReceiver<Value>, out: Out) {
    while let Some(mut line) = told.recv().await {
        line["session"] = json!(handle);
        if !out.send(line).await {
            return;
        }
    }
}

/// Wait for what a start handed over to be cleaned up, and say whether it is proven gone.
async fn settled(owed: Owed) -> Stopped {
    match owed.settled(SETTLE).await {
        Ok(()) => Stopped::Proven,
        Err(why) => Stopped::NotProven {
            reason: why.join("; "),
        },
    }
}

/// The configuration a session starts from: the engine's, with the program's mounts, each at its
/// host path, in place of the configured workspace and its mounts, which are the interactive
/// session's. Checked, so nothing starts on paths that cannot be mounted, in a working directory
/// that is none, from application code that is neither a directory nor a wheel, or with a live
/// object named as a configured binding.
fn prepare(
    context: &Context,
    mounts: &[MountRequest],
    cwd: Option<&Path>,
    application: Option<&ApplicationRequest>,
    live: &[Live],
) -> Result<Config, String> {
    let mut config = context.config.clone();
    config.workspace = Workspace::default();
    for mount in mounts {
        let host = &mount.host_path;
        config
            .workspace
            .mounts
            .push(MountConfig::new(host, host, mount.access));
    }
    validate_session_paths(&config, &context.repo_root, false).map_err(|e| e.to_string())?;
    if let Some(cwd) = cwd.filter(|cwd| !cwd.is_dir()) {
        return Err(format!(
            "the working directory {} is not a directory",
            cwd.display()
        ));
    }
    if let Some(application) = application.filter(|app| !app.path.is_dir() && !app.is_wheel()) {
        let path = application.path.display();
        return Err(if application.path.exists() {
            format!(
                "the application {path} is neither a directory nor a wheel, a file whose name \
                 ends .whl"
            )
        } else {
            format!("the application {path} does not exist")
        });
    }
    if let Some(live) = live
        .iter()
        .find(|live| config.bindings.contains_key(&live.name))
    {
        return Err(format!(
            "the live object `{}` is named as a binding the configuration declares",
            live.name
        ));
    }
    Ok(config)
}

/// A new session's id and its `logs` directory, `<session-root>/<id>/logs`, the session's
/// directory created by this call alone: an id another session took first is minted again.
fn session_dir(config: &Config) -> Result<(String, PathBuf), String> {
    use std::os::unix::fs::DirBuilderExt as _;

    let root = match &config.session_root {
        Some(root) => root.clone(),
        None => crate::fallback_session_root().map_err(|e| e.to_string())?,
    };
    std::fs::create_dir_all(&root)
        .map_err(|e| format!("cannot create the session root {}: {e}", root.display()))?;
    for _ in 0..ID_ATTEMPTS {
        let id = crate::container::mint_session_id();
        let dir = root.join(&id);
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                let logs = dir.join("logs");
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&logs)
                    .map_err(|e| format!("cannot create {}: {e}", logs.display()))?;
                return Ok((id, logs));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create {}: {e}", dir.display())),
        }
    }
    Err(format!(
        "no session id was free under {} in {ID_ATTEMPTS} tries",
        root.display()
    ))
}

/// Start the session `builder` describes, with each live object the program injected before entry
/// bound: one that cannot be fails the start, what it made stopped.
async fn start(
    context: Arc<Context>,
    builder: SessionBuilder,
    config: Config,
    id: String,
    logs: PathBuf,
    injected: Vec<Live>,
) -> Result<Session, String> {
    let session = begin(context, builder, config, id, logs).await?;
    for live in injected {
        if let Err(why) = session.inject(live.brief()).await {
            let why = format!("a live object injected before entry is not bound: {why}");
            return Err(match session.shutdown(DEFAULT_DRAIN).await.stopped {
                Stopped::Proven => why,
                Stopped::NotProven { reason } => {
                    format!("{why}; and the session is not proven stopped: {reason}")
                }
            });
        }
    }
    Ok(session)
}

/// The session's start: its image ensured as `outrig run-new` ensures one, then the session
/// started in a container of it.
async fn begin(
    context: Arc<Context>,
    builder: SessionBuilder,
    config: Config,
    id: String,
    logs: PathBuf,
) -> Result<Session, String> {
    #[cfg(test)]
    if context.testing.on_host() {
        return builder.start_on_host().await.map_err(|e| e.to_string());
    }
    builder.check().map_err(|e| e.to_string())?;
    let image = config.default_image.as_deref().ok_or_else(|| {
        "no image to run the session in: name one with `default-image`".to_string()
    })?;
    let block = config
        .images
        .get(image)
        .ok_or_else(|| format!("default-image {image:?} names no [images.{image}] block"))?;
    let repo_root = &context.repo_root;
    let tag = image::compute_tag_for(image, block, repo_root)
        .await
        .map_err(|e| e.to_string())?;
    let ensured = image::ensure_tagged_image_for(image, block, repo_root, &tag, false, None)
        .await
        .map_err(|e| e.to_string())?;
    let ContainerSpec { spec, .. } =
        container_spec(&config, image, Some(&ensured.tag), repo_root, logs)
            .await
            .map_err(|e| e.to_string())?;
    builder
        .container(spec.without_workspace().with_session_id(id))
        .start()
        .await
        .map_err(|e| e.to_string())
}

/// Push the session's events to the program as `events.jsonl` records them, then say they have
/// ended. Stops once the program is gone.
async fn pump(handle: u64, mut events: Subscription, out: Out, source: String) {
    while let Some(received) = events.recv().await {
        let line = match received {
            Received::Event(event) => match serde_json::to_value(Record::of(&event, &source)) {
                Ok(record) => json!({"t": "event", "session": handle, "record": record}),
                Err(e) => {
                    tracing::warn!("encoding {} for the host program failed: {e}", event.kind());
                    json!({"t": "missed", "session": handle, "count": 1})
                }
            },
            Received::Missed(count) => json!({"t": "missed", "session": handle, "count": count}),
        };
        if !out.send(line).await {
            return;
        }
    }
    out.send(json!({"t": "events.end", "session": handle}))
        .await;
}

/// The report as the program reads it: its fields, and its verdict.
fn report_json(report: &ShutdownReport) -> Value {
    let mut value =
        serde_json::to_value(report).unwrap_or_else(|e| json!({"error": e.to_string()}));
    value["verdict"] = json!(report.verdict());
    value
}

async fn answer_question(channel: &crate::harness::Channel, line: Value, out: &Out) {
    use crate::harness::{Settle, event::AgentRequestId};
    let reply = line["id"].clone();
    let Some(request) = line["request"].as_u64() else {
        out.refuse(reply, "invalid question id").await;
        return;
    };
    let settle = match line["outcome"].as_str() {
        Some("answer") => Settle::Reply(line["answer"].clone()),
        Some("decline") => Settle::Fail(line["reason"].as_str().unwrap_or_default().to_string()),
        Some("cancel") => Settle::Cancel(line["reason"].as_str().unwrap_or_default().to_string()),
        _ => {
            out.refuse(reply, "invalid question outcome").await;
            return;
        }
    };
    match channel.settle(AgentRequestId::new(request), settle).await {
        Ok(()) => {
            out.send(json!({"t": "question.settle", "id": reply})).await;
        }
        Err(why) => {
            out.refuse(reply, why.to_string()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// Reply delivery can be backpressured without keeping the session alive: shutdown runs
    /// before its pipe is drained, and assessment answers still precede the final report.
    #[tokio::test]
    async fn a_blocked_assessment_reply_does_not_delay_resource_shutdown() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::unix::pipe;

        let config = Config::load_from_str("").expect("config");
        let session = SessionBuilder::new(config, None, None)
            .no_primary()
            .start_on_host()
            .await
            .expect("session");
        let session = Arc::new(session);
        let (reading, writing) = nix::unistd::pipe().expect("pipe");
        let out = Out::new(
            pipe::Sender::from_owned_fd(writing).expect("sender"),
            tokio_util::sync::CancellationToken::new(),
        );
        let reader = pipe::Receiver::from_owned_fd(reading).expect("receiver");
        let filling = {
            let out = out.clone();
            tokio::spawn(async move {
                out.send(json!({"t": "padding", "bytes": "x".repeat(1 << 20)}))
                    .await
            })
        };
        tokio::task::yield_now().await;
        let (answers, mut received) = mpsc::unbounded_channel();
        let delivering = {
            let out = out.clone();
            tokio::spawn(async move {
                while let Some(line) = received.recv().await {
                    out.send(line).await;
                }
            })
        };
        let collecting = {
            let session = Arc::clone(&session);
            tokio::spawn(async move {
                let snapshot = session
                    .assess(crate::harness::AssessOptions::default())
                    .await;
                answers
                    .send(json!({"t": "session.assess", "assessment": snapshot.json()}))
                    .expect("reply queued");
            })
        };
        crate::python::testing::within(collecting)
            .await
            .expect("collected");
        assert!(!filling.is_finished(), "the pipe was not backpressured");
        session.close_admission();
        let session = Arc::try_unwrap(session).unwrap_or_else(|_| panic!("collector kept session"));
        let report = crate::python::testing::within(session.shutdown(Duration::ZERO)).await;
        assert_eq!(report.stopped, Stopped::Proven);
        assert!(
            !filling.is_finished(),
            "shutdown waited for the pipe to drain"
        );
        let report_sender = tokio::spawn(async move {
            delivering.await.expect("delivery");
            out.send(json!({"t": "session.shutdown"})).await
        });
        let ordered = crate::python::testing::within(async {
            let mut reader = BufReader::new(reader);
            let mut kinds = Vec::new();
            for _ in 0..3 {
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read line");
                kinds.push(serde_json::from_str::<Value>(&line).expect("JSON")["t"].clone());
            }
            kinds
        })
        .await;
        assert_eq!(ordered, ["padding", "session.assess", "session.shutdown"]);
        assert!(filling.await.expect("fill"));
        assert!(report_sender.await.expect("report"));
    }

    /// A program's sidecar that asks for the workspace sees the session's working directory at
    /// its host path, as it asks, with each read-only mount inside it read-only still; asking
    /// with no `cwd`, outside every mount, or for `rw` of a directory the session mounts
    /// read-only, is refused.
    #[test]
    fn a_programs_sidecar_workspace_is_its_working_directory() {
        let cwd = Path::new("/home/me/repo");
        let mount = |path: &str, access| MountRequest {
            host_path: PathBuf::from(path),
            access,
        };
        let sidecar = |workspace: &str| -> McpRequest {
            serde_json::from_value(json!({
                "placement": "sidecar", "name": "fs", "image": "mcp-image",
                "command": ["fs-server"], "workspace": workspace,
            }))
            .unwrap()
        };
        let mounts_of = |declared: Result<(String, McpServiceSpec), String>| {
            let (_, spec) = declared.unwrap();
            let McpPlacement::Sidecar(sidecar) = spec.placement else {
                panic!("a sidecar")
            };
            assert_eq!(sidecar.workspace, SidecarWorkspaceAccess::None);
            sidecar
                .mounts
                .iter()
                .map(|mount| (mount.host.clone(), mount.container.clone(), mount.access))
                .collect::<Vec<_>>()
        };
        let session = [
            mount("/home/me", MountAccess::ReadOnly),
            mount("/home/me/repo", MountAccess::ReadWrite),
        ];
        for (asked, access) in [
            ("rw", MountAccess::ReadWrite),
            ("ro", MountAccess::ReadOnly),
        ] {
            assert_eq!(
                mounts_of(sidecar(asked).declaration(Some(cwd), &session)),
                [(cwd.to_path_buf(), cwd.to_path_buf(), access)],
                "{asked}"
            );
        }
        assert!(mounts_of(sidecar("none").declaration(None, &[])).is_empty());
        let refused = |asked, cwd: Option<&Path>, session: &[MountRequest]| {
            sidecar(asked).declaration(cwd, session).unwrap_err()
        };
        assert!(refused("ro", None, &session).contains("no `cwd`"));
        assert!(refused("ro", Some(Path::new("/elsewhere")), &session).contains("none of"));
        let protected = [
            mount("/home/me/repo", MountAccess::ReadWrite),
            mount("/home/me/repo/vendor/sub", MountAccess::ReadOnly),
            mount("/home/me/repo/vendor", MountAccess::ReadOnly),
            mount("/home/me/repo/out", MountAccess::ReadWrite),
        ];
        let vendor = cwd.join("vendor");
        let sub = vendor.join("sub");
        assert_eq!(
            mounts_of(sidecar("rw").declaration(Some(cwd), &protected)),
            [
                (cwd.to_path_buf(), cwd.to_path_buf(), MountAccess::ReadWrite),
                (vendor.clone(), vendor, MountAccess::ReadOnly),
                (sub.clone(), sub, MountAccess::ReadOnly),
            ],
            "a read-only mount inside the working directory stays read-only"
        );
        let read_only = [mount("/home/me", MountAccess::ReadOnly)];
        assert!(refused("rw", Some(cwd), &read_only).contains("read-only"));
        assert_eq!(
            mounts_of(sidecar("ro").declaration(Some(cwd), &read_only)),
            [(cwd.to_path_buf(), cwd.to_path_buf(), MountAccess::ReadOnly)]
        );
    }

    /// A program's connect budget is held to the configuration's range, never quietly
    /// replaced by the default.
    #[test]
    fn a_programs_connect_budget_is_checked() {
        let policy = |budget: f64| {
            serde_json::from_value::<McpPolicyRequest>(json!({"connect_budget_secs": budget}))
                .unwrap()
                .policy(&Config::default())
        };
        for budget in [-1.0, 0.0, 0.5, 3600.5] {
            let refused = policy(budget).unwrap_err();
            assert!(
                refused.contains("from 1 to 3600 seconds"),
                "{budget}: {refused}"
            );
        }
        assert_eq!(
            policy(30.0).unwrap().connect_budget,
            Duration::from_secs(30)
        );
    }

    /// What a session a program asks for mounts is the program's alone: the configuration's
    /// `[workspace]` and `[[workspace.mounts]]` are left out of the config each session starts
    /// from, whoever declared them. `outrig run-new <script.py>` refuses a repository that
    /// declares one reaching the operator's own files before the program starts (#646), because
    /// the program is shown them and may ask for them -- but what it did not ask for is not
    /// mounted here.
    #[test]
    fn a_sessions_mounts_are_the_programs_and_not_the_configurations() {
        let tmp = tempfile::tempdir().unwrap();
        let [repo, asked, configured] = ["repo", "asked", "configured"].map(|name| {
            let dir = tmp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            dir
        });
        let mut config = Config::default();
        config.workspace = Workspace::new(&configured, "/workspace");
        config.workspace.mounts.push(MountConfig::new(
            &configured,
            "/also",
            MountAccess::ReadWrite,
        ));
        let context = Context {
            skill_sources: Vec::new(),
            config,
            repo_root: repo.clone(),
            shutdowns: Arc::new(AtomicUsize::new(0)),
            testing: crate::owner::tests::Sessions::default(),
        };
        let mounts = vec![MountRequest {
            host_path: asked.clone(),
            access: MountAccess::ReadOnly,
        }];

        let prepared = prepare(&context, &mounts, None, None, &[]).expect("the session's config");
        assert_eq!(prepared.workspace.declared_host_path(), None);
        let mounted: Vec<_> = prepared
            .workspace
            .mounts
            .iter()
            .map(|m| (m.resolved_host_path(&repo), m.access()))
            .collect();
        assert_eq!(mounted, vec![(asked, MountAccess::ReadOnly)]);
    }
}
