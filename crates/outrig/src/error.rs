//! Top-level error type.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::config::{ApiKeyError, ConfigValidationError, EnvValueError};
use crate::container::embedded::EmbeddedImageConfigError;

/// Why `build.rs` could not embed the `outrig-enter` helper. It sets
/// `OUTRIG_ENTER_UNAVAILABLE_REASON` only when it degrades, so `None` is a
/// build that embedded one -- the musl build or its static fallback -- in
/// which case this error is unreachable and the default text is what a
/// mismatched build would be told.
fn filesystem_helper_unavailable_reason() -> &'static str {
    option_env!("OUTRIG_ENTER_UNAVAILABLE_REASON").unwrap_or(
        "install the matching `x86_64-unknown-linux-musl` or \
         `aarch64-unknown-linux-musl` target and rebuild",
    )
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OutrigError {
    #[error("configuration: {0}")]
    Configuration(String),

    #[error(
        "this outrig was built without the filesystem-view helper\n\
         build detail: {}\n\
         help: see {}usage/no-musl.html",
        filesystem_helper_unavailable_reason(),
        crate::PUBLIC_DOC_BASE_URL
    )]
    FilesystemHelperUnavailable,

    #[error(
        "no .agents/outrig/config.toml found in current directory or any parent\n\
         help: run `outrig init` to initialize"
    )]
    NoRepoConfig,

    #[error("{0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Config(#[from] toml::de::Error),

    #[error(
        "{source}\n\
         help: key names containing `.` must be quoted, e.g. `[models.\"opus-4.7\"]` instead of `[models.opus-4.7]`"
    )]
    #[non_exhaustive]
    ConfigDottedKey {
        #[source]
        source: toml::de::Error,
    },

    /// A config file's own content is what an error is about, named by the
    /// file it came from. A load reads up to two of them -- the global
    /// config, and the repo config or a `--config` file -- and a diagnostic
    /// that quotes a line and a column says nothing about which one it read
    /// (#413).
    ///
    /// Only what the file *says* is wrapped: a TOML syntax error, a value the
    /// types refuse, and the repo-only rules
    /// ([`Config::validate_as_repo`](crate::config::Config::validate_as_repo)),
    /// whose wording says "repo config" without saying which file that is.
    /// A failed read is an [`OutrigError::Path`], which names the path
    /// already, and a rule of the *merged* config belongs to no one file.
    #[error("{}: {source}", path.display())]
    #[non_exhaustive]
    ConfigFile {
        /// The file the error is about, as the load resolved it.
        path: PathBuf,
        #[source]
        source: Box<OutrigError>,
    },

    #[error("{0}")]
    ApiKey(#[from] ApiKeyError),

    #[error("{0}")]
    ConfigValidation(#[from] ConfigValidationError),

    #[error("{}", format_process(program, argv, *exit_code, stderr_tail))]
    #[non_exhaustive]
    Process {
        program: &'static str,
        /// The arguments as diagnostics show them. An entry resolved from a
        /// `${VAR}` reference reads `KEY=${VAR}`, which is not necessarily
        /// what ran: its value went to the command through its environment,
        /// or stayed out of this field.
        argv: Vec<OsString>,
        exit_code: Option<i32>,
        stderr_tail: String,
    },

    /// The caller's stop signal fired before the command finished. The child
    /// was killed **and reaped** before this error was produced, so receiving
    /// it means the process is gone -- not that a kill is in flight.
    #[error("`{program}` was stopped before it finished\nargv: {argv:?}")]
    #[non_exhaustive]
    Canceled {
        program: &'static str,
        /// The arguments as diagnostics show them; see
        /// [`OutrigError::Process`].
        argv: Vec<OsString>,
    },

    /// The command could never be started -- the binary is missing from `PATH`,
    /// is not executable, or the fork itself failed. Distinct from
    /// [`OutrigError::Process`], which means the command ran and exited badly.
    /// `command` is the `crate::process::Cmd::render` output, carried
    /// pre-rendered so this module stays independent of `process`. Like
    /// `Process`'s `argv`, it shows a `${VAR}` entry as the reference.
    #[error("{}", format_spawn(program, command, source))]
    #[non_exhaustive]
    Spawn {
        program: &'static str,
        command: String,
        #[source]
        source: std::io::Error,
    },

    /// A filesystem operation that failed with the path it was operating on.
    /// Prefer this over bare [`OutrigError::Io`]: the naked `io::Error` renders
    /// as "No such file or directory (os error 2)" with nothing to act on.
    #[error("failed to {op} `{}`: {source}", path.display())]
    #[non_exhaustive]
    Path {
        op: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not allocate {kind} name during container bootstrap after retries")]
    #[non_exhaustive]
    BootstrapExhausted { kind: &'static str },

    /// The user bootstrap failed somewhere in the chain into the container's
    /// namespaces, or inside them. `step` names how far it got, which is the
    /// whole diagnostic: an early step means the container was never entered,
    /// a late one means it was.
    #[error("container {container}: bootstrapping the runtime user failed at {step}: {source}")]
    #[non_exhaustive]
    BootstrapNamespace {
        container: String,
        step: String,
        #[source]
        source: std::io::Error,
    },

    /// The PID the engine reports for a container is not that container's
    /// init on this machine, so every `/proc/<pid>` read would land on some
    /// other process. The engine is outside this machine's PID namespace --
    /// a remote `CONTAINER_HOST` or `podman system connection`, a VM, or
    /// another container. A same-host socket is fine.
    #[error(
        "container {container}: the engine reports pid {pid}, which is not that container's \
         process on this machine\n\
         help: outrig needs a podman engine that shares this machine's kernel and PID \
         namespace; a remote engine (`CONTAINER_HOST`, `podman system connection`, a VM, or \
         another container) is not supported, though a socket on this host is fine"
    )]
    #[non_exhaustive]
    ContainerPidNotLocal { container: String, pid: u32 },

    #[error("mcp server {name:?} env key {key:?}: {source}")]
    #[non_exhaustive]
    McpEnvResolveFailed {
        name: String,
        key: String,
        #[source]
        source: EnvValueError,
    },

    #[error("image {image:?} build-arg {key:?}: {source}")]
    #[non_exhaustive]
    BuildArgResolveFailed {
        image: String,
        key: String,
        #[source]
        source: EnvValueError,
    },

    // The image was built, and discarded: buildah reads the context as each
    // `COPY` runs, so a build that read an edit holds content its key does not
    // hash, and naming it `tag` would serve it for the content the key does.
    // Raised when the inputs no longer hash to `tag`, or when anything the key
    // read was touched while buildah ran, even if put back before it finished.
    #[error(
        "image {image:?}: its Dockerfile or build context changed while it was building, so \
         the build was discarded rather than saved as {tag}\n\
         help: run the build again"
    )]
    #[non_exhaustive]
    BuildContextChanged { image: String, tag: String },

    /// A fresh session's directory is included in the hashed build context.
    /// Refused before hashing or creating the session record (#909, #920).
    #[error(
        "session directory {} is inside the build context {} for image-config {image:?}, and \
         {reason}\n\
         help: pass --session-dir or --session-root outside the build context{remedy}",
        dir.display(),
        context.display(),
        reason = if *whole_tree {
            "its ignore rule is overridden because the tree is hashed whole"
        } else {
            "nothing excludes it there"
        },
        remedy = if !*git_context || *context_root {
            ""
        } else if *whole_tree {
            ", or retain a non-ignored input in the affected context tree so ignore rules apply"
        } else {
            ", or add it to .gitignore and retain a non-ignored input in the affected context tree \
             so ignore rules apply"
        }
    )]
    #[non_exhaustive]
    SessionDirInBuildContext {
        image: String,
        dir: PathBuf,
        context: PathBuf,
        /// The build context has an owning Git repository; ignore rules can apply below its root.
        git_context: bool,
        /// The session directory is the build context root, which cannot be ignored.
        context_root: bool,
        /// An ignore match was overridden by whole-tree hashing.
        whole_tree: bool,
    },

    /// An explicit session's registry symlink is included in the hashed build
    /// context. Moving only `--session-dir` cannot avoid this write (#919, #920).
    #[error(
        "session registry entry {} is inside the build context {} for image-config {image:?}, \
         and {reason}\n\
         help: pass --session-root outside the build context{remedy}",
        entry.display(),
        context.display(),
        reason = if *whole_tree {
            "its ignore rule is overridden because the tree is hashed whole"
        } else {
            "nothing excludes it there"
        },
        remedy = if !*git_context {
            ""
        } else if *whole_tree {
            ", or retain a non-ignored input in the affected context tree so ignore rules apply"
        } else {
            ", or ignore its file-shaped entries in .gitignore (a directory-only rule does not \
             exclude registry symlinks) and retain a non-ignored input in the affected context \
             tree so ignore rules apply"
        }
    )]
    #[non_exhaustive]
    SessionRegistryEntryInBuildContext {
        image: String,
        entry: PathBuf,
        context: PathBuf,
        /// The build context has an owning Git repository, so ignore rules can apply.
        git_context: bool,
        /// An ignore match was overridden by whole-tree hashing.
        whole_tree: bool,
    },

    /// An ignored session path is reached by a symlink admitted to the cache key.
    #[error(
        "session path {} is reached by symlink {} in the build context {} for \
         image-config {image:?}, despite its ignore rule\n\
         help: move the session path outside the build context, or remove or ignore the symlink",
        path.display(),
        link.display(),
        context.display()
    )]
    #[non_exhaustive]
    SessionPathViaSymlinkInBuildContext {
        image: String,
        path: PathBuf,
        link: PathBuf,
        context: PathBuf,
    },

    // Raised by the build merge, a runtime read of a raw or sidecar image, and
    // `image inspect`, so the `help:` cannot assume the reader owns the
    // image's Dockerfile.
    #[error(
        "image {image:?} embedded config: {source}\n\
         help: the label is part of the image, set by a `LABEL` in its Dockerfile or inherited \
         from its base image; replace it with `LABEL org.outrig.mcp='{{}}'` (an empty table \
         declares no servers) in the Dockerfile that builds the image, or in one built `FROM` \
         it, or correct its value"
    )]
    #[non_exhaustive]
    EmbeddedImageConfigParse {
        image: String,
        #[source]
        source: Box<EmbeddedImageConfigError>,
    },

    /// A server an image's `org.outrig.mcp` label declares has an `env` value
    /// that references a host variable the operator did not list in `[repo]
    /// env-allow`, so it was refused rather than resolved. A label is text its
    /// image's author wrote, and a reference in it is read from the operator's
    /// environment and handed to the server, so it is held to the list as one
    /// in a repo config file is ([`ConfigValidationError::RepoMcpEnvRef`]).
    ///
    /// For a library caller the list is
    /// [`LaunchSpec::embedded_mcp_env_allow`](crate::LaunchSpec::embedded_mcp_env_allow);
    /// `image` is then the image tag, and for the CLI the name the operator
    /// wrote.
    // The first three come from outside -- an image's label, a config file --
    // so they print with `{:?}`: a control character in one would otherwise
    // reach the operator's terminal. `var` matched the reference grammar and
    // cannot hold one.
    #[error(
        "mcp server {server:?} from the org.outrig.mcp label of image {image:?} may not \
         reference {references} in env key {key:?}: list {allowed} in [repo] env-allow in global \
         config to allow it",
        references = crate::config::reference_names(var),
        allowed = crate::config::allow_names(var)
    )]
    #[non_exhaustive]
    EmbeddedMcpEnvRef {
        image: String,
        server: String,
        key: String,
        var: String,
    },

    // Transparent for the same reason as the network pair below: its payload
    // carries the failure that actually stopped the server, and that is the
    // link a consumer wants. Left inconsistent with them for a while, which
    // is the only reason it is mentioned here.
    #[error(transparent)]
    McpStartupFailed(Box<McpStartupFailure>),

    /// The server came up but its `tools/list` failed -- the session broke,
    /// the server answered with an error, or the listing outlived its
    /// deadline. Carries the server's stderr tail, as
    /// [`McpStartupFailure`] does, since a listing is still startup.
    #[error(
        "mcp server {name:?} tools/list failed: {source}\n  \
         stderr ({stderr_path}):\n{stderr_tail}",
        stderr_path = stderr_path.display(),
    )]
    #[non_exhaustive]
    McpToolsListFailed {
        name: String,
        #[source]
        source: McpSessionError,
        stderr_path: PathBuf,
        stderr_tail: String,
    },

    /// A `tools/call` on a live MCP session failed. `name` is the server's
    /// local name, as in [`OutrigError::McpToolsListFailed`]. Carries outrig's
    /// own [`McpSessionError`] rather than the MCP SDK's error type -- see
    /// that type for why.
    #[error("mcp server {name:?} tools/call failed: {source}")]
    #[non_exhaustive]
    McpCallToolFailed {
        name: String,
        #[source]
        source: McpSessionError,
    },

    #[error("mcp call_tool: arguments must be a JSON object or null, got {kind}")]
    #[non_exhaustive]
    McpArgsNotObject { kind: &'static str },

    /// Obligations a network detach or shutdown could not discharge. Every
    /// obligation it owes is attempted; this carries the ones that failed, so
    /// a container left holding the interceptor's resolver -- or a stray nft
    /// table in its namespace -- reaches the caller rather than a log line.
    // Transparent, and so `source()` is `None` -- deliberately. An aggregate
    // has no single lower-level cause to point at, and its `Display` already
    // renders every one of them with the container it belongs to, so a chain
    // walker that stops here has still printed the whole story. Naming the
    // boxed field as the source instead would make the same text appear twice
    // in every rendered chain, and hand a downcaster a `Box<_>` to guess at;
    // the structured route is matching this variant, which is why it is public
    // and why the payload's fields are.
    #[error(transparent)]
    NetworkTeardown(Box<NetworkTeardownFailure>),

    #[error(transparent)]
    NetworkAttachNotUndone(Box<NetworkAttachFailure>),

    #[error(transparent)]
    SidecarNotUnwound(Box<SidecarUnwindFailure>),

    #[error(
        "{records} audit record(s) for container {container:?} could not be written; \
         the first failed with: {source}{}",
        match integrity {
            Some(why) => format!(
                "\n  and the log may hold a partial record that could not be removed: {why}"
            ),
            None => String::new(),
        }
    )]
    #[non_exhaustive]
    NetworkAuditUnwritten {
        container: String,
        /// Set when the log may hold a partial record: what stopped the writer
        /// proving it had been removed. Kept alongside the failure that broke
        /// the append rather than in place of it, because they are different
        /// facts and only together do they say what state the file is in.
        integrity: Option<Box<OutrigError>>,
        /// How many records were lost, saturating. A container that can open
        /// connections can make this fail as often as it likes, so what is
        /// kept is one representative error and a count rather than one entry
        /// apiece.
        records: u64,
        #[source]
        source: Box<OutrigError>,
    },

    /// The interceptor's tasks for one container did not stop within the
    /// grace its detach gave them and were aborted. The connections they held
    /// are gone either way; what this reports is that they did not go on
    /// their own, which is the symptom of one wedged somewhere it does not
    /// watch its cancellation token.
    #[error("network tasks did not stop within {grace:?} and were aborted")]
    #[non_exhaustive]
    NetworkTasksAborted { grace: Duration },

    /// The connections an attachment had accepted were still running after
    /// its tasks had been aborted.
    ///
    /// A different and worse thing than [`Self::NetworkTasksAborted`], which
    /// is why it is a variant of its own: that one says the accept and DNS
    /// loops had to be stopped, and this one says a *bridge* outlived them --
    /// a connection possibly still moving bytes for a container the caller has
    /// been told is detached, and possibly still owing an audit record. Both
    /// windows can expire in one teardown, and reporting them with the same
    /// variant left the more serious of the two unreadable.
    #[error("connections were still running {grace:?} after this attachment's tasks were stopped")]
    #[non_exhaustive]
    NetworkConnectionsUnfinished { grace: Duration },

    /// A network interceptor task ended in a panic.
    #[error("a network interceptor task panicked: {source}")]
    #[non_exhaustive]
    NetworkTaskPanicked {
        #[source]
        source: tokio::task::JoinError,
    },

    /// One of an attachment's listeners stopped taking the container's
    /// traffic before teardown asked it to: its socket failed in a way it
    /// cannot recover from, or it was still failing when it was stopped.
    ///
    /// The redirect stays installed until detach, so from then on that traffic
    /// was refused rather than let through -- the container lost it, and this
    /// is what says so.
    #[error("the interceptor's {listener} listener stopped taking traffic: {source}")]
    #[non_exhaustive]
    NetworkListenerFailed {
        /// `"tcp"` or `"dns"`.
        listener: &'static str,
        #[source]
        source: std::io::Error,
    },
}

