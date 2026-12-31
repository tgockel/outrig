//! An advisory read of the session, not a preparation or a save.

use std::future::Future;
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

use super::Roster;
use super::event::{ExecId, Operation, RequestId, ServiceCallId, ServiceKind};
use super::mcp::{McpServiceOutcome, McpWriter};
use super::roster::{AgentKind, Parent, RosterState};
use super::stop::AgentState;
use serde::Serialize;
use serde_json::{Value, json};

/// The one fixed opening of an advisory round; never a preparation request.
pub(crate) const CONSULT_OPENING: &str = concat!(
    "the session's owner asks how costly it would be to interrupt you now and restore you ",
    "later in a new interpreter: what would you have to save or prepare first, how long would ",
    "getting back to this point take, and how sure are you? Answer in your reply. This is a ",
    "question only: nothing is being saved, nothing will restart because of your answer, and ",
    "your work is not affected",
);

/// How long the owner will wait for facts requiring a kernel to answer.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct AssessOptions {
    /// Maximum total time spent waiting for an assessment, capped at 60 seconds. A larger
    /// duration, including `Duration::MAX`, is clamped rather than overflowing an instant.
    pub deadline: Duration,
    /// Invoke the optional application hook on each agent that has an instance.
    pub hook: bool,
    /// Pay for one advisory model round on the primary, or each root when none exists.
    pub consult: bool,
}

impl Default for AssessOptions {
    fn default() -> Self {
        Self {
            deadline: Duration::from_secs(2),
            hook: false,
            consult: false,
        }
    }
}

/// A fact that could not be read is not inferred from older observations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fact<T> {
    /// Read from its authority.
    Present(T),
    /// The authority was not available; the reason says why.
    Unavailable {
        /// Why the authority could not be read.
        why: String,
    },
    /// It did not answer before the assessment's deadline.
    TimedOut,
}

/// One channel's positions as counted by the interpreter's kernel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ChannelCount {
    /// The channel's name.
    pub channel: String,
    /// Messages delivered to this channel, read or not.
    pub delivered: u64,
    /// Messages waiting unread.
    pub unread: usize,
}

/// The names of background tasks on one agent's Python event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoopTasks {
    /// The agent whose kernel was asked.
    pub agent: String,
    /// Task names, or why they could not be read.
    pub tasks: Fact<Vec<String>>,
    /// Number of additional tasks past those named, if known.
    pub more: Option<usize>,
    /// Channel positions on this kernel, or why they could not be read.
    pub channels: Fact<Vec<ChannelCount>>,
    /// The optional application result when requested; `Present(None)` for no custom context.
    pub application: Option<Fact<Option<Value>>>,
    /// Whether an application hook was confirmed to run; `None` if the loop did not answer.
    pub hook_ran: Option<bool>,
}

/// A request the registry holds for a child, by channel and stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ChildRequest {
    /// The child that holds it.
    pub agent: String,
    /// Its channel; `None` for a work submission.
    pub channel: Option<String>,
    /// Its id in the interpreter's request sequence.
    pub id: u64,
    /// `unread`, `queued`, or `taken`.
    pub position: &'static str,
}

/// One hosted call admitted by a relay that has not ended yet.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HostedInFlight {
    /// The session-wide id assigned when the call arrived.
    pub id: RequestId,
    /// The agent that made it.
    pub agent: String,
    /// The binding or live object it was sent to.
    pub binding: String,
    /// True for a host program's live object, false for a factory binding.
    pub live: bool,
    /// The boundary operation.
    pub operation: Operation,
    /// The member it calls or reads, when any.
    pub member: Option<String>,
    /// Descriptive target when a call invokes a previously fetched method.
    pub target: Option<String>,
    /// Whether the serving endpoint has reported dispatch.
    pub dispatched: bool,
}

/// Text from an agent's optional advisory model round; not a verified blocker.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Advice {
    /// The agent consulted.
    pub agent: String,
    /// The reply or why none arrived before the deadline.
    pub text: Fact<String>,
}

