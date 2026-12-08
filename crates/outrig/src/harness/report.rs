//! What a session's shutdown reports: whether everything it started is
//! proven stopped, how each execution running at the close ended, and how its
//! events were delivered.

use std::fmt;
use std::path::PathBuf;

use serde::Serialize;

use super::ClosedBy;
use super::ServiceErrorCategory;
use super::event::{
    AgentRequestId, ExecId, HostedOutcome, HostedReason, ItemOutcome, MessageId, RequestEnd,
    RequestId, ServiceCallId, ServiceOutcome, ServiceReason,
};

/// What [`Session::shutdown`](super::Session::shutdown) found. Read it before
/// deciding anything about the work the session did: it is the first point at
/// which nothing the session started is still running, if
/// [`ShutdownReport::verdict`] says so.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ShutdownReport {
    /// What closed admission. It is closed, whatever closed it.
    pub closed_by: ClosedBy,
    /// Whether what the session started is proven stopped.
    pub stopped: Stopped,
    /// Each execution running when admission closed, and how it ended.
    pub executions: Vec<ExecutionOutcome>,
    /// Each hosted request whose outcome came after admission closed -- one
    /// in flight then, one the close refused or cancelled, one made after --
    /// and that outcome.
    pub hosted: Vec<HostedCall>,
    /// Each call of a service's method whose outcome came after admission
    /// closed -- one in flight then, one made after -- and that outcome.
    pub services: Vec<ServiceCall>,
    /// How the process holding the session's bindings stopped, or `None` when the session had
    /// none.
    pub bindings: Option<BindingStop>,
    /// Requests open at admission close, plus requests suspended at a preceding sleep cut.
    /// External suspension outcomes are included alongside their channel-specific acknowledgements.
    pub requests: Vec<RequestOutcome>,
    /// Each agent with lists, including released agents: final revisions and declared status counts.
    pub plans: Vec<super::AgentPlanSummary>,
    /// Each external channel the session declared, and what the close left on
    /// it.
    pub channels: Vec<ChannelClose>,
    /// Each MCP service the session declared, and how it was stopped: a
    /// container that would not stop makes the report not proven stopped.
    pub mcp_services: Vec<super::McpServiceStop>,
    /// Each call of an MCP service's tool that ended may have dispatched at
    /// any point in the session, in the order they ended: its server may have
    /// done what it asked. One makes the verdict
    /// [`Verdict::StoppedWithUnknown`].
    pub mcp_uncertain: Vec<McpUncertainCall>,
    /// Publications in flight at admission close, resolved until the drain deadline.
    pub publications: Vec<super::PublicationOutcome>,
    /// What continuing from the last committed checkpoint would omit, if one exists.
    pub continuation: Option<ContinuationReliance>,
    /// How the session's events reached its subscriptions and its log.
    pub events: EventDelivery,
}

/// A forced stop's reliance on the last acknowledged checkpoint, not on staging.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct ContinuationReliance {
    /// Last durable checkpoint the owner can resume from.
    pub checkpoint: super::Checkpoint,
    /// Turns committed since its capture (not necessarily lost if separately stored).
    pub turns_since: u64,
    /// Agents whose turn count could not be read at the stop.
    pub turns_unknown: Vec<String>,
    /// Selected paths whose observed digest differs or whose current bytes cannot be verified.
    pub changed_paths: Vec<String>,
    /// Selected paths whose current bytes could not be verified within the shutdown budget.
    pub unverified_paths: Vec<String>,
    /// Work still open when admission was closed.
    pub open_work: Vec<String>,
}

impl ShutdownReport {
    /// What the report adds up to.
    pub fn verdict(&self) -> Verdict {
        verdict(
            &self.stopped,
            &self.executions,
            &self.hosted,
            &self.services,
            &self.channels,
            &self.mcp_uncertain,
            &self.publications,
        )
    }
}

pub(crate) fn verdict(
    stopped: &Stopped,
    executions: &[ExecutionOutcome],
    hosted: &[HostedCall],
    services: &[ServiceCall],
    channels: &[ChannelClose],
    mcp_uncertain: &[McpUncertainCall],
    publications: &[super::PublicationOutcome],
) -> Verdict {
    let unknown = executions
        .iter()
        .any(|execution| execution.status == ExecutionStatus::Unknown)
        || hosted
            .iter()
            .any(|call| call.outcome == HostedOutcome::Unknown)
        || services
            .iter()
            .any(|call| call.outcome == ServiceOutcome::Unknown)
        || channels.iter().any(|channel| {
            channel
                .sends
                .iter()
                .any(|send| send.outcome == ItemOutcome::Uncertain)
        })
        || !mcp_uncertain.is_empty()
        || publications
            .iter()
            .any(|outcome| matches!(outcome, super::PublicationOutcome::Uncertain { .. }));
    match stopped {
        Stopped::NotProven { .. } => Verdict::NotProvenStopped,
        Stopped::Proven if unknown => Verdict::StoppedWithUnknown,
        Stopped::Proven => Verdict::Clean,
    }
}