impl From<tempfile::PersistError> for OutrigError {
    fn from(e: tempfile::PersistError) -> Self {
        OutrigError::Io(e.error)
    }
}

/// What class of failure an [`McpSessionError`] reports.
///
/// Deliberately coarse. It exists so a caller can branch -- retry a timeout,
/// stop reusing a session whose transport is gone -- without matching on the
/// MCP SDK's own error enums, which would make an SDK upgrade a break for
/// every consumer of this crate. The SDK's own wording is kept verbatim in
/// [`McpSessionError::message`]; this is the part outrig commits to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum McpFailureKind {
    /// The transport carrying the session failed or closed under it. Nothing
    /// was learned about the request, and the session is finished.
    Transport,
    /// The peer answered, and the answer was either a protocol-level error or
    /// a message the protocol does not allow at that point.
    Protocol,
    /// The request did not finish within its deadline.
    Timeout,
    /// The request was cancelled before it finished.
    Canceled,
    /// A failure this build does not classify. The SDK's error enums are
    /// `#[non_exhaustive]`, so a kind added by an SDK upgrade reads as this
    /// one until outrig learns it.
    Other,
}

/// Where in an MCP call's flow it ended: what it says of whether the server
/// saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum McpDispatchState {
    /// Nothing reached the transport: the call was refused or cancelled
    /// before it was sent. No effect is possible.
    NotDispatched,
    /// The request was handed to the transport and no answer was read: the
    /// write failed, the transport closed, the deadline passed, or the call
    /// was told to stop. A failed write does not prove the server saw nothing,
    /// and a cancel does not prove it stopped: its effects are open.
    MayHaveDispatched,
    /// The server answered: its effects are as its answer says, partial ones
    /// included.
    ResponseReceived,
}