/// One service call still held by the host, dispatched or waiting behind a hold.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ServiceInFlight {
    /// The session-wide call id.
    pub id: ServiceCallId,
    /// The agent making the call.
    pub agent: String,
    /// The service and its method.
    pub service: String,
    /// The method invoked.
    pub method: String,
    /// MCP or an owner-provided Rust service, when known.
    pub kind: Option<ServiceKind>,
    /// Whether the call has been handed to the service.
    pub dispatched: bool,
}

/// A snapshot of facts the host knows, and (when requested) advice. Reading it never saves state.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Assessment {
    /// Last event published before the facts were read.
    pub sequence: u64,
    /// Wall-clock time of the read.
    pub at: SystemTime,
    /// The registry's one-lock read of the agents.
    pub roster: Roster,
    /// Each non-ended request, read from the child registry.
    pub child_requests: Vec<ChildRequest>,
    /// Each kernel slot occupied at the read, named by agent and execution id.
    pub slots: Vec<(String, ExecId)>,
    /// Calls admitted by the session's hosted relays and not yet ended.
    pub hosted: Vec<HostedInFlight>,
    /// In-flight calls of MCP and other services.
    pub services: Vec<ServiceInFlight>,
    /// Every declared MCP service's startup outcome, and each one known able to write.
    pub mcp: Vec<(String, McpServiceOutcome)>,
    /// Live objects the host program injected, by binding name, even when idle.
    pub live_objects: Vec<String>,
    /// MCP placements that may be writing, with their declared write scope.
    pub mcp_writers: Vec<McpWriter>,
    /// The bindings process and observed members of its group, or why the probe failed.
    pub bindings_group: Fact<Option<Vec<String>>>,
    /// A bounded question to each agent's Python event loop.
    pub loops: Vec<LoopTasks>,
    /// The standing explicit selection, including its latest mutation/review time.
    pub designation: Fact<Value>,
    /// The latest acknowledged save, if any.
    pub last_save: Fact<Value>,
    /// Time from checkpoint load through installation in this session; absent on a fresh start.
    pub last_restoration: Option<Duration>,
    /// Last cadence attempt, including delay or failed publication; unavailable when disabled.
    pub cadence: Fact<Value>,
    /// The model's advice, if requested; not a verified fact.
    pub advice: Vec<Advice>,
}

/// The owner protocol's JSON representation, including the roster's detailed states.
impl Assessment {
    pub(crate) fn json(&self) -> Value {
        let agents: Vec<_> = self.roster.agents.iter().map(|row| {
            let kind = match &row.kind {
                AgentKind::Primary => json!({"kind": "primary"}),
                AgentKind::Root { class } => json!({"kind": "root", "class": class}),
                AgentKind::Request { class } => json!({"kind": "request", "class": class}),
                AgentKind::Work => json!({"kind": "work"}),
            };
            let parent = match &row.parent {
                None => Value::Null,
                Some(Parent::Owner) => json!({"kind": "owner"}),
                Some(Parent::Agent(id)) => json!({"kind": "agent", "id": id}),
            };
            let state = match &row.state {
                None => Value::Null,
                Some(RosterState::Agent(state)) => state_json(state),
                Some(RosterState::Releasing) => json!({"state": "releasing"}),
                Some(RosterState::Wedged) => json!({"state": "wedged"}),
            };
            json!({"id": row.id, "kind": kind, "name": row.name, "parent": parent,
                "depth": row.depth, "state": state, "last_stop": row.last_stop.as_ref().map(state_json),
                "model": row.model, "member": row.member,
                "outstanding": row.outstanding.map(|o| json!({
                    "unread": o.unread, "queued": o.queued, "taken": o.taken}))})
        }).collect();
        let loops: Vec<_> = self.loops.iter().map(|row| json!({
            "agent": row.agent, "tasks": fact(&row.tasks), "more": row.more,
            "channels": fact(&row.channels), "application": row.application.as_ref().map(fact),
            "hook_ran": row.hook_ran,
        })).collect();
        json!({"sequence": self.sequence, "at": timestamp(self.at),
            "roster": {"seq": self.roster.seq, "agents": agents},
            "child_requests": self.child_requests,
            "slots": self.slots.iter().map(|(agent, id)| json!({"agent": agent, "id": id.get()})).collect::<Vec<_>>(),
            "services": self.services.iter().map(|call| json!({
                "id": call.id.get(), "agent": call.agent, "service": call.service,
                "method": call.method, "kind": call.kind, "dispatched": call.dispatched,
            })).collect::<Vec<_>>(),
            "mcp": self.mcp.iter().map(|(name, outcome)| json!({
                "service": name, "outcome": outcome,
            })).collect::<Vec<_>>(),
            "mcp_writers": self.mcp_writers.iter().map(|writer| json!({
                "service": writer.service, "placement": writer.placement,
                "pauseable": writer.can_pause(),
                "writes": writer.writes,
            })).collect::<Vec<_>>(),
            "bindings_group": fact(&self.bindings_group),
            "live_objects": self.live_objects,
            "designation": fact(&self.designation),
            "last_save": fact(&self.last_save),
            "last_restoration": self.last_restoration,
            "cadence": fact(&self.cadence),
            "hosted": self.hosted.iter().map(|call| json!({"id": call.id.get(),
                "agent": call.agent, "binding": call.binding, "live": call.live,
                "operation": call.operation, "member": call.member, "target": call.target,
                "dispatched": call.dispatched})).collect::<Vec<_>>(),
            "loops": loops, "advice": self.advice.iter().map(|a| json!({"agent": a.agent, "text": fact(&a.text)})).collect::<Vec<_>>()})
    }
}