/// Whether what the session started is proven stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stopped {
    /// Its container was stopped, which took the interpreter and every kernel
    /// with it, and the bindings process's group is empty.
    Proven,
    /// Something could not be confirmed stopped, for `reason`: something the
    /// session started may still be acting.
    #[non_exhaustive]
    NotProven {
        /// What could not be confirmed stopped, and why.
        reason: String,
    },
}

/// How the process holding a session's bindings stopped at shutdown: `SIGTERM` to its process
/// group, a grace, `SIGKILL` to the group if anything was left, and then whether the group is
/// proven empty. A process that had already exited is stopped the same way, since what its
/// libraries started can still be running in its group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct BindingStop {
    /// The bindings it held, in the session's order.
    pub names: Vec<String>,
    /// Whether no process is left in its group. Only the kernel's answer that the group has no
    /// member proves it; a descendant that left the group with `setsid` is outside what it
    /// proves.
    pub group_empty: bool,
    /// Whether `SIGKILL` was needed: something in the group outlasted the grace after `SIGTERM`.
    pub killed: bool,
    /// What was still in the group when it could not be proven empty, each as
    /// `<pid> <command> <state>`: a state of `Z` is a zombie not yet reaped, and `D` an
    /// uninterruptible sleep.
    pub survivors: Vec<String>,
    /// How the process ended, when it ended while the session ran rather than at its stop.
    pub exited: Option<String>,
}

/// A hosted request whose outcome came after admission closed, and that
/// outcome. Its events say the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct HostedCall {
    /// The request, as its `hosted.received` numbered it.
    pub request: RequestId,
    /// The agent whose code made it, as the interpreter's protocol names it.
    pub agent: String,
    /// The binding whose object it was made of.
    pub binding: String,
    /// How it ended.
    pub outcome: HostedOutcome,
    /// Why, for an outcome that has a reason; otherwise `None`.
    pub reason: Option<HostedReason>,
}

/// A call of a service's method whose outcome came after admission closed, and
/// that outcome. Its events say the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ServiceCall {
    /// The call, as its `service.call.received` numbered it.
    pub call: ServiceCallId,
    /// The service whose method it called.
    pub service: String,
    /// The method, by its exact name.
    pub method: String,
    /// The agent whose code made it, as the interpreter's protocol names it.
    pub agent: String,
    /// How it ended.
    pub outcome: ServiceOutcome,
    /// What the service said went wrong, for a `raised` call; otherwise
    /// `None`.
    pub category: Option<ServiceErrorCategory>,
    /// Why, for a `refused`, `cancelled` or `unknown` call; otherwise `None`.
    pub reason: Option<ServiceReason>,
}

/// A call of an MCP service's tool that ended may have dispatched: its request
/// was handed to the transport and no answer was read, so its server may have
/// done what it asked. Nothing called it again. Its events say the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct McpUncertainCall {
    /// The call, as its `service.call.received` numbered it.
    pub call: ServiceCallId,
    /// The MCP service whose tool it called.
    pub service: String,
    /// The tool, by its exact name.
    pub tool: String,
    /// The agent whose code made it, as the interpreter's protocol names it.
    pub agent: String,
    /// What failed: its transport, its deadline, a cancel; `None` for a call
    /// abandoned without saying.
    pub failure: Option<crate::error::McpFailureKind>,
    /// Why it was told to stop, when it was.
    pub reason: Option<ServiceReason>,
}

/// An external channel at the close: what its window still held, what its
/// backend had not answered, and what it had not acknowledged. Nothing the
/// close finds unread is taken: each item stays the backend's to deliver again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ChannelClose {
    /// The channel.
    pub channel: String,
    /// The agent that held it at the close, as the interpreter's protocol
    /// names it, or `None` when no agent did.
    pub holder: Option<String>,
    /// Each item left unread in its window, by the id the session's owner gave
    /// it, in the order it arrived.
    pub unread: Vec<String>,
    /// Each send whose outcome came after admission closed -- one its backend
    /// held then, one made after -- and that outcome: an `uncertain` one makes
    /// the verdict [`Verdict::StoppedWithUnknown`].
    pub sends: Vec<SendAtClose>,
    /// Each item its holder received whose notice the backend had not
    /// acknowledged by the end of the drain, by the owner's item id.
    pub unacknowledged: Vec<String>,
    /// Each request on it -- inbound or outbound -- that ended after admission
    /// closed, or that nothing ended, and how, in the order each ended.
    pub requests: Vec<ChannelRequestAtClose>,
    /// Each message whose send was uncertain when admission closed, in the
    /// order each was sent, and the first answer since that says whether its
    /// backend took it: to its holder's own question, still running at the
    /// close, or to the one the drain asks, with
    /// [`ChannelBackend::resolve_send`](super::ChannelBackend::resolve_send),
    /// of each no answer has settled. Its holder was told it was uncertain,
    /// so one still uncertain leaves the verdict as it is.
    pub uncertain: Vec<UncertainAtClose>,
}