/// A failure the MCP session machinery reported, as outrig's own type.
///
/// The MCP SDK's error types are not on this crate's public surface. They are
/// `#[non_exhaustive]` enums that reshape across major versions, and an error
/// is something outrig reports in its own right rather than something handed
/// back to the SDK -- so an SDK major would otherwise be an outrig major for
/// every fallible call in the crate. What survives the boundary is the SDK's
/// rendering, as `message`, and its shape, as [`kind`](Self::kind).
///
/// It has no `source` of its own: `message` already *is* the underlying
/// rendering, so naming a cause beside it would print the same text twice in
/// every rendered chain.
#[derive(Debug, Error)]
#[error("{message}")]
#[non_exhaustive]
pub struct McpSessionError {
    /// What class of failure this is.
    pub kind: McpFailureKind,
    /// The SDK's rendering of what went wrong. Diagnostic text for a human to
    /// read -- branch on `kind` rather than parsing this.
    pub message: String,
    /// What it means for a start trying again, where the transport said more
    /// than its kind does: an HTTP status, a certificate. The session's MCP
    /// table reads it.
    pub(crate) class: Option<crate::mcp::StartupClass>,
}

impl McpSessionError {
    /// Report an MCP session failure.
    ///
    /// `pub(crate)`, unlike [`SidecarUnwindFailure::new`]: nothing outside
    /// this crate produces one of these, because nothing outside drives an
    /// MCP session outrig owns. A consumer reads these errors rather than
    /// building them, so a public constructor would be surface with no caller.
    pub(crate) fn new(kind: McpFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            class: None,
        }
    }
}