fn timestamp(time: SystemTime) -> Option<f64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

fn fact<T: Serialize>(value: &Fact<T>) -> Value {
    match value {
        Fact::Present(value) => json!({"status": "present", "value": value}),
        Fact::Unavailable { why } => json!({"status": "unavailable", "why": why}),
        Fact::TimedOut => json!({"status": "timed_out"}),
    }
}

fn state_json(state: &AgentState) -> Value {
    match state {
        AgentState::Launching => json!({"state": "launching"}),
        AgentState::Running { round } => json!({"state": "running", "round": round}),
        AgentState::Unavailable {
            error,
            class,
            since,
            next_attempt,
            round,
            attempt,
        } => json!({"state": "unavailable", "error": error, "class": class,
                "since": timestamp(*since), "next_attempt": timestamp(*next_attempt),
                "round": round, "attempt": attempt.map(|id| id.get())}),
        AgentState::Idle { round } => json!({"state": "idle", "round": round}),
        AgentState::Refused { round, attempt } => json!({"state": "refused", "round": round,
            "attempt": attempt.map(|id| id.get())}),
        AgentState::Failed {
            error,
            class,
            round,
            attempt,
        } => json!({"state": "failed",
            "error": error, "class": class, "round": round,
            "attempt": attempt.map(|id| id.get())}),
        AgentState::LimitReached {
            spent,
            limit,
            round,
        } => json!({"state": "limit_reached",
            "spent": spent, "limit": limit, "round": round}),
        AgentState::Released => json!({"state": "released"}),
        AgentState::Cancelled => json!({"state": "cancelled"}),
        AgentState::Terminated => json!({"state": "terminated"}),
    }
}

/// Race a read against the shared deadline and the admission close, never guessing its result.
pub(crate) async fn bounded<F: Future>(
    close: &CancellationToken,
    end: tokio::time::Instant,
    read: F,
) -> Result<F::Output, Fact<()>> {
    tokio::select! {
        biased;
        () = close.cancelled() => Err(Fact::Unavailable { why: "the session is closing".into() }),
        read = tokio::time::timeout_at(end, read) => read.map_err(|_| Fact::TimedOut),
    }
}

/// Preserve the reason a read did not answer when changing the fact's value type.
pub(crate) fn missing<T>(fact: Fact<()>) -> Fact<T> {
    match fact {
        Fact::Unavailable { why } => Fact::Unavailable { why },
        Fact::TimedOut => Fact::TimedOut,
        Fact::Present(()) => unreachable!("a present result was not missing"),
    }
}