/// A request on an external channel that ended after admission closed: an
/// inbound one its holder had not answered, ended `closed` and its backend
/// told so through [`ChannelBackend::settled`](super::ChannelBackend::settled);
/// an outbound one outstanding, whose handle raised `SessionClosing` and whose
/// backend was asked through
/// [`ChannelBackend::withdrawn`](super::ChannelBackend::withdrawn) to withdraw
/// it. One the interpreter's death left with no end is `terminated`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ChannelRequestAtClose {
    /// The request.
    pub request: AgentRequestId,
    /// Which way it went.
    pub direction: super::Direction,
    /// The id the session's owner gave an inbound request.
    pub item: Option<String>,
    /// How it ended.
    pub end: RequestEnd,
    /// Whether its backend answered what it was told of the end -- the
    /// notice, or the withdrawal -- by the end of the drain.
    pub acknowledged: bool,
}

/// A send on an external channel whose outcome came after admission closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SendAtClose {
    /// The id OutRig gave the item, which its backend was given.
    pub item: MessageId,
    /// The agent that sent it, as the interpreter's protocol names it.
    pub agent: String,
    /// What became of it.
    pub outcome: ItemOutcome,
    /// Why, for any outcome but `accepted`.
    pub reason: Option<String>,
}

/// A message whose send on an external channel was uncertain when admission
/// closed, and what its backend has said of it since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct UncertainAtClose {
    /// The id OutRig gave the item, which its backend was given.
    pub item: MessageId,
    /// The agent that sent it, as the interpreter's protocol names it.
    pub agent: String,
    /// What became of it: `accepted`, `not_accepted`, or still `uncertain`.
    pub outcome: ItemOutcome,
    /// Why, for any outcome but `accepted`.
    pub reason: Option<String>,
    /// The backend's reference for it, when it accepted it and gave one.
    pub reference: Option<String>,
}

/// A request an agent made of a child -- a submission, or a request on one of
/// the child's channels -- open when admission closed. The close ends it
/// `closed`, unless an answer reached it first; one the interpreter's death
/// left with no end is `terminated`. Its events say the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RequestOutcome {
    /// The request, as its `agent.request.sent` numbered it.
    pub request: AgentRequestId,
    /// The child it was made of, as the interpreter's protocol names it. For a suspended
    /// external outbound request, `backend`; for an unclaimed inbound request, `unattached`.
    pub child: String,
    /// The channel it was sent on, or `None` for a submission.
    pub channel: Option<String>,
    /// How it ended.
    pub outcome: RequestEnd,
}

/// One execution running when admission closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ExecutionOutcome {
    /// The execution, as its `exec.submitted` numbered it.
    #[serde(rename = "execid")]
    pub id: ExecId,
    /// How it ended.
    pub status: ExecutionStatus,
}

/// How an execution ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ExecutionStatus {
    /// Its result arrived: it ran to completion.
    Ok,
    /// Its result arrived: it raised.
    Error,
    /// No result arrived. It was cut off, by the container stopping or the
    /// interpreter exiting, and what it did may or may not have happened.
    Unknown,
}

/// What a report adds up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Verdict {
    /// Everything stopped, and every outcome is known: the stop is clean.
    Clean,
    /// Everything stopped, and some execution, hosted call or service call
    /// was cut off, or some MCP call may have reached its server unanswered.
    /// Its outcome is unknown, never failed: its effect may stand.
    StoppedWithUnknown,
    /// Something could not be confirmed stopped. The stop is not clean, and
    /// what the session ran on should not be reused.
    NotProvenStopped,
}

/// How the session's events reached its subscribers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct EventDelivery {
    /// The id of the last event published.
    pub last_sequence: u64,
    /// How many events each subscription lost, in the order they were made.
    pub missed: Vec<u64>,
    /// What `events.jsonl` did not get, when the session recorded one and it
    /// missed anything.
    pub log: Option<LogLoss>,
}

/// Events the session's log did not get.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct LogLoss {
    /// The `events.jsonl` the session recorded to.
    #[serde(serialize_with = "lossy")]
    pub path: PathBuf,
    /// How many events it did not get.
    pub records: u64,
    /// Why the first was lost.
    pub first: String,
    /// When the writer could not prove its rollback: why the file may hold a
    /// partial record.
    pub integrity: Option<String>,
}

/// A path as text, any byte that is not UTF-8 replaced: a report's path is for reading.
fn lossy<S: serde::Serializer>(path: &std::path::Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

impl fmt::Display for LogLoss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} agent event(s) could not be written to {}; the first was lost because: {}",
            self.records,
            self.path.display(),
            self.first
        )?;
        if let Some(why) = &self.integrity {
            write!(
                f,
                "\n  and the log may hold a partial record that could not be removed: {why}"
            )?;
        }
        Ok(())
    }
}