/// Boxed payload for [`OutrigError::McpStartupFailed`]. Carried behind a `Box`
/// so the variant doesn't bloat the size of `OutrigError` (which is what
/// `clippy::result_large_err` watches).
#[derive(Debug, Error)]
#[error(
    "mcp server {name:?}{declaration} failed to start: {source}\n  \
     exit: {exit}\n  \
     command: {command}\n  \
     stderr ({stderr_path}):\n{stderr_tail}{note}",
    declaration = format_mcp_declaration_source(declaration_source),
    stderr_path = stderr_path.display(),
    note = format_stderr_loss_note(*stderr_may_be_lost),
)]
#[non_exhaustive]
pub struct McpStartupFailure {
    pub name: String,
    pub declaration_source: Option<String>,
    pub command: String,
    pub exit: String,
    pub stderr_path: PathBuf,
    pub stderr_tail: String,
    /// What class of failure the handshake met, as [`McpSessionError::kind`]
    /// says of a failure mid-session: the classification to branch on.
    pub kind: McpFailureKind,
    /// The failure as outrig's own type: [`kind`](Self::kind) and the SDK's
    /// rendering of what went wrong.
    pub classified: McpSessionError,
    /// What went wrong, as it was raised: the MCP SDK's own handshake error,
    /// or an [`McpSessionError`] when no answer came within the bound.
    /// Rendered, it reads as [`classified`](Self::classified) does; its type
    /// is the SDK's and changes with it, so downcasting it is not a supported
    /// surface -- branch on [`kind`](Self::kind).
    /// Set when the empty `stderr_tail` above is not evidence that the server
    /// was silent: podman can report the exit status of a process that exits
    /// within milliseconds without the output it wrote (#422), and nothing
    /// here could confirm what it wrote. An exec-stdio server is the case
    /// that reaches it -- a `podman exec` session has no container log to
    /// recover the text from.
    ///
    /// Never set while the server wrote anything, which is read from the file
    /// rather than from `stderr_tail`: an empty file renders as `(empty)`, and
    /// a server can write that itself.
    pub stderr_may_be_lost: bool,
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync>,
    /// What the failure means for trying again, which the session's MCP table
    /// reads.
    pub(crate) class: crate::mcp::StartupClass,
}

/// One obligation a network teardown owed and did not discharge, named to the
/// container it was owed to. The obligation itself is whatever failed --
/// [`OutrigError::Process`] names the exact argv of a resolver restore or an
/// nft delete that exited non-zero -- so a caller can match on the cause
/// rather than read it.
#[derive(Debug, Error)]
#[error("container {container:?}: {source}")]
#[non_exhaustive]
pub struct NetworkTeardownCause {
    pub container: String,
    #[source]
    pub source: Box<OutrigError>,
}

/// Boxed payload for [`OutrigError::NetworkTeardown`], behind a `Box` for the
/// same reason as [`McpStartupFailure`]: the variant must not bloat
/// `OutrigError`.
///
/// A teardown owes obligations of unlike kinds -- a resolver restore, an nft
/// delete, the tasks holding a container's connections -- and attempts every
/// one of them whatever the others do, so there is rarely exactly one thing
/// to report. `shutdown` pools every attachment's into one of these.
#[derive(Debug, Error)]
#[error(
    "network teardown left {} obligation(s) undischarged:\n  {}",
    causes.len(),
    render_teardown_causes(causes)
)]
#[non_exhaustive]
pub struct NetworkTeardownFailure {
    pub causes: Vec<NetworkTeardownCause>,
}

/// What is left of `failed` once the container it names has been confirmed
/// gone, with whatever it said was left behind logged under `what`.
///
/// A `NetworkAttachNotUndone` says an attach could not be fully undone and the
/// container may still be carrying interception nothing owns. Stopping that
/// container takes its namespaces and everything in them, so the claim stops
/// being true the moment the stop is confirmed -- and a caller handed it
/// anyway reads "could not be fully undone, N obligation(s) left" about
/// something that no longer exists. What started the attach failure is what
/// remains worth telling them.
pub fn superseded_by_a_confirmed_stop(failed: OutrigError, what: &str) -> OutrigError {
    let OutrigError::NetworkAttachNotUndone(attach) = failed else {
        return failed;
    };
    let NetworkAttachFailure {
        container,
        source,
        residue,
        ..
    } = *attach;
    for obligation in residue {
        tracing::warn!(
            target: "outrig::error",
            container,
            "attaching {container:?} for {what} left this undone ({obligation}); \
             stopping the container afterwards worked, so nothing is left behind"
        );
    }
    *source
}

/// Boxed payload for [`OutrigError::NetworkAttachNotUndone`].
///
/// An attach that fails and is fully undone reports the failure that stopped
/// it and nothing else: the container is as it was, and the call can simply be
/// tried again. This is the other case -- the attach failed *and* putting the
/// container back did not fully succeed -- and it is a different thing to be
/// told, because the container may still be carrying interception that no
/// attachment owns. `residue` is what could not be undone; each entry is still
/// armed for the destructor to reissue, so this is a report rather than the
/// last word.
#[derive(Debug, Error)]
#[error(
    "attaching container {container:?} failed and could not be fully undone: {source}\n  \
     {} obligation(s) left:\n  {}",
    residue.len(),
    render_errors(residue)
)]
#[non_exhaustive]
pub struct NetworkAttachFailure {
    pub container: String,
    /// The failure that stopped the attach.
    #[source]
    pub source: Box<OutrigError>,
    /// What undoing it could not put back.
    pub residue: Vec<OutrigError>,
}

/// Boxed payload for [`OutrigError::SidecarNotUnwound`].
///
/// A sidecar that fails to come up is torn down again: detached from the
/// interceptor, then stopped. When that teardown also fails the caller is
/// owed both halves -- the reason the sidecar was abandoned, and the fact that
/// a live container is still carrying whatever was done to it, with no
/// attachment left to try again through.
#[derive(Debug, Error)]
#[error(
    "sidecar {sidecar:?} failed to start and could not be fully unwound: {source}\n  \
     {} obligation(s) left:\n  {}",
    residue.len(),
    render_errors(residue)
)]
#[non_exhaustive]
pub struct SidecarUnwindFailure {
    pub sidecar: String,
    /// Why the sidecar was being torn down.
    #[source]
    pub source: Box<OutrigError>,
    /// What tearing it down could not finish.
    pub residue: Vec<OutrigError>,
}

impl SidecarUnwindFailure {
    /// Report that `sidecar` could not be fully unwound. The type is
    /// `#[non_exhaustive]`, so this is how anything outside the crate -- the
    /// CLI, which starts sidecars of its own -- builds one.
    pub fn new(sidecar: impl Into<String>, source: OutrigError, residue: Vec<OutrigError>) -> Self {
        Self {
            sidecar: sidecar.into(),
            source: Box::new(source),
            residue,
        }
    }
}

fn render_errors(errors: &[OutrigError]) -> String {
    errors
        .iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("\n  ")
}

fn render_teardown_causes(causes: &[NetworkTeardownCause]) -> String {
    causes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n  ")
}

pub type Result<T> = std::result::Result<T, OutrigError>;

/// Attach the path an I/O operation was working on, turning a context-free
/// `io::Error` into [`OutrigError::Path`].
///
/// `op` is a verb phrase that reads into the message: `"read"`, `"create"`,
/// `"remove"` produce "failed to read `/etc/hosts`: ...".
///
/// Sealed: implementable only inside this crate. It is an internal IO-error
/// context helper that callers *use* rather than back, and sealing means a
/// second method here is an addition rather than a break.
///
/// Private supertrait bound: nothing outside this crate can name
/// [`sealed::Sealed`], so nothing outside can implement this.
///
/// Generic over `T` rather than over `Self` alone, which is the difference
/// between a seal and most of one. `Result<(), io::Error>` is a supported
/// receiver, so a `Sealed` bound on `Self` is one it already satisfies --
/// leaving `impl IoPathExt<Local> for Result<(), io::Error>` legal outside
/// the crate. A local type as the trait's *argument* satisfies the orphan
/// rule, and it cannot overlap the real impl below, which requires the
/// argument to be the `Ok` type. `Sealed<T>` is implemented for exactly the
/// pairing that impl uses, so the argument has to match too.
mod sealed {
    pub trait Sealed<T> {}
}

pub trait IoPathExt<T>: sealed::Sealed<T> {
    fn path_ctx(self, op: &'static str, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> sealed::Sealed<T> for std::result::Result<T, std::io::Error> {}

impl<T> IoPathExt<T> for std::result::Result<T, std::io::Error> {
    fn path_ctx(self, op: &'static str, path: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|source| OutrigError::Path {
            op,
            path: path.into(),
            source,
        })
    }
}

/// The line [`McpStartupFailure`] adds under an empty stderr tail it cannot
/// vouch for. Phrased as what may have happened to the output rather than as
/// what the server did, because which of the two it was is exactly what is
/// not known here.
fn format_stderr_loss_note(may_be_lost: bool) -> &'static str {
    if may_be_lost {
        "\n  note: podman can report the exit status of a server that exits at once without \
         the stderr it wrote, so this may not be everything the server said"
    } else {
        ""
    }
}

fn format_mcp_declaration_source(source: &Option<String>) -> String {
    source
        .as_ref()
        .map(|source| format!(" from {source}"))
        .unwrap_or_default()
}

fn format_spawn(program: &str, command: &str, source: &std::io::Error) -> String {
    let mut msg = format!("failed to run `{program}`: {source}\n  command: {command}");
    // A missing binary is by far the most common spawn failure and the one a
    // user can actually act on, so it earns a pointer at the prerequisites.
    // Other kinds (PermissionDenied, ENOEXEC) speak for themselves.
    if source.kind() == std::io::ErrorKind::NotFound {
        let base = crate::PUBLIC_DOC_BASE_URL;
        msg.push_str(&format!(
            "\n  help: `{program}` was not found on PATH -- \
             see {base}quickstart.html for prerequisites"
        ));
    }
    msg
}

fn format_process(
    program: &str,
    argv: &[OsString],
    exit_code: Option<i32>,
    stderr_tail: &str,
) -> String {
    let exit = match exit_code {
        Some(c) => format!("code {c}"),
        None => "signal".to_string(),
    };
    format!(
        "process `{program}` exited with {exit}\nargv: {argv:?}\n\
         --- stderr (tail) ---\n{stderr_tail}"
    )
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;

    /// A consumer walking `source()` reaches what actually went wrong. These
    /// carry their payload in a box, and a box named only by `{0}` in the
    /// format string is a `Display` detail -- `source()` stopped there, so the
    /// cause the payload carries was reachable only by matching the variant.
    #[test]
    fn a_boxed_failure_does_not_end_the_source_chain() {
        use std::error::Error;

        let cause = || OutrigError::Configuration("the table would not go".to_string());
        let unwound = OutrigError::SidecarNotUnwound(Box::new(SidecarUnwindFailure::new(
            "tools",
            cause(),
            vec![cause()],
        )));
        let source = unwound
            .source()
            .unwrap_or_else(|| panic!("a boxed failure has a cause: {unwound}"));
        assert!(
            source.to_string().contains("the table would not go"),
            "and it is the failure that started the unwind: {source}"
        );

        let attach = OutrigError::NetworkAttachNotUndone(Box::new(NetworkAttachFailure {
            container: "outrig-a".to_string(),
            source: Box::new(cause()),
            residue: vec![cause()],
        }));
        assert!(
            attach
                .source()
                .is_some_and(|e| e.to_string().contains("would not go")),
            "{attach}"
        );

        // The aggregate is the other shape. It has no single lower-level
        // cause, so there is nothing for `source()` to point at -- what makes
        // that acceptable is that its own rendering carries every cause, so a
        // chain that stops here has still said all of it.
        let teardown = OutrigError::NetworkTeardown(Box::new(NetworkTeardownFailure {
            causes: vec![
                NetworkTeardownCause {
                    container: "outrig-a".to_string(),
                    source: Box::new(cause()),
                },
                NetworkTeardownCause {
                    container: "outrig-b".to_string(),
                    source: Box::new(OutrigError::Configuration(
                        "nor would the resolver".to_string(),
                    )),
                },
            ],
        }));
        let rendered = teardown.to_string();
        for named in [
            "outrig-a",
            "the table would not go",
            "outrig-b",
            "nor would the resolver",
        ] {
            assert!(
                rendered.contains(named),
                "every cause has to be in the rendering, missing {named:?}: {rendered}"
            );
        }
    }

    /// The narrowed MCP errors keep the context outrig adds, keep the SDK's
    /// own wording, and leave a caller a classification to branch on instead
    /// of a string to parse. The chain stops at the session failure, because
    /// its message already *is* the underlying rendering.
    #[test]
    fn a_narrowed_mcp_error_carries_a_classification_not_an_sdk_type() {
        use std::error::Error;

        let listed = OutrigError::McpToolsListFailed {
            name: "fs".to_string(),
            source: McpSessionError::new(McpFailureKind::Timeout, "request timeout after 5s"),
            stderr_path: PathBuf::from("/logs/fs.stderr"),
            stderr_tail: "still indexing".to_string(),
        };
        let rendered = listed.to_string();
        assert!(rendered.contains(r#""fs""#), "{rendered}");
        assert!(rendered.contains("request timeout after 5s"), "{rendered}");
        assert!(
            rendered.contains("/logs/fs.stderr") && rendered.contains("still indexing"),
            "a listing is still startup, so it shows what the server said: {rendered}"
        );

        let source = listed
            .source()
            .unwrap_or_else(|| panic!("a tools/list failure has a cause: {listed}"));
        let session = source
            .downcast_ref::<McpSessionError>()
            .unwrap_or_else(|| panic!("and the cause is the classified failure: {source}"));
        assert_eq!(session.kind, McpFailureKind::Timeout);
        assert!(
            session.source().is_none(),
            "nothing below it, or the same text renders twice: {session}"
        );

        let called = OutrigError::McpCallToolFailed {
            name: "fs".to_string(),
            source: McpSessionError::new(McpFailureKind::Transport, "Transport closed"),
        };
        assert_eq!(
            called.to_string(),
            r#"mcp server "fs" tools/call failed: Transport closed"#
        );
        let OutrigError::McpCallToolFailed { name, .. } = &called else {
            panic!("a tools/call failure is its own variant: {called}");
        };
        assert_eq!(name, "fs", "the server is a field, not only message text");

        let source = called
            .source()
            .unwrap_or_else(|| panic!("a tools/call failure has a cause: {called}"));
        let session = source
            .downcast_ref::<McpSessionError>()
            .unwrap_or_else(|| panic!("and the cause is the classified failure: {source}"));
        assert_eq!(session.kind, McpFailureKind::Transport);
        assert!(session.source().is_none(), "{session}");
    }

    fn spawn_err(kind: ErrorKind) -> OutrigError {
        OutrigError::Spawn {
            program: "buildah",
            command: "buildah images --quiet outrig-standard:ab12cd34".to_string(),
            source: std::io::Error::new(kind, "boom"),
        }
    }

    /// Which of the two arms runs depends on how *this* build went, so the
    /// assertions have to differ: asserting the union of both would pass on
    /// the fallback alone and never notice `build.rs` going quiet.
    #[test]
    fn missing_filesystem_helper_error_carries_the_build_reason() {
        let rendered = OutrigError::FilesystemHelperUnavailable.to_string();
        assert!(rendered.contains("filesystem-view helper"), "{rendered}");
        // An installed binary has no `doc/` tree, so the page is linked by URL.
        assert!(
            rendered.contains("https://tgockel.github.io/outrig/usage/no-musl.html"),
            "{rendered}"
        );
        if crate::container::enter::is_available() {
            // Nothing degraded -- a fallback build that worked is not a
            // degradation -- so there is no build-time reason to report and
            // the message falls back to naming both musl targets.
            assert!(rendered.contains("x86_64-unknown-linux-musl"), "{rendered}");
            assert!(
                rendered.contains("aarch64-unknown-linux-musl"),
                "{rendered}"
            );
        } else {
            // `build.rs` degraded, so it emitted a reason -- which must have
            // displaced the fallback rather than sitting unread beside it.
            assert!(
                !rendered.contains("install the matching"),
                "expected build.rs's reason, got the fallback: {rendered}"
            );
        }
    }

    #[test]
    fn spawn_not_found_names_program_command_and_help() {
        let rendered = spawn_err(ErrorKind::NotFound).to_string();
        assert!(rendered.contains("failed to run `buildah`"), "{rendered}");
        assert!(
            rendered.contains("command: buildah images --quiet outrig-standard:ab12cd34"),
            "{rendered}"
        );
        assert!(
            rendered.contains("help: `buildah` was not found on PATH"),
            "{rendered}"
        );
        assert!(
            rendered.contains("https://tgockel.github.io/outrig/quickstart.html"),
            "{rendered}"
        );
    }

    #[test]
    fn spawn_other_kinds_omit_the_help_line() {
        let rendered = spawn_err(ErrorKind::PermissionDenied).to_string();
        assert!(rendered.contains("failed to run `buildah`"), "{rendered}");
        assert!(!rendered.contains("help:"), "{rendered}");
    }

    #[test]
    fn path_error_names_the_path_and_operation() {
        let err = OutrigError::Path {
            op: "read",
            path: PathBuf::from(".agents/outrig/config.toml"),
            source: std::io::Error::from(ErrorKind::NotFound),
        };
        let rendered = err.to_string();
        assert!(
            rendered.starts_with("failed to read `.agents/outrig/config.toml`: "),
            "{rendered}"
        );
    }

    #[test]
    fn path_ctx_attaches_the_path_to_a_bare_io_error() {
        let result: std::result::Result<(), std::io::Error> =
            Err(std::io::Error::from(ErrorKind::NotFound));
        let err = result.path_ctx("open", "/tmp/nope").unwrap_err();
        assert!(err.to_string().contains("`/tmp/nope`"), "{err}");
    }
}
