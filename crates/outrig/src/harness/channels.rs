//! External channels: channels whose far end is a backend the session's owner
//! supplies, rather than the user or another agent.
//!
//! The owner declares each on [`SessionBuilder::channel`](super::SessionBuilder::channel) with a
//! [`ChannelDefinition`] -- its name, what crosses it each way, how many items it holds unread,
//! what an arrival does -- and the [`ChannelBackend`] at its far end: the owner's own messaging,
//! which routes, stores and identifies what crosses. One agent holds the channel, as
//! `runtime.channels[name]`: the primary agent, when the session has one the harness built, or the
//! agent whose facility dict names it ([`Facility::channel`](super::Facility::channel)).
//!
//! OutRig owns the local queue -- a window over the backend's durable one, which the owner paces
//! by pushing into it with [`Channel::deliver`] -- the announcement to the model by name and
//! count, the wake of a `runtime.wait`, the delivery ids, and the consumed position: an item is
//! reported to [`ChannelBackend::consumed`] once its holder's code receives it, and never when it
//! is merely queued. What the holder sends goes to [`ChannelBackend::send`], each item under an id
//! OutRig gives it, and its `send` returns once the backend has taken it, or raises saying why
//! not -- not taken, so a retry is safe; or not known, so a retry may repeat it.
//!
//! The backend is reached only from here: it is no binding, no global, nothing in the
//! interpreter, and no agent can name it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::event::{
    AgentRequestId, ExecId, ItemOutcome, MessageId, Payload, RequestEnd, Resolved, Subject,
};
use super::lifecycle::Lifecycle;
use super::registry::{
    ChannelSnapshot, InboundItem, OutboundState, OutstandingRequest, Positions, ReceivedRequest,
    SentInRound, UncertainItem,
};
use super::report::{ChannelClose, ChannelRequestAtClose, SendAtClose, UncertainAtClose};
use super::skills::Catalog;
use super::stop::{ROUNDS_KEPT, RoundSend};
use crate::agent::orientation::ExternalText;
use crate::events::Events;
use crate::python::host::{
    Counts, Interpreter, InterpreterError, MESSAGE_MAX, PostRefusal, Posted,
};
use crate::python::hosted::ToInterpreter;

/// What a [`ChannelBackend`]'s methods return: a future of their answer, which
/// OutRig gives up on past the channel's [`ChannelDefinition::call_timeout`].
pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The far end of an external channel: the session owner's own messaging.
///
/// OutRig calls it for every item the holder sends and every item the holder
/// receives, and never the other way: what arrives for the holder, the owner
/// pushes through [`Channel::deliver`]. Each call runs on the session's tokio
/// runtime, at most eight at once per channel whatever their kind, and is
/// dropped -- its future never polled again -- once it has run past the
/// channel's [`ChannelDefinition::call_timeout`]: a send dropped so is
/// [`ItemOutcome::Uncertain`].
pub trait ChannelBackend: Send + Sync + 'static {
    /// The holder sent `item`: take it durably and say so, with a reference
    /// of the backend's own if it has one; or say it was not taken, so
    /// sending it again is safe; or that it is not known whether it was.
    fn send(&self, item: Outbound) -> BackendFuture<'_, SendAnswer>;

    /// The holder's code received the item `notice` names. Called once per
    /// item, in the order they were received, and again after an error until
    /// it returns `Ok`, while the session lasts: treat it as idempotent per
    /// item.
    fn consumed(&self, notice: Consumed) -> BackendFuture<'_, io::Result<()>>;

    /// A request on a request channel ended as `notice` says, or an answer to
    /// one that had ended was refused, which changed nothing. Called once for
    /// each end of an inbound request -- the one path by which its requester
    /// learns the outcome -- and for each end of an outbound request the
    /// backend did not give itself: a reply that did not fit, or the channel's
    /// close, told once the request's [`send`](Self::send) has answered, and
    /// only if it took the request. In order with the channel's
    /// [`consumed`](Self::consumed) notices, and again after an error until it
    /// returns `Ok`, while the session lasts: treat it as idempotent per
    /// request. Acknowledge a notice of a request with no record here as well
    /// -- one whose send answered uncertain and was never kept: an error asks
    /// for the notice again, and holds back every later one on the channel
    /// until the session's drain ends.
    fn settled(&self, notice: Settled) -> BackendFuture<'_, io::Result<()>>;

    /// The holder's side ended outbound request `withdrawal` names -- its code
    /// cancelled it, its holder was released, or the session slept or closed -- and
    /// asks the backend to withdraw it: answer [`WithdrawAnswer::Withdrawn`],
    /// or the reply or failure already recorded, which the request then
    /// settles with instead; a request with no record here is answered
    /// withdrawn. Called at most once per request, and only once the request's
    /// [`send`](Self::send) has answered that it took the request, or may
    /// have: a holder released, or a session closed, after its code cancelled
    /// the request asks nothing more. What withdrawing does at the request's
    /// peer is the backend's. A call that does not answer within the
    /// channel's [`ChannelDefinition::call_timeout`] leaves the request
    /// `uncertain`, and is not made again.
    fn withdrawn(&self, withdrawal: Withdrawal) -> BackendFuture<'_, io::Result<WithdrawAnswer>>;

    /// What became of the item `query` names, whose send answered uncertain or
    /// ran past its bound: answer from the backend's durable record --
    /// [`SendAnswer::Accepted`], with the reference it took the item under,
    /// [`SendAnswer::NotAccepted`], or [`SendAnswer::Uncertain`] when it cannot
    /// tell either.
    ///
    /// OutRig asks once as a send answers uncertain, before the holder's code
    /// is told; again each time that code asks with `resolve`; and once in the
    /// session's drain for a message still uncertain at the close. It never
    /// sends the item again: an uncertain item is resolved by its identity. A
    /// call that does not answer within the channel's
    /// [`ChannelDefinition::call_timeout`] leaves it uncertain.
    fn resolve_send(&self, query: Query) -> BackendFuture<'_, SendAnswer>;

    /// What became of the withdrawal of the outbound request `query` names,
    /// which [`withdrawn`](Self::withdrawn) did not answer in time: answer from
    /// the backend's durable record as `withdrawn` would have --
    /// [`WithdrawAnswer::Withdrawn`], or the reply or failure it recorded --
    /// which the request then settles with. An error, or no answer within the
    /// channel's [`ChannelDefinition::call_timeout`], leaves it uncertain.
    /// Asked only when the holder's code asks with `resolve`.
    fn resolve_withdrawal(&self, query: Query) -> BackendFuture<'_, io::Result<WithdrawAnswer>>;

    /// The channel's prefix positions and sparse per-item receipts, as `positions`
    /// gives them. Stable saved delivery IDs can arrive after newer ones, so a
    /// consumed or acknowledged item beyond an unread gap does not advance a prefix.
    /// Handed over at a cut so the backend knows which identities to deliver again
    /// after resume -- those unread, and those consumed and never acknowledged --
    /// and which it may discard. Sparse acknowledgement receipts are authoritative
    /// even when they are beyond the acknowledged prefix.
    fn positions(&self, positions: Positions) -> BackendFuture<'_, io::Result<()>>;
}

/// What an external channel is, fixed for the session: given with its backend
/// to [`SessionBuilder::channel`](super::SessionBuilder::channel).
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelDefinition {
    name: String,
    kind: ChannelKind,
    receives: Contract,
    sends: Contract,
    bound: usize,
    wake: Wake,
    description: String,
    call_timeout: Duration,
    initial: Vec<Inbound>,
    reference: Option<String>,
}

/// The most items a channel holds unread, and its default bound.
pub const CHANNEL_BOUND_MAX: usize = 256;

/// How long a backend's method has to answer, unless the definition says.
/// This is a channel default, independent of the skill-source call bounds.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How many of one channel's calls its backend is given at once: its sends,
/// notices and withdrawals together.
const CALLS_MAX: usize = 8;

/// How long the interpreter has to say whether it queued an item: it answers
/// on its reader thread, checking the body against the channel's type.
const POST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a consumed notice the backend refused waits before it is sent
/// again, at first and at most.
const NOTICE_RETRY_FIRST: Duration = Duration::from_millis(100);
const NOTICE_RETRY_MAX: Duration = Duration::from_secs(5);

/// How the event log names an external channel's far end.
const BACKEND_END: &str = "backend";

/// Why a call of a backend has no answer once the session's drain has ended.
const DRAINED: &str = "the session's drain ended before the backend answered";

impl ChannelDefinition {
    /// The name the channel's holder reaches it by.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// A channel named `name` -- the holder's `runtime.channels` key -- that
    /// carries text both ways, holds up to [`CHANNEL_BOUND_MAX`] items unread,
    /// and wakes its holder.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: ChannelKind::Plain,
            receives: Contract::Text,
            sends: Contract::Text,
            bound: CHANNEL_BOUND_MAX,
            wake: Wake::Wake,
            description: String::new(),
            call_timeout: DEFAULT_CALL_TIMEOUT,
            initial: Vec::new(),
            reference: None,
        }
    }

    /// What the channel carries: messages, by default, or requests one way.
    /// A request channel's contracts are the holder's still: an inbound one
    /// receives requests and sends their replies, and an outbound one sends
    /// requests and receives their replies.
    #[must_use]
    pub fn kind(mut self, kind: ChannelKind) -> Self {
        self.kind = kind;
        self
    }

    /// What may arrive for the holder.
    #[must_use]
    pub fn receives(mut self, contract: Contract) -> Self {
        self.receives = contract;
        self
    }

    /// What the holder may send.
    #[must_use]
    pub fn sends(mut self, contract: Contract) -> Self {
        self.sends = contract;
        self
    }

    /// How many items the channel holds unread, 1 to [`CHANNEL_BOUND_MAX`]: a
    /// push past it is refused [`DeliverError::Full`]. On an inbound request
    /// channel, how many requests it holds unsettled -- unread, or received and
    /// unanswered; on an outbound one, how many its holder has outstanding, past
    /// which its `request` raises `outrig.AgentLimitReached`.
    #[must_use]
    pub fn bound(mut self, bound: usize) -> Self {
        self.bound = bound;
        self
    }

    /// What an arrival does. On an inbound request channel it decides only
    /// whether an arrival ends a `runtime.wait`: every request is announced,
    /// and opens a round for a holder at rest. Nothing arrives on an outbound
    /// one.
    #[must_use]
    pub fn wake(mut self, wake: Wake) -> Self {
        self.wake = wake;
        self
    }

    /// What the channel is for, which the holder's instructions carry.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// How long each call of this channel's backend may run before OutRig gives
    /// up on it, [`DEFAULT_CALL_TIMEOUT`] by default. The wait for one of the
    /// channel's eight concurrent calls is not counted. Sends, consumed and
    /// settled notices, and withdrawals all use this timeout.
    ///
    /// Choose a bound that allows the backend's durable writes to finish: a
    /// timed-out send is uncertain, not safely retryable. Timing out a notice
    /// retries it; timing out a withdrawal leaves the request uncertain. The
    /// session's close drain may end a call sooner. Other channels keep their
    /// own bounds even when they share this backend; skill-source bounds are
    /// independent.
    #[must_use]
    pub fn call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// An item the channel holds from the start, before any agent holds it:
    /// pushed, in the order given, as the session starts and before any agent
    /// is built, as [`Channel::deliver`] pushes one -- so the agent built to
    /// hold the channel finds it waiting as its first round opens, and
    /// receives it as it does every later item. One the channel refuses fails
    /// the start.
    #[must_use]
    pub fn deliver(mut self, item: Inbound) -> Self {
        self.initial.push(item);
        self
    }

    /// The backend's own reference for the channel, which OutRig never reads
    /// and gives back in the channel's [`ChannelSnapshot`].
    #[must_use]
    pub fn reference(mut self, reference: impl Into<String>) -> Self {
        self.reference = Some(reference.into());
        self
    }

    /// Why the definition cannot be declared, if it cannot: its bound, or a
    /// typed contract that names no `module:Name`, or one in a session with no
    /// application code to name it in.
    pub(crate) fn problem(&self, application: bool) -> Option<String> {
        if self.bound == 0 || self.bound > CHANNEL_BOUND_MAX {
            return Some(format!(
                "its bound is {}, and must be 1 to {CHANNEL_BOUND_MAX}",
                self.bound
            ));
        }
        for contract in [&self.receives, &self.sends] {
            if matches!(self.kind, ChannelKind::Request(_)) && *contract == Contract::Nothing {
                return Some(
                    "it carries requests, so it carries something each way: a request and its \
                     reply"
                        .to_string(),
                );
            }
            if let Contract::Typed(path) = contract {
                let (module, name) = path.split_once(':').unwrap_or_default();
                if module.is_empty() || name.is_empty() {
                    return Some(format!("its type {path:?} is not given as module:Name"));
                }
                if !application && !matches!(path.as_str(), "outrig:Question" | "outrig:Answer") {
                    return Some(format!(
                        "its type {path} names application code, and the session has none"
                    ));
                }
            }
        }
        None
    }

    /// What the interpreter is told of it.
    fn entry(&self) -> Value {
        json!({
            "name": self.name,
            "kind": self.kind.to_string(),
            "direction": self.kind.direction().map(|direction| direction.to_string()),
            "receives": self.receives.line(),
            "sends": self.sends.line(),
            "bound": self.bound,
            "wake": self.wake.to_string(),
            "description": self.description,
        })
    }
}

/// What kind of channel a definition declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ChannelKind {
    /// Messages, each owing nothing, either way.
    #[default]
    Plain,
    /// Requests, each owing one reply, going one way: each ends once, and the
    /// backend's record and what the agent saw agree on how.
    Request(Direction),
}

impl ChannelKind {
    /// Which way a request channel's requests go.
    pub fn direction(self) -> Option<Direction> {
        match self {
            Self::Plain => None,
            Self::Request(direction) => Some(direction),
        }
    }
}

impl fmt::Display for ChannelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Plain => "plain",
            Self::Request(_) => "request",
        })
    }
}

/// Which way a request channel's requests go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Direction {
    /// The backend requests and the holder replies: the owner pushes each
    /// request with [`Inbound::request`], the holder's code takes it with
    /// `receive()` and answers it with `reply` or `fail`, and
    /// [`ChannelBackend::settled`] hears how it ended.
    Inbound,
    /// The holder requests and the backend replies: the holder's code asks
    /// with `request(body)`, which hands the request to
    /// [`ChannelBackend::send`] and returns a handle, and the owner settles
    /// it with [`Channel::settle`].
    Outbound,
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Inbound => "inbound",
            Self::Outbound => "outbound",
        })
    }
}

/// What may cross a channel one way.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Contract {
    /// A string.
    Text,
    /// Any JSON value: a body the backend owns the shape of, which the agent's
    /// code reads as the `dict`, `list` or scalar it decodes to.
    Json,
    /// A type in the session's application code, named `module:Name`, which
    /// the agent's code reads as an instance of it: a JSON value the type's
    /// schema describes, checked as it arrives and built as it is received.
    Typed(String),
    /// Nothing: the channel carries nothing this way.
    Nothing,
}

impl Contract {
    fn line(&self) -> Value {
        match self {
            Self::Text => json!("text"),
            Self::Json => json!("json"),
            Self::Nothing => json!("nothing"),
            Self::Typed(path) => json!({"typed": path}),
        }
    }
}

impl fmt::Display for Contract {
    /// As the holder's instructions and the event log say it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text => f.write_str("str"),
            Self::Json => f.write_str("JSON"),
            Self::Typed(path) => f.write_str(path),
            Self::Nothing => f.write_str("nothing"),
        }
    }
}

/// What an arrival on a channel does for its holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Wake {
    /// It ends a `runtime.wait` with `MessageAvailable`, is announced, and
    /// opens a round for a holder at rest: what the `user` channel does.
    #[default]
    Wake,
    /// It is announced, and opens a round for a holder at rest, but ends no
    /// wait.
    Announce,
    /// Nothing: the holder's code reads the channel when it chooses.
    Silent,
}

impl fmt::Display for Wake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Wake => "wake",
            Self::Announce => "announce",
            Self::Silent => "silent",
        })
    }
}

/// An item the session's owner pushes on a channel, for its holder.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Inbound {
    /// The id the backend's store gives it, by which OutRig tells a repeat.
    pub item: String,
    /// Who sent it, as the backend identifies them: what the holder's code
    /// reads as `delivery.sender`.
    pub sender: String,
    /// What it is.
    pub kind: ItemKind,
    /// The item itself, as the channel's contract has it.
    pub body: Value,
    /// An id it answers or follows, if any: what the holder's code reads as
    /// `delivery.correlation`.
    pub correlation: Option<String>,
    /// The backend's own reference for it, which OutRig never reads and gives
    /// back with the item's [`Consumed`] or [`Settled`] notice.
    pub reference: Option<String>,
    /// A skill of the session's it asks the holder to run, as a `/name` on the
    /// user channel does: what the holder's code reads as `delivery.skill`.
    pub skill: Option<String>,
}

impl Inbound {
    /// A message, `item` by the backend's id, from `sender`.
    pub fn message(item: impl Into<String>, sender: impl Into<String>, body: Value) -> Self {
        Self {
            item: item.into(),
            sender: sender.into(),
            kind: ItemKind::Message,
            body,
            correlation: None,
            reference: None,
            skill: None,
        }
    }

    /// A request, `item` by the backend's id, from `sender`, for an inbound
    /// request channel's holder to answer.
    pub fn request(item: impl Into<String>, sender: impl Into<String>, body: Value) -> Self {
        Self::message(item, sender, body).kind(ItemKind::Request)
    }

    /// The item as `kind`.
    #[must_use]
    pub fn kind(mut self, kind: ItemKind) -> Self {
        self.kind = kind;
        self
    }

    /// The item, answering or following `correlation`.
    #[must_use]
    pub fn correlation(mut self, correlation: impl Into<String>) -> Self {
        self.correlation = Some(correlation.into());
        self
    }

    /// The item, with the backend's own `reference` for it.
    #[must_use]
    pub fn reference(mut self, reference: impl Into<String>) -> Self {
        self.reference = Some(reference.into());
        self
    }

    /// The item, asking its holder to run the session's skill `skill`.
    #[must_use]
    pub fn skill(mut self, skill: impl Into<String>) -> Self {
        self.skill = Some(skill.into());
        self
    }
}

/// What an item on a channel is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ItemKind {
    /// A message, which owes no reply.
    #[default]
    Message,
    /// A request, which owes one: only an inbound request channel takes it.
    Request,
}

impl fmt::Display for ItemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Message => "message",
            Self::Request => "request",
        })
    }
}

/// What [`Channel::deliver`] did with an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Delivered {
    /// It is queued for the holder, under `delivery`: what its code reads as
    /// `delivery.id`.
    Queued {
        /// The id OutRig delivers it under.
        delivery: DeliveryId,
    },
    /// The channel had taken an item of this id already, under `delivery`, and
    /// it is now at `position`: nothing more was queued.
    Repeat {
        /// The id OutRig delivered it under.
        delivery: DeliveryId,
        /// Where it is.
        position: Position,
    },
}

impl Delivered {
    /// The id the item was delivered under, the first time or this one.
    pub fn delivery(&self) -> DeliveryId {
        match self {
            Self::Queued { delivery } | Self::Repeat { delivery, .. } => *delivery,
        }
    }
}

/// The id OutRig delivered an item under: what the holder's code reads as
/// `delivery.id`, and every event about the item names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DeliveryId {
    /// A message's, which its `message.*` events carry.
    Message(MessageId),
    /// A request's: the session's id for it, which its `agent.request.*`
    /// events, its [`Settled`] notice and [`Channel::cancel`] name.
    Request(AgentRequestId),
}

impl fmt::Display for DeliveryId {
    /// The number, as the event log writes it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(id) => id.fmt(f),
            Self::Request(id) => id.fmt(f),
        }
    }
}

impl DeliveryId {
    /// A message's id, if it is one.
    pub fn message(self) -> Option<MessageId> {
        match self {
            Self::Message(id) => Some(id),
            Self::Request(_) => None,
        }
    }

    /// A request's id, if it is one.
    pub fn request(self) -> Option<AgentRequestId> {
        match self {
            Self::Request(id) => Some(id),
            Self::Message(_) => None,
        }
    }
}

/// Where an item a channel took is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Position {
    /// In the window, unread.
    Unread,
    /// Received by the holder's code; for a message, the backend has not yet
    /// acknowledged [`ChannelBackend::consumed`].
    Consumed,
    /// A request that has ended, the backend not yet having acknowledged
    /// [`ChannelBackend::settled`].
    Settled,
    /// Received, and acknowledged; for a request, ended, and its end
    /// acknowledged.
    Acknowledged,
}

/// Why [`Channel::deliver`] queued nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DeliverError {
    /// A continuation cut holds admission. Nothing was queued; retry after the cut.
    #[error("the session is paused for a continuation cut; retry after the cut")]
    Paused,
    /// The window holds its bound unread: deliver it later, once
    /// [`Channel::room`] resolves.
    #[error("the channel's window is full")]
    Full,
    /// The item is not what the channel's contract takes: each problem, with
    /// where in the body it is.
    #[error("the item is not what the channel takes: {}", .0.join("; "))]
    Contract(Vec<String>),
    /// The session declares no such channel.
    #[error("the session declares no channel {0:?}")]
    UnknownChannel(String),
    /// The channel was closed, or the session is closing: why.
    #[error("the channel is closed: {0}")]
    Closed(String),
    /// The item names a skill the session does not serve.
    #[error("unknown skill: the session serves no skill named {0:?}")]
    UnknownSkill(String),
    /// The interpreter did not say whether it queued it in time; it may have.
    /// Delivering it again is safe: a repeat is answered as one.
    #[error("the interpreter did not say in time whether it queued the item")]
    Unanswered,
}

/// An item the holder sent, as its backend is given it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Outbound {
    /// The channel it was sent on.
    pub channel: String,
    /// The id OutRig gave it, the same on every call about it.
    pub item: MessageId,
    /// What it is.
    pub kind: ItemKind,
    /// For a request, the session's id for it: what [`Channel::settle`] and
    /// [`ChannelBackend::withdrawn`] name it by.
    pub request: Option<AgentRequestId>,
    /// Assigned display id for a question; the request id remains the settlement handle.
    pub question_id: Option<String>,
    /// The type the channel's contract gives it: `str`, `JSON`, or a
    /// `module:Name`.
    pub body_type: String,
    /// The agent that sent it, as the interpreter's protocol names it.
    pub sender: String,
    /// For an escalated question, originating asker followed by intermediary agents.
    pub chain: Vec<String>,
    /// An id it answers or follows, if any.
    pub correlation: Option<String>,
    /// The backend's reference for it, if one is already known.
    pub reference: Option<String>,
    /// The item itself.
    pub body: Value,
}

/// What a backend says of an item the holder sent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SendAnswer {
    /// It took the item durably, under its own `reference` if it gives one:
    /// on its way, not yet processed.
    Accepted {
        /// The backend's reference for it, which OutRig never reads.
        reference: Option<String>,
    },
    /// It did not take it, for `reason`: sending it again is safe.
    NotAccepted {
        /// Why.
        reason: String,
    },
    /// It cannot tell whether it took it, for `reason`.
    Uncertain {
        /// Why.
        reason: String,
    },
}

/// The notice that a holder's code received an item, as its backend is given
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Consumed {
    /// The channel.
    pub channel: String,
    /// The id the session's owner gave the item.
    pub item: String,
    /// The id OutRig delivered it under.
    pub delivery: MessageId,
    /// The backend's own reference for the item, as its push gave it.
    pub reference: Option<String>,
}

/// The notice that a request on a channel ended, or that an answer to one
/// that had ended was refused, as its backend is given it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Settled {
    /// The channel.
    pub channel: String,
    /// The session's id for the request.
    pub request: AgentRequestId,
    /// The id the session's owner gave an inbound request; `None` for an
    /// outbound one, which the backend knows by `request`.
    pub item: Option<String>,
    /// The backend's own reference for the request, as its push or its send's
    /// acceptance gave it.
    pub reference: Option<String>,
    /// How it ended.
    pub outcome: Settlement,
}

/// How a request on a channel ended, as its backend is told.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Settlement {
    /// Its holder's code replied: the reply, as JSON.
    Replied(Value),
    /// It failed, saying why: its holder's `fail(message)`, its replies
    /// refused past the attempt limit -- each problem named -- a request that
    /// could not be built, or an outbound request's reply that did not fit the
    /// channel's type.
    Failed(String),
    /// It was cancelled.
    Cancelled {
        /// Who cancelled it.
        by: CancelledBy,
        /// Why, as OutRig says it; empty for the owner's own cancel.
        reason: String,
    },
    /// The session sleeps; the backend retains the request for a later session.
    Suspended,
    /// The session closed with it open.
    Closed,
    /// Its holder was released with it open.
    Released,
    /// An answer came after it had ended, and was refused: nothing changed.
    Refused {
        /// How it had ended.
        ended: RequestEnd,
    },
}

/// Who cancelled a request on a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CancelledBy {
    /// The session's owner, with [`Channel::cancel`]: its requester gave up.
    Owner,
    /// OutRig: its holder's rounds left it unanswered after one that warned
    /// it would be, or the holder could make no further round -- the
    /// session's token budget spent, or its model-request limit reached.
    Host,
    /// The channel's peer: the owner closed the channel.
    Peer,
}

/// An outbound request the holder's side ended, as its backend is asked to
/// withdraw it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Withdrawal {
    /// The channel.
    pub channel: String,
    /// The session's id for the request.
    pub request: AgentRequestId,
    /// The id its send was given, as [`Outbound::item`].
    pub item: MessageId,
    /// The backend's reference for it, as the send's acceptance gave it.
    pub reference: Option<String>,
    /// Why it is withdrawn.
    pub end: WithdrawEnd,
}

/// Why an outbound request is withdrawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WithdrawEnd {
    /// The session sleeps; retain the durable request for a later session.
    Suspended,
    /// The holder's code cancelled it, and its handle settles on the answer.
    Cancelled,
    /// Its holder was released, or the session closed: the handle has ended
    /// already, and the answer changes it no more.
    Released,
}

/// What a backend says of an outbound request it was asked to withdraw.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum WithdrawAnswer {
    /// It is withdrawn.
    Withdrawn,
    /// It had been answered already, with this reply, as JSON.
    Replied(Value),
    /// It had failed already, saying why.
    Failed(String),
}

/// An operation on an item whose outcome OutRig could not tell, and so the
/// query that resolves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ChannelOperation {
    /// The item's [`ChannelBackend::send`]: did the backend take it? Resolved
    /// with [`ChannelBackend::resolve_send`].
    Send,
    /// An outbound request's [`ChannelBackend::withdrawn`]: was it withdrawn,
    /// or had it been answered? Resolved with
    /// [`ChannelBackend::resolve_withdrawal`].
    Withdrawal,
}

impl fmt::Display for ChannelOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Send => "send",
            Self::Withdrawal => "withdrawal",
        })
    }
}

/// An item, or an outbound request, whose outcome OutRig could not tell, as
/// its backend is asked to resolve it with [`ChannelBackend::resolve_send`]
/// or [`ChannelBackend::resolve_withdrawal`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Query {
    /// The channel.
    pub channel: String,
    /// The id OutRig gave the item, as its [`Outbound::item`].
    pub item: MessageId,
    /// For a request, the session's id for it, as its [`Outbound::request`].
    pub request: Option<AgentRequestId>,
    /// The backend's reference for it, if one is known.
    pub reference: Option<String>,
}

/// What a backend said became of an operation OutRig asked it to resolve: a
/// send's answer, a withdrawal's, or neither.
#[derive(Debug, Clone, PartialEq)]
enum Resolution {
    /// A send: the backend took the item, under its own `reference` if it
    /// gives one.
    Accepted { reference: Option<String> },
    /// A send: the backend did not take the item, so sending it again is safe.
    NotAccepted { reason: String },
    /// A withdrawal: the request is withdrawn.
    Withdrawn,
    /// A withdrawal: the request had been answered, with this reply, as JSON.
    Replied(Value),
    /// A withdrawal: the request had failed, saying why.
    Failed(String),
    /// The backend cannot tell either, for `reason`.
    Uncertain { reason: String },
}

impl From<SendAnswer> for Resolution {
    fn from(answer: SendAnswer) -> Self {
        match answer {
            SendAnswer::Accepted { reference } => Self::Accepted { reference },
            SendAnswer::NotAccepted { reason } => Self::NotAccepted { reason },
            SendAnswer::Uncertain { reason } => Self::Uncertain { reason },
        }
    }
}

impl From<WithdrawAnswer> for Resolution {
    fn from(answer: WithdrawAnswer) -> Self {
        match answer {
            WithdrawAnswer::Withdrawn => Self::Withdrawn,
            WithdrawAnswer::Replied(value) => Self::Replied(value),
            WithdrawAnswer::Failed(message) => Self::Failed(message),
        }
    }
}

impl Resolution {
    /// What it says, as its event and the holder's code are told it: the
    /// answer, why, and the backend's reference.
    fn parts(&self) -> (Resolved, Option<&str>, Option<&str>) {
        match self {
            Self::Accepted { reference } => (Resolved::Accepted, None, reference.as_deref()),
            Self::NotAccepted { reason } => (Resolved::NotAccepted, Some(reason), None),
            Self::Withdrawn => (Resolved::Withdrawn, None, None),
            Self::Replied(_) => (Resolved::Replied, None, None),
            Self::Failed(message) => (Resolved::Failed, Some(message), None),
            Self::Uncertain { reason } => (Resolved::Uncertain, Some(reason), None),
        }
    }

    /// It as the answer to a withdrawal it is, if it is one.
    fn withdraw_answer(&self) -> Option<WithdrawAnswer> {
        match self {
            Self::Withdrawn => Some(WithdrawAnswer::Withdrawn),
            Self::Replied(value) => Some(WithdrawAnswer::Replied(value.clone())),
            Self::Failed(message) => Some(WithdrawAnswer::Failed(message.clone())),
            _ => None,
        }
    }
}

/// How the session's owner settles an outbound request, with
/// [`Channel::settle`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Settle {
    /// It was answered: the reply, as JSON, which the holder's code receives
    /// built into the channel's reply type.
    Reply(Value),
    /// It failed, saying why: the handle raises `outrig.AgentRequestFailed`.
    Fail(String),
    /// It was cancelled, saying why -- its peer finished, say: the handle
    /// raises `outrig.RequestCancelled`.
    Cancel(String),
}

/// Why [`Channel::settle`] or [`Channel::cancel`] did not end a request as
/// asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SettleError {
    /// A continuation cut holds admission. Nothing changed; retry after the cut.
    #[error("the session is paused for a continuation cut; retry after the cut")]
    Paused,
    /// The channel has no such request open: none of that id, or not one
    /// the call ends -- an inbound request for [`Channel::cancel`], an
    /// outbound one for [`Channel::settle`].
    #[error("the channel has no request {0} open that this ends")]
    Unknown(AgentRequestId),
    /// The resumed holder has not installed its request handles yet. Nothing changed; retry
    /// after the new holder is constructed and attached.
    #[error("the restored request holder is not ready; retry after it attaches")]
    NotReady,
    /// It had already ended, as this says: nothing changed.
    #[error("the request had already ended ({0:?}), and nothing changed")]
    Ended(RequestEnd),
    /// The reply does not fit the channel's reply type, so the request ended
    /// failed, naming each problem -- which its backend is told too.
    #[error("the reply does not fit the channel's reply type, so the request failed: {}", .0.join("; "))]
    Rejected(Vec<String>),
    /// An invalid question answer was refused; the question remains open.
    #[error("invalid answer: {0}")]
    InvalidAnswer(String),
    /// The session ended before the request did.
    #[error("the session ended before the request did")]
    Gone,
}

/// The owner's end of one external channel: what it pushes the holder, and
/// what it says of the far end. From [`Session::channel`](super::Session::channel);
/// clones share the channel.
#[derive(Clone)]
pub struct Channel {
    table: Arc<Table>,
    name: String,
}

impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Channel").field("name", &self.name).finish()
    }
}

impl Channel {
    /// Push `item` for the channel's holder.
    ///
    /// It is on its way when this returns, ahead of anything pushed after it,
    /// whether or not the future is awaited; call it inside the session's
    /// tokio runtime. The future answers once the item is queued in the
    /// window -- with the id it is delivered under -- or as a repeat of an item
    /// the channel took already, or why nothing was queued. It never waits on
    /// the agent: queued is not received, and the backend hears of the item
    /// only once the holder's code receives it. A channel no agent holds yet
    /// queues it all the same, for the agent that takes the channel.
    pub fn deliver(
        &self,
        item: Inbound,
    ) -> impl Future<Output = Result<Delivered, DeliverError>> + Send + 'static + use<> {
        let table = Arc::clone(&self.table);
        let name = self.name.clone();
        let first = table.push(&name, &item);
        async move {
            let mut attempt = first;
            loop {
                match attempt {
                    Push::Answered(answer) => return answer,
                    Push::Started(answered) => {
                        return match tokio::time::timeout(POST_TIMEOUT, answered).await {
                            Ok(Ok(answer)) => answer,
                            Ok(Err(_)) => Err(DeliverError::Closed(
                                "the session ended before the item was queued".to_string(),
                            )),
                            Err(_) => Err(DeliverError::Unanswered),
                        };
                    }
                    Push::Busy => {
                        table.pushed(&name, &item.item).await;
                        attempt = table.push(&name, &item);
                    }
                }
            }
        }
    }

    /// Close the channel, saying `reason`: its far end's peer is gone. From now
    /// on its holder's `send` and `receive` raise -- what was already waiting
    /// is still received first -- a `runtime.wait` says so once, and a push is
    /// refused. A second close changes nothing.
    pub fn close(&self, reason: &str) {
        self.table.close(&self.name, reason);
    }

    /// Resolves once the window has room for another item -- on an inbound
    /// request channel, once fewer requests are unsettled than its bound --
    /// the channel is closed, or the session is closing: once a push can be
    /// answered other than [`DeliverError::Full`].
    pub fn room(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        let mut state = self.table.state.subscribe();
        let closing = self.table.closing.clone();
        let name = self.name.clone();
        async move {
            let roomy = state.wait_for(|state| {
                state
                    .find(&name)
                    .is_none_or(|chan| chan.closed.is_some() || chan.held() < chan.bound())
            });
            tokio::select! {
                _ = roomy => {}
                () = closing.cancelled() => {}
            }
        }
    }

    /// Cancel inbound request `request`: its requester gave up. One its holder
    /// has not received is taken out of the window, and the holder never sees
    /// it; one it has received stays with it, and its answer then raises
    /// `outrig.RequestCancelled`. Cancelling never interrupts the holder's
    /// code. The end reaches [`ChannelBackend::settled`] as
    /// [`CancelledBy::Owner`], as every end of the request does; this says
    /// only whether it was asked.
    pub fn cancel(&self, request: AgentRequestId) -> Result<(), SettleError> {
        self.table.cancel(&self.name, request)
    }

    /// Settle outbound request `request`, its holder's, as `settle` says: its
    /// backend's outcome for it. A reply is built into the channel's reply
    /// type in the holder's kernel, and one that does not fit ends the request
    /// failed instead, naming each problem, which [`ChannelBackend::settled`]
    /// is told too: [`SettleError::Rejected`]. A request that has ended
    /// already -- answered, cancelled, withdrawn, its holder released -- is
    /// left as it ended: [`SettleError::Ended`], and `channel.request.refused`
    /// is recorded. A restored request whose new holder has not installed its handles
    /// returns [`SettleError::NotReady`] without changing it; retry after the holder is ready.
    ///
    /// Call it inside the session's tokio runtime; the future answers once the
    /// request has ended.
    pub fn settle(
        &self,
        request: AgentRequestId,
        settle: Settle,
    ) -> impl Future<Output = Result<(), SettleError>> + Send + 'static + use<> {
        let table = Arc::clone(&self.table);
        let name = self.name.clone();
        let started = table.settle(&name, request, settle);
        async move {
            let number = started?;
            table.settled_by(&name, request, number).await
        }
    }

    /// Hand the channel's backend its positions, as the registry holds them
    /// now: what a cut gives it, so the backend knows what to deliver again by
    /// item id after a resume. `Err` says why the backend did not take them.
    #[cfg_attr(not(test), allow(dead_code, reason = "a cut hands them over, 0003-65"))]
    pub(crate) async fn hand_over(&self) -> Result<(), String> {
        let (positions, calls) = {
            let state = self.table.state.borrow();
            let chan = state
                .find(&self.name)
                .ok_or_else(|| format!("the session declares no channel {:?}", self.name))?;
            (chan.positions(), chan.calls())
        };
        self.table
            .call(&calls, || calls.backend.positions(positions))
            .await
    }

    /// Saved unread items still waiting for their backend to redeliver their payloads.
    /// These do not occupy the local window and are not counted by `pending()`.
    pub fn awaiting_redelivery(&self) -> Vec<InboundItem> {
        self.table.with(|state| {
            state
                .find(&self.name)
                .map(|chan| chan.awaiting())
                .unwrap_or_default()
        })
    }

    /// The agent holding the channel, as the interpreter's protocol names it --
    /// a root's [`RootHandle::agent`](super::RootHandle::agent) -- or `None`
    /// while no agent does.
    pub fn holder(&self) -> Option<String> {
        self.table
            .state
            .borrow()
            .find(&self.name)
            .and_then(|chan| chan.holder.clone())
    }
}

/// Refuse a channel the session cannot declare: a name a binding could not take
/// -- not a Python identifier, a keyword, `runtime`, `asyncio`, `outrig` -- or
/// `user`, the primary's own; one a binding `declared`, a service in `served`,
/// or another channel takes; or a definition [`ChannelDefinition::problem`]
/// refuses, `application` saying whether the session has application code.
pub(crate) fn check(
    declared: &[super::bindings::Declared],
    served: &[(String, Arc<dyn super::Service>)],
    channels: &[(ChannelDefinition, Arc<dyn ChannelBackend>)],
    application: bool,
) -> crate::error::Result<()> {
    for (index, (definition, _)) in channels.iter().enumerate() {
        let name = &definition.name;
        let earlier = channels[..index]
            .iter()
            .map(|(earlier, _)| earlier.name.as_str());
        let why = super::services::name_taken(name, "channel", declared, earlier)
            .or_else(|| match name.as_str() {
                "user" => Some("takes the name of the primary agent's user channel".to_string()),
                "__child_questions" => Some("takes runtime.questions' reserved name".to_string()),
                super::QUESTION_CHANNEL => {
                    Some("takes the reserved question route's name".to_string())
                }
                _ => None,
            })
            .or_else(|| {
                served
                    .iter()
                    .any(|(service, _)| service == name)
                    .then(|| "is a service's name already".to_string())
            })
            .or_else(|| {
                definition
                    .problem(application)
                    .map(|problem| format!("cannot be declared: {problem}"))
            });
        if let Some(why) = why {
            return Err(crate::error::OutrigError::Configuration(format!(
                "the channel `{name}` given through `channel` {why}"
            )));
        }
    }
    Ok(())
}

/// What a session's children registry lends the channels: how to wake an
/// agent's runner, and the round it has open.
pub(crate) struct Rounds {
    pub(crate) wake: Box<dyn Fn(&str) + Send + Sync>,
    pub(crate) round: RoundOf,
}

/// Which round the agent named has open, if any.
pub(crate) type RoundOf = Box<dyn Fn(&str) -> Option<u32> + Send + Sync>;

/// A session's external channels. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Channels(Arc<Table>);

struct Table {
    question_ids: super::questions::QuestionIds,
    events: Events,
    lifecycle: Arc<Lifecycle>,
    catalog: Option<Arc<Catalog>>,
    /// A handle that does not keep the interpreter's input open, and its
    /// writer, held weakly.
    interpreter: Interpreter,
    to_interpreter: ToInterpreter,
    state: watch::Sender<State>,
    rounds: OnceLock<Rounds>,
    /// Cancelled once admission closes: a send still waiting for its turn at
    /// the backend is refused.
    closing: CancellationToken,
    /// Cancelled once the session's drain has ended: what the backend has not
    /// answered is given up on.
    stopping: CancellationToken,
    /// The last of the owner's settles of an outbound request, numbered so
    /// each knows whether it ended the request.
    settles: std::sync::atomic::AtomicU64,
}

/// Keeps the irreversible cut's asynchronous work visible to later cuts and shutdown.
struct SuspensionGuard(Arc<Table>);

impl Drop for SuspensionGuard {
    fn drop(&mut self) {
        self.0.with(|state| state.suspending -= 1);
    }
}

#[derive(Default)]
struct State {
    /// Each channel, in the order the owner declared them.
    channels: Vec<Chan>,
    /// Whether admission has closed, as the table heard it: set in the one
    /// step that lists each message whose send is uncertain in the close's
    /// report, so what is decided under this lock has one close to go by.
    closed: bool,
    /// Bounded suspension tasks survive a caller abandoning its cut.
    suspending: usize,
}

impl State {
    fn find(&self, name: &str) -> Option<&Chan> {
        self.channels
            .iter()
            .find(|chan| chan.definition.name == name)
    }

    fn find_mut(&mut self, name: &str) -> Option<&mut Chan> {
        self.channels
            .iter_mut()
            .find(|chan| chan.definition.name == name)
    }
}

/// A cut records stable positions too, not only requests it terminally suspended.
fn cut_position_records(seeds: &[ChannelSeed], sleep: bool) -> Vec<Value> {
    let mut records = Vec::new();
    for seed in seeds {
        for item in &seed.unread {
            records.push(json!({"kind":if item.delivery.kind == "request" {"external_inbound"} else {"external_message"},
                "id":item.delivery.id.to_string(),"channel":seed.name,"item":item.item,
                "position":"unread","disposition":"awaiting_redelivery"}));
        }
        for item in &seed.received {
            records.push(
                json!({"kind":"external_inbound","id":item.request.to_string(),
                "channel":seed.name,"item":item.item,"position":"taken",
                "disposition":if sleep {"reattach"} else {"recorded_taken"}}),
            );
        }
        for request in &seed.outstanding {
            records.push(
                json!({"kind":"external_outbound","id":request.request.to_string(),
                "channel":seed.name,"reference":request.reference,"position":request.state,
                "disposition":if sleep {"reattach"} else {"recorded_outstanding"}}),
            );
        }
    }
    records
}

/// Portable identities only: no payload, endpoint, token or suspended Python object.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ChannelSeed {
    name: String,
    kind: String,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    consumed: Option<SeedItem>,
    #[serde(default)]
    acknowledged: Option<SeedItem>,
    #[serde(default)]
    unread: Vec<SeedItem>,
    #[serde(default)]
    unacknowledged: Vec<SeedItem>,
    #[serde(default)]
    acknowledged_items: Vec<SeedItem>,
    #[serde(default)]
    received: Vec<SeedReceived>,
    #[serde(default)]
    outstanding: Vec<SeedOutstanding>,
    #[serde(default)]
    released_results: Vec<ReleasedResult>,
    #[serde(default)]
    settled: Vec<SeedReceived>,
    /// Newer owner-known item IDs absent from the save. Delivery IDs are fresh local
    /// suppression receipts, not claims that their payloads were delivered in this interpreter.
    #[serde(default)]
    reconciled: Vec<SeedItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SeedItem {
    item: String,
    delivery: SeedDelivery,
    #[serde(default)]
    reference: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SeedDelivery {
    kind: String,
    id: u64,
}

impl SeedItem {
    fn inbound(&self) -> InboundItem {
        InboundItem {
            item: self.item.clone(),
            delivery: if self.delivery.kind == "message" {
                DeliveryId::Message(MessageId::new(self.delivery.id))
            } else {
                DeliveryId::Request(AgentRequestId::new(self.delivery.id))
            },
            reference: self.reference.clone(),
        }
    }
    fn from_item(item: &InboundItem) -> Self {
        let (kind, id) = match item.delivery {
            DeliveryId::Message(id) => ("message", id.get()),
            DeliveryId::Request(id) => ("request", id.get()),
        };
        Self {
            item: item.item.clone(),
            reference: item.reference.clone(),
            delivery: SeedDelivery {
                kind: kind.into(),
                id,
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SeedReceived {
    request: u64,
    item: String,
    #[serde(default)]
    reference: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SeedOutstanding {
    request: u64,
    item: u64,
    agent: String,
    state: String,
    #[serde(default)]
    reference: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReleasedResult {
    request: u64,
    item: u64,
    agent: String,
    outcome: String,
    #[serde(default)]
    reference: Option<String>,
    disposition: ReleaseDisposition,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReleaseDisposition {
    ReleasedUnobserved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestoredObservation {
    Awaiting,
    ObservedEarly,
    Unread,
    Observed,
    Released,
}

struct RestoredResult {
    item: u64,
    /// Latest backend reference learned in this session, retained after terminal removal.
    reference: Option<String>,
    holder: Option<String>,
    observation: RestoredObservation,
}

impl ChannelSeed {
    fn from_channel(chan: &Chan) -> Self {
        let snapshot = chan.snapshot();
        let reconciled_items: HashSet<_> = chan
            .restored
            .iter()
            .flat_map(|seed| &seed.reconciled)
            .map(|item| item.item.as_str())
            .collect();
        let acknowledged_items = snapshot
            .acknowledged_items
            .iter()
            .map(SeedItem::from_item)
            .collect();
        Self {
            released_results: chan.released_results.values().cloned().collect(),
            reconciled: chan
                .restored
                .as_ref()
                .map(|s| s.reconciled.clone())
                .unwrap_or_default(),
            name: snapshot.name,
            kind: snapshot.kind.to_string(),
            direction: snapshot.kind.direction().map(|d| d.to_string()),
            consumed: snapshot.consumed.as_ref().map(SeedItem::from_item),
            acknowledged: snapshot.acknowledged.as_ref().map(SeedItem::from_item),
            unread: snapshot
                .unread
                .iter()
                .chain(&snapshot.awaiting_redelivery)
                .map(SeedItem::from_item)
                .chain(chan.suspended.unread.values().cloned())
                .collect(),
            unacknowledged: snapshot
                .unacknowledged
                .iter()
                .map(SeedItem::from_item)
                .collect(),
            acknowledged_items,
            received: snapshot
                .received
                .iter()
                .map(|r| SeedReceived {
                    request: r.request.get(),
                    item: r.item.clone(),
                    reference: r.reference.clone(),
                })
                .chain(chan.suspended.received.values().cloned())
                .collect(),
            settled: chan
                .items
                .iter()
                .filter_map(|(item, taken)| match taken {
                    Taken::Queued(
                        DeliveryId::Request(id),
                        Position::Settled | Position::Acknowledged,
                    ) if !reconciled_items.contains(item.as_str())
                        && !chan.suspended.unread.contains_key(&id.get())
                        && !chan.suspended.received.contains_key(&id.get()) =>
                    {
                        Some(SeedReceived {
                            request: id.get(),
                            item: item.clone(),
                            reference: chan.asked.get(&id.get()).and_then(|r| r.reference.clone()),
                        })
                    }
                    _ => None,
                })
                .collect(),
            outstanding: snapshot
                .outstanding
                .iter()
                .map(|r| SeedOutstanding {
                    request: r.request.get(),
                    item: r.item.get(),
                    agent: r.agent.clone(),
                    reference: r.reference.clone(),
                    state: match r.state {
                        OutboundState::Waiting => "waiting",
                        OutboundState::Sending
                        | OutboundState::Uncertain(ChannelOperation::Send) => "uncertain_send",
                        OutboundState::Withdrawing
                        | OutboundState::Uncertain(ChannelOperation::Withdrawal) => {
                            "uncertain_withdrawal"
                        }
                        OutboundState::Ending => "ending",
                    }
                    .into(),
                })
                .chain(chan.suspended.outstanding.values().cloned())
                .collect(),
        }
    }

    fn highest_id(&self) -> u64 {
        self.unread
            .iter()
            .chain(&self.unacknowledged)
            .chain(&self.acknowledged_items)
            .chain(&self.reconciled)
            .chain(self.consumed.iter())
            .chain(self.acknowledged.iter())
            .map(|i| i.delivery.id)
            .chain(self.received.iter().chain(&self.settled).map(|r| r.request))
            .chain(self.outstanding.iter().flat_map(|r| [r.request, r.item]))
            .chain(
                self.released_results
                    .iter()
                    .flat_map(|r| [r.request, r.item]),
            )
            .max()
            .unwrap_or(0)
    }

    fn validate(&self, chan: &Chan) -> Result<(), String> {
        let bad = |why: &str| format!("channel {:?} restore: {why}", self.name);
        if self.kind != chan.definition.kind.to_string()
            || self.direction != chan.definition.kind.direction().map(|d| d.to_string())
        {
            return Err(bad(
                "the supplied channel has a different kind or direction",
            ));
        }
        if self.name == super::QUESTION_CHANNEL && !self.outstanding.is_empty() {
            return Err(bad(
                "unresolved built-in questions need their original question contracts; this continuation format cannot restore them",
            ));
        }
        if chan.restored.is_some() || !chan.items.is_empty() || !chan.outgoing.is_empty() {
            return Err(bad("the channel registry is not fresh"));
        }
        if chan.definition.kind == ChannelKind::Request(Direction::Outbound)
            && !self.unread.is_empty()
        {
            return Err(bad("an outbound channel has no unread inbound items"));
        }
        let expected = if chan.definition.kind == ChannelKind::Plain {
            "message"
        } else {
            "request"
        };
        let mut items = std::collections::BTreeSet::new();
        let mut ids = std::collections::BTreeSet::new();
        for item in self
            .unread
            .iter()
            .chain(&self.unacknowledged)
            .chain(&self.acknowledged_items)
            .chain(&self.reconciled)
        {
            if item.delivery.kind != expected
                || item.delivery.id == 0
                || item.delivery.id > i64::MAX as u64
                || !items.insert(&item.item)
                || !ids.insert(item.delivery.id)
            {
                return Err(bad("invalid or duplicate inbound item identity"));
            }
        }
        if expected != "message"
            && (!self.unacknowledged.is_empty() || !self.acknowledged_items.is_empty())
        {
            return Err(bad("only messages have unacknowledged consumption"));
        }
        let mut by_item = HashMap::new();
        let mut by_delivery = HashMap::new();
        for item in self
            .unread
            .iter()
            .chain(&self.unacknowledged)
            .chain(&self.acknowledged_items)
            .chain(&self.reconciled)
            .chain(self.consumed.iter())
            .chain(self.acknowledged.iter())
        {
            if by_item
                .insert(&item.item, item.delivery.id)
                .is_some_and(|id| id != item.delivery.id)
                || by_delivery
                    .insert(item.delivery.id, &item.item)
                    .is_some_and(|id| id != &item.item)
            {
                return Err(bad("watermarks and item identities disagree"));
            }
        }
        for watermark in self.consumed.iter().chain(&self.acknowledged) {
            if expected != "message"
                || watermark.delivery.kind != "message"
                || watermark.delivery.id == 0
                || watermark.delivery.id > i64::MAX as u64
            {
                return Err(bad("invalid message watermark"));
            }
            if self
                .unread
                .iter()
                .any(|i| i.item == watermark.item || i.delivery.id <= watermark.delivery.id)
            {
                return Err(bad("an unread item is at or before a consumed watermark"));
            }
        }
        if self.acknowledged.as_ref().map(|i| i.delivery.id)
            > self.consumed.as_ref().map(|i| i.delivery.id)
        {
            return Err(bad("acknowledged watermark is past consumed"));
        }
        // Acknowledged sparse identities may be beyond either prefix, but cannot
        // overlap unread/unacknowledged state (checked above). Never infer their
        // state by comparing their stable delivery IDs to the prefix.
        if let Some(ack) = &self.acknowledged
            && self
                .unacknowledged
                .iter()
                .any(|item| item.delivery.id <= ack.delivery.id)
        {
            return Err(bad("unacknowledged identity is within acknowledged prefix"));
        }
        for r in self.received.iter().chain(&self.settled) {
            if chan.definition.kind != ChannelKind::Request(Direction::Inbound)
                || r.request == 0
                || r.request > i64::MAX as u64
                || !items.insert(&r.item)
                || !ids.insert(r.request)
            {
                return Err(bad("invalid or duplicate received request identity"));
            }
        }
        for r in &self.outstanding {
            if chan.definition.kind != ChannelKind::Request(Direction::Outbound)
                || r.request == 0
                || r.request > i64::MAX as u64
                || r.item == 0
                || r.item > i64::MAX as u64
                || !ids.insert(r.request)
                || !matches!(
                    r.state.as_str(),
                    "waiting" | "uncertain_send" | "uncertain_withdrawal" | "ending"
                )
            {
                return Err(bad("invalid or duplicate outstanding request identity"));
            }
        }
        for result in &self.released_results {
            if chan.definition.kind != ChannelKind::Request(Direction::Outbound)
                || result.request == 0
                || result.request > i64::MAX as u64
                || result.item == 0
                || result.item > i64::MAX as u64
                || result.agent.is_empty()
                || !ids.insert(result.request)
                || !matches!(
                    result.outcome.as_str(),
                    "accepted"
                        | "rejected"
                        | "failed"
                        | "cancelled"
                        | "released"
                        | "budget"
                        | "limit"
                        | "closed"
                        | "terminated"
                )
            {
                return Err(bad("invalid or duplicate released restored result"));
            }
        }
        Ok(())
    }
}

/// Payload-free obligations retained after irreversible suspension, including failed cuts.
#[derive(Default)]
struct SuspendedPositions {
    unread: BTreeMap<u64, SeedItem>,
    received: BTreeMap<u64, SeedReceived>,
    outstanding: BTreeMap<u64, SeedOutstanding>,
}

struct Chan {
    definition: ChannelDefinition,
    /// The JSON Schema text of each typed direction, receiving and sending, as
    /// the interpreter rendered it.
    schemas: (Option<String>, Option<String>),
    /// The sending direction's schema, compiled: what the host checks every
    /// send against before its backend is given it, whatever the holder's
    /// code did to its own endpoint.
    sending: Option<Arc<jsonschema::Validator>>,
    backend: Arc<dyn ChannelBackend>,
    permits: Arc<Semaphore>,
    holder: Option<String>,
    question_holders: std::collections::BTreeSet<String>,
    question_changes: HashMap<String, (u64, std::collections::BTreeSet<u64>)>,
    closed: Option<String>,
    /// Each item the owner pushed that the channel took, or is taking, by the
    /// owner's id for it.
    items: HashMap<String, Taken>,
    /// Live in-progress push reservations, independent of retained acknowledged IDs.
    pushing: usize,
    /// Saved unread identities, not payloads in the local window.
    awaiting_redelivery: BTreeMap<String, InboundItem>,
    /// Validated recovery descriptor passed to the fresh interpreter.
    restored: Option<ChannelSeed>,
    /// The fresh interpreter confirmed its restored request handles are installed.
    restored_ready: bool,
    /// Live restored-result observation authority; never inferred from notification counts.
    restored_results: HashMap<u64, RestoredResult>,
    /// Payload-free, durable dispositions for results discarded by releasing their holder.
    released_results: BTreeMap<u64, ReleasedResult>,
    /// Each inbound request the channel took, by the request's id, until its
    /// backend has acknowledged how it ended: where it is, `items` says.
    asked: BTreeMap<u64, Asked>,
    /// Owner cancellations admitted but not yet terminal in the interpreter.
    ending_inbound: BTreeSet<u64>,
    /// Owner settlements admitted but not yet terminal in the interpreter.
    ending_outbound: BTreeSet<u64>,
    /// Each outbound request outstanding, by its id.
    outgoing: BTreeMap<u64, Outgoing>,
    /// How each request on the channel ended, by its id: what a later settle
    /// or cancel of it is answered with.
    finished: HashMap<u64, Finished>,
    suspended: SuspendedPositions,
    /// Bounded backend results captured by a sleep, until observation or session end.
    cut_results: BTreeMap<u64, Value>,
    /// Sleep withdrawals' backend acknowledgements, independent of kernel terminal/ack order.
    /// Retained after the outgoing handle ends so late terminals use the same provenance.
    cut_withdrawals: HashMap<u64, bool>,
    /// Requests ended after admission closed, plus suspensions recorded before that close.
    requests_after_close: Vec<ChannelRequestAtClose>,
    /// How many withdrawals its backend has not answered.
    withdrawing: usize,
    /// The owner's id and backend reference of each message, retained alongside
    /// its sparse per-item receipt, by its stable delivery ID.
    deliveries: BTreeMap<MessageId, (String, Option<String>)>,
    /// Stable-ID receipt indexes. Unread includes pending saved payloads and posts;
    /// consumed and acknowledged contain only messages with delivery metadata.
    /// These describe receipt order, not the interpreter's FIFO delivery window.
    unread_messages: BTreeSet<MessageId>,
    consumed_messages: BTreeSet<MessageId>,
    acknowledged_messages: BTreeSet<MessageId>,
    /// Contiguous stable-ID prefixes, independent of sparse per-item receipt state.
    consumed: Option<InboundItem>,
    acknowledged: Option<InboundItem>,
    /// Every item ever queued, and those unread.
    delivered: u64,
    unread: usize,
    /// Each send its backend has not answered, by its item id.
    flights: BTreeMap<MessageId, Flight>,
    /// Each message whose send is uncertain, by its item id, until it is
    /// resolved.
    uncertain: BTreeMap<MessageId, Doubt>,
    /// How many of its backend's resolutions have not answered.
    resolving: usize,
    /// The items each agent sent in each of its latest rounds.
    sent: BTreeMap<(String, u32), Vec<MessageId>>,
    /// Each send whose outcome came after admission closed.
    after_close: Vec<SendAtClose>,
    /// Each message uncertain when admission closed: listed as uncertain once
    /// an answer comes after the close, or the drain asks of it, and resolved
    /// by whichever answer since said more.
    uncertain_at_close: Vec<UncertainAtClose>,
    /// What its backend has not acknowledged being told, in the order it
    /// happened, and whether a task is telling it.
    notices: VecDeque<Notice>,
    notifying: bool,
}

impl Chan {
    /// Keep authoritative backend metadata independently of the live outgoing table. A
    /// resolution can finish after local termination/release; its recovery reference still
    /// belongs in the next checkpoint, including an already-recorded release disposition.
    fn retain_restored_reference(&mut self, id: u64, reference: &Option<String>) {
        if let Some(result) = self.restored_results.get_mut(&id) {
            result.reference.clone_from(reference);
            if let Some(released) = self.released_results.get_mut(&id) {
                released.reference.clone_from(reference);
            }
        }
    }

    fn observe_restored(&mut self, agent: &str, id: u64) {
        let Some(result) = self.restored_results.get_mut(&id) else {
            return;
        };
        if self.holder.as_deref() != Some(agent) || result.holder.as_deref() != Some(agent) {
            return;
        }
        result.observation = match result.observation {
            RestoredObservation::Awaiting
                if self.outgoing.get(&id).is_some_and(|out| out.agent == agent) =>
            {
                RestoredObservation::ObservedEarly
            }
            RestoredObservation::Unread => RestoredObservation::Observed,
            other => other,
        };
        if matches!(
            result.observation,
            RestoredObservation::ObservedEarly | RestoredObservation::Observed
        ) && let Some((_, unread)) = self.question_changes.get_mut(agent)
        {
            unread.remove(&id);
        }
    }

    /// Releasing a holder disposes of its unread/awaiting local result, not its backend effect.
    /// Call under cut admission and the registry lock, before clearing an unread blocker.
    fn release_restored(&mut self, agent: &str, id: u64) {
        let Some(result) = self.restored_results.get_mut(&id) else {
            return;
        };
        if result.holder.as_deref() != Some(agent)
            || result.observation == RestoredObservation::Released
        {
            return;
        }
        if matches!(
            result.observation,
            RestoredObservation::Awaiting | RestoredObservation::Unread
        ) {
            let outcome = self
                .finished
                .get(&id)
                .map_or(RequestEnd::Released, |finished| finished.end);
            self.released_results
                .entry(id)
                .or_insert_with(|| ReleasedResult {
                    request: id,
                    item: result.item,
                    agent: agent.into(),
                    outcome: serde_json::to_value(outcome)
                        .expect("request end is JSON")
                        .as_str()
                        .expect("request end is text")
                        .into(),
                    reference: result.reference.clone(),
                    disposition: ReleaseDisposition::ReleasedUnobserved,
                });
        }
        result.observation = RestoredObservation::Released;
        if let Some((_, unread)) = self.question_changes.get_mut(agent) {
            unread.remove(&id);
        }
    }

    fn record_item(&mut self, item: String, taken: Taken) -> Option<Taken> {
        let previous = self.items.insert(item, taken);
        if previous == Some(Taken::Pushing) {
            self.pushing -= 1;
        }
        if taken == Taken::Pushing {
            self.pushing += 1;
        }
        previous
    }
    fn forget_item(&mut self, item: &str) -> Option<Taken> {
        let previous = self.items.remove(item);
        if previous == Some(Taken::Pushing) {
            self.pushing -= 1;
        }
        previous
    }
    fn bound(&self) -> usize {
        self.definition.bound
    }

    /// What counts against its bound: unread messages, or the inbound
    /// requests not yet ended.
    fn held(&self) -> usize {
        match self.definition.kind {
            ChannelKind::Request(Direction::Inbound) => {
                self.asked.keys().filter(|id| self.open(**id)).count()
            }
            _ => self.unread,
        }
    }

    /// Whether any request on it is still to end.
    fn requests_open(&self) -> bool {
        !self.outgoing.is_empty() || self.asked.keys().any(|id| self.open(*id))
    }

    /// Whether inbound request `id` has yet to end: unread, or received.
    fn open(&self, id: u64) -> bool {
        matches!(
            self.position_of(id),
            Some(Position::Unread | Position::Consumed)
        )
    }

    /// Where inbound request `id` is, while the channel keeps it.
    fn position_of(&self, id: u64) -> Option<Position> {
        let asked = self.asked.get(&id)?;
        match self.items.get(&asked.item)? {
            Taken::Queued(_, position) => Some(*position),
            Taken::Pushing => None,
        }
    }

    /// Inbound request `id`, the owner's `item` with the backend's
    /// `reference`, is now at `position`.
    fn place(&mut self, id: u64, item: &str, reference: Option<String>, position: Position) {
        let asked = self.asked.entry(id).or_insert_with(|| Asked {
            item: item.to_string(),
            reference,
            received: None,
        });
        if position == Position::Consumed {
            asked.received.get_or_insert_with(Instant::now);
        }
        let delivery = DeliveryId::Request(AgentRequestId::new(id));
        self.record_item(item.to_string(), Taken::Queued(delivery, position));
    }

    /// Queue `notice` for the backend: whether a task must start to tell it.
    fn push_notice(&mut self, notice: Notice) -> bool {
        self.notices.push_back(notice);
        !std::mem::replace(&mut self.notifying, true)
    }

    /// A cached backend result is exportable only if it agrees with the terminal winner.
    fn reconcile_cut_result(&mut self, id: u64) {
        if let Some(finished) = self.finished.get(&id)
            && self.cut_results.get(&id).is_some_and(|result| {
                RequestEnd::named(result["outcome"].as_str().unwrap_or_default()) != finished.end
            })
        {
            self.cut_results.remove(&id);
        }
    }

    /// Request `id` ended as `finished`: whether this is the first word of
    /// its end, recorded once; `at_close` lists it at the close.
    fn end_request(
        &mut self,
        id: u64,
        finished: Finished,
        at_close: Option<ChannelRequestAtClose>,
    ) -> bool {
        if self.finished.contains_key(&id) {
            return false;
        }
        if finished.end == RequestEnd::Suspended {
            if let Some(out) = self.outgoing.get(&id) {
                self.suspended.outstanding.insert(
                    id,
                    SeedOutstanding {
                        request: id,
                        item: out.item.get(),
                        agent: out.agent.clone(),
                        state: "waiting".into(),
                        reference: out.reference.clone(),
                    },
                );
            }
            if let Some(asked) = self.asked.get(&id) {
                match self.position_of(id) {
                    Some(Position::Unread) => {
                        self.suspended.unread.insert(
                            id,
                            SeedItem {
                                item: asked.item.clone(),
                                reference: asked.reference.clone(),
                                delivery: SeedDelivery {
                                    kind: "request".into(),
                                    id,
                                },
                            },
                        );
                    }
                    Some(Position::Consumed) => {
                        self.suspended.received.insert(
                            id,
                            SeedReceived {
                                request: id,
                                item: asked.item.clone(),
                                reference: asked.reference.clone(),
                            },
                        );
                    }
                    _ => {}
                }
            }
        }
        self.finished.insert(id, finished);
        self.requests_after_close.extend(at_close);
        true
    }

    /// Request `id`'s entry in what the close left, including a prior suspension.
    fn at_close(&mut self, id: u64) -> Option<&mut ChannelRequestAtClose> {
        self.requests_after_close
            .iter_mut()
            .find(|at| at.request.get() == id)
    }

    /// How its backend is called.
    fn calls(&self) -> Calls {
        Calls {
            backend: Arc::clone(&self.backend),
            permits: Arc::clone(&self.permits),
            bound: self.definition.call_timeout,
        }
    }

    /// Change a message's indexed receipt state in O(log N), without walking
    /// lifetime receipts. Saved unread IDs are indexed before payload redelivery.
    fn index_message(&mut self, delivery: MessageId, position: Position) {
        self.unread_messages.remove(&delivery);
        self.consumed_messages.remove(&delivery);
        self.acknowledged_messages.remove(&delivery);
        match position {
            Position::Unread => &mut self.unread_messages,
            Position::Consumed => &mut self.consumed_messages,
            Position::Acknowledged => &mut self.acknowledged_messages,
            Position::Settled => unreachable!("messages do not settle"),
        }
        .insert(delivery);
    }

    fn forget_message(&mut self, delivery: MessageId, awaiting: bool) {
        self.deliveries.remove(&delivery);
        self.consumed_messages.remove(&delivery);
        self.acknowledged_messages.remove(&delivery);
        if !awaiting {
            self.unread_messages.remove(&delivery);
        }
    }

    fn message(&self, delivery: MessageId) -> Option<InboundItem> {
        let (item, reference) = self.deliveries.get(&delivery)?;
        Some(InboundItem {
            item: item.clone(),
            delivery: DeliveryId::Message(delivery),
            // A legacy prefix can carry the reference omitted by its sparse
            // receipt. Preserve it when materializing that acknowledged item.
            reference: reference.clone().or_else(|| {
                self.acknowledged
                    .as_ref()
                    .filter(|item| item.delivery == DeliveryId::Message(delivery))
                    .and_then(|item| item.reference.clone())
            }),
        })
    }

    /// Each locally delivered message at `position`, in stable ID order.
    /// Full receipt vectors are built only by snapshots and cuts, not receipts.
    fn messages_at(&self, position: Position) -> impl Iterator<Item = InboundItem> + '_ {
        let ids = match position {
            Position::Unread => &self.unread_messages,
            Position::Consumed => &self.consumed_messages,
            Position::Acknowledged => &self.acknowledged_messages,
            Position::Settled => unreachable!("messages do not settle"),
        };
        ids.iter().filter_map(|id| self.message(*id))
    }

    /// Each item waiting unread in its window, in order. A channel carries
    /// messages or requests, never both: each kind in the order of its ids.
    fn unread(&self) -> Vec<InboundItem> {
        self.messages_at(Position::Unread)
            .chain(
                self.asked
                    .iter()
                    .filter(|(id, _)| self.position_of(**id) == Some(Position::Unread))
                    .map(|(id, asked)| asked.inbound(*id)),
            )
            .collect()
    }

    fn awaiting(&self) -> Vec<InboundItem> {
        let mut items: Vec<_> = self.awaiting_redelivery.values().cloned().collect();
        items.sort_by_key(|i| match i.delivery {
            DeliveryId::Message(id) => id.get(),
            DeliveryId::Request(id) => id.get(),
        });
        items
    }

    /// Retained sparse receipts, independent of the acknowledged prefix.
    fn acknowledged_items(&self) -> Vec<InboundItem> {
        self.messages_at(Position::Acknowledged).collect()
    }

    /// Greatest receipt strictly before a gap, or the greatest with no gap.
    fn before(ids: &BTreeSet<MessageId>, gap: Option<MessageId>) -> Option<MessageId> {
        match gap {
            Some(gap) => ids.range(..gap).next_back().copied(),
            None => ids.last().copied(),
        }
    }

    /// Prefix positions describe stable-ID order, not the most recent receipt.
    /// Pending saved payloads are gaps even before they enter the local queue.
    /// A fixed number of ordered-index queries replaces rescanning lifetime
    /// receipts: O(log N) work and at most two cloned records per transition.
    fn advance_prefixes(&mut self) {
        let unread = self.unread_messages.first().copied();
        let unacknowledged = unread
            .into_iter()
            .chain(self.consumed_messages.first().copied())
            .min();
        let consumed = Self::before(&self.consumed_messages, unread)
            .into_iter()
            .chain(Self::before(&self.acknowledged_messages, unread))
            .max();
        let acknowledged = Self::before(&self.acknowledged_messages, unacknowledged);
        // Retain legacy prefix-only descriptors even when no sparse receipt
        // supplies that prefix. A newly known earlier gap still bounds it.
        self.consumed = consumed
            .and_then(|id| self.message(id))
            .into_iter()
            .chain(self.consumed.take())
            .filter(|i| unread.is_none_or(|gap| i.delivery.message().unwrap() < gap))
            .max_by_key(|i| i.delivery.message().unwrap());
        self.acknowledged = acknowledged
            .and_then(|id| self.message(id))
            .into_iter()
            .chain(self.acknowledged.take())
            .filter(|i| unacknowledged.is_none_or(|gap| i.delivery.message().unwrap() < gap))
            .max_by_key(|i| i.delivery.message().unwrap());
    }

    /// Its positions, as its backend is handed them at a cut.
    fn positions(&self) -> Positions {
        Positions {
            channel: self.definition.name.clone(),
            consumed: self.consumed.clone(),
            acknowledged: self.acknowledged.clone(),
            unread: self.unread().into_iter().chain(self.awaiting()).collect(),
            unacknowledged: self.messages_at(Position::Consumed).collect(),
            acknowledged_items: self.acknowledged_items(),
        }
    }

    /// What its registry holds now, as the owner reads it.
    fn snapshot(&self) -> ChannelSnapshot {
        let definition = &self.definition;
        ChannelSnapshot {
            name: definition.name.clone(),
            kind: definition.kind,
            receives: definition.receives.clone(),
            receives_schema: self.schemas.0.clone(),
            sends: definition.sends.clone(),
            sends_schema: self.schemas.1.clone(),
            bound: definition.bound,
            wake: definition.wake,
            holder: self.holder.clone(),
            reference: definition.reference.clone(),
            closed: self.closed.clone(),
            unread: self.unread(),
            awaiting_redelivery: self.awaiting(),
            unacknowledged: self.messages_at(Position::Consumed).collect(),
            acknowledged_items: self.acknowledged_items(),
            consumed: self.consumed.clone(),
            acknowledged: self.acknowledged.clone(),
            received: self
                .asked
                .iter()
                .filter(|(id, _)| self.position_of(**id) == Some(Position::Consumed))
                .map(|(id, asked)| ReceivedRequest {
                    request: AgentRequestId::new(*id),
                    item: asked.item.clone(),
                    reference: asked.reference.clone(),
                    waited: asked.received.map(|at| at.elapsed()).unwrap_or_default(),
                })
                .collect(),
            outstanding: self
                .outgoing
                .iter()
                .map(|(id, outgoing)| OutstandingRequest {
                    request: AgentRequestId::new(*id),
                    item: outgoing.item,
                    agent: outgoing.agent.clone(),
                    state: outgoing.state.public(),
                    reference: outgoing.reference.clone(),
                })
                .collect(),
            // Listed in the close's report or not, each still uncertain.
            uncertain: self
                .uncertain
                .iter()
                .map(|(item, doubt)| UncertainItem {
                    item: *item,
                    agent: doubt.agent.clone(),
                    reason: doubt.reason.clone(),
                })
                .chain(
                    self.uncertain_at_close
                        .iter()
                        .filter(|row| row.outcome == ItemOutcome::Uncertain)
                        .map(|row| UncertainItem {
                            item: row.item,
                            agent: row.agent.clone(),
                            reason: row.reason.clone().unwrap_or_default(),
                        }),
                )
                .collect(),
            rounds: self
                .sent
                .iter()
                .map(|((agent, round), items)| SentInRound {
                    agent: agent.clone(),
                    round: *round,
                    items: items.clone(),
                })
                .collect(),
        }
    }

    /// What `agent`'s code asks its backend to resolve, as `line` names it --
    /// an uncertain message's send, by its item id; an outbound request's send
    /// or uncertain withdrawal, by its id -- or why nothing is asked.
    fn query(
        &self,
        agent: &str,
        operation: ChannelOperation,
        line: &Value,
    ) -> Result<Query, String> {
        let name = &self.definition.name;
        if self.holder.as_deref() != Some(agent) && !self.question_holders.contains(agent) {
            return Err(format!("channel {name:?} is not held by agent {agent:?}"));
        }
        let query = |item, request, reference| Query {
            channel: name.clone(),
            item,
            request,
            reference,
        };
        match self.definition.kind {
            ChannelKind::Plain => {
                let item = line["item"].as_u64().map(MessageId::new);
                let doubt = item.and_then(|item| self.uncertain.get(&item));
                match (operation, item, doubt) {
                    (ChannelOperation::Withdrawal, ..) => Err(format!(
                        "channel {name:?} carries messages, which have no withdrawal to resolve"
                    )),
                    (_, Some(item), Some(doubt)) if doubt.agent == agent => {
                        Ok(query(item, None, None))
                    }
                    (_, item, _) => Err(format!(
                        "no message {} sent on channel {name:?} is uncertain: it was taken, not \
                         taken, resolved already, or never sent there",
                        item.map_or_else(|| line["item"].to_string(), |item| item.to_string())
                    )),
                }
            }
            ChannelKind::Request(Direction::Outbound) => {
                let id = line["request"].as_u64().unwrap_or_default();
                let Some(outgoing) = self
                    .outgoing
                    .get(&id)
                    .filter(|outgoing| outgoing.agent == agent)
                else {
                    return Err(format!(
                        "no request {id} on channel {name:?} is outstanding: it has ended, or \
                         was never made there"
                    ));
                };
                match (operation, outgoing.state) {
                    (ChannelOperation::Send, Out::Sending { .. }) => Err(format!(
                        "request {id}'s send on channel {name:?} has not been answered yet"
                    )),
                    (ChannelOperation::Withdrawal, state) if state != Out::Doubtful => Err(
                        format!("no withdrawal of request {id} on channel {name:?} is uncertain"),
                    ),
                    _ => Ok(query(
                        outgoing.item,
                        Some(AgentRequestId::new(id)),
                        outgoing.reference.clone(),
                    )),
                }
            }
            ChannelKind::Request(Direction::Inbound) => Err(format!(
                "channel {name:?} carries requests to its holder, and nothing is sent on it"
            )),
        }
    }

    /// Its backend answered `query` with `resolution`: what that settles --
    /// a message no longer uncertain, or its row in the close's report; an
    /// outbound request now waiting, or ended as the backend says, which its
    /// holder's kernel is told, as the line returned. An answer that changes
    /// nothing -- the request moved on meanwhile, or still uncertain --
    /// settles nothing.
    fn settle_by(
        &mut self,
        query: &Query,
        resolution: &Resolution,
    ) -> Option<(&'static str, Value)> {
        let Some(request) = query.request else {
            self.settle_doubt(query.item, resolution);
            return None;
        };
        let id = request.get();
        // An accepted send resolution can race withdrawal or a terminal result. Its backend
        // reference remains authoritative even when that race forbids another state transition.
        if let Resolution::Accepted { reference } = resolution {
            if let Some(outgoing) = self.outgoing.get_mut(&id) {
                outgoing.reference.clone_from(reference);
            }
            self.retain_restored_reference(id, reference);
        }
        let outgoing = self.outgoing.get_mut(&id)?;
        match (outgoing.state, resolution) {
            (Out::Uncertain, Resolution::Accepted { .. }) => {
                outgoing.state = Out::Waiting;
                Some(("channel.requested", json!({"state": "waiting"})))
            }
            (Out::Uncertain, Resolution::NotAccepted { reason }) => {
                outgoing.state = Out::Ending;
                Some((
                    "channel.settle",
                    json!({"outcome": "not_accepted", "message": reason}),
                ))
            }
            (Out::Doubtful, resolution) => {
                let answer = resolution.withdraw_answer()?;
                outgoing.state = Out::Ending;
                Some(("channel.settle", withdrawn_line(answer)))
            }
            _ => None,
        }
    }

    /// Its backend answered `resolution` of message `item`, whose send was
    /// uncertain: a doubt no more, unless still uncertain. Once admission has
    /// closed -- which listed it, in the step the table heard it -- its row in
    /// the close's report says what the answer says, whoever asked and in
    /// whatever order the answers came, unless an earlier answer already said
    /// whether its backend took it.
    fn settle_doubt(&mut self, item: MessageId, resolution: &Resolution) {
        if let Some(doubt) = self.uncertain.get_mut(&item) {
            match resolution {
                Resolution::Uncertain { reason } => doubt.reason.clone_from(reason),
                _ => {
                    self.uncertain.remove(&item);
                }
            }
            return;
        }
        let Some(row) = self
            .uncertain_at_close
            .iter_mut()
            .find(|row| row.item == item && row.outcome == ItemOutcome::Uncertain)
        else {
            return;
        };
        let ended = Ended::resolved(resolution.clone());
        (row.outcome, row.reason, row.reference) = (ended.outcome, ended.reason, ended.reference);
    }

    /// List each message whose send is uncertain in the close's report, as
    /// uncertain: a doubt no more, but a row an answer settles.
    fn list_doubts(&mut self) {
        for (item, doubt) in std::mem::take(&mut self.uncertain) {
            self.uncertain_at_close.push(doubt.at_close(item));
        }
    }

    /// Count `withdrawal` toward the drain, as its backend is asked it.
    fn ask_withdrawal(&mut self, withdrawal: Withdrawal) -> Asking {
        self.withdrawing += 1;
        Asking {
            withdrawal,
            calls: self.calls(),
        }
    }

    /// Its holder's code cancelled outbound request `id`, which its backend
    /// is asked to withdraw a single time, after its send has been answered:
    /// the withdrawal to ask now, if any, and the agent whose request it is.
    fn cancel_outgoing(&mut self, id: u64) -> Option<(Asking, String)> {
        let outgoing = self.outgoing.get_mut(&id)?;
        match outgoing.state {
            Out::Sending { .. } => {
                outgoing.state = Out::Sending { withdraw: true };
                None
            }
            Out::Withdrawing | Out::Doubtful | Out::Ending => None,
            Out::Waiting | Out::Uncertain => {
                outgoing.state = Out::Withdrawing;
                let withdrawal =
                    outgoing.withdrawal(&self.definition.name, id, WithdrawEnd::Cancelled);
                let agent = outgoing.agent.clone();
                Some((self.ask_withdrawal(withdrawal), agent))
            }
        }
    }

    /// Give its backend what outbound request `id`, `agent`'s, sent as `item`
    /// and taken under `reference`, is `owed` for how it ended.
    fn owe(
        &mut self,
        id: u64,
        agent: &str,
        (item, reference): (MessageId, Option<String>),
        owed: Owed,
    ) -> Giving {
        let (channel, request) = (self.definition.name.clone(), AgentRequestId::new(id));
        match owed {
            Owed::Withdrawn => Giving::Withdrawal(self.ask_withdrawal(Withdrawal {
                channel,
                request,
                item,
                reference,
                end: WithdrawEnd::Released,
            })),
            Owed::Told(outcome) => {
                let notice = Settled {
                    channel,
                    request,
                    item: None,
                    reference,
                    outcome,
                };
                let agent = Some(agent.to_string());
                Giving::Notice(self.push_notice(Notice::Settled(notice, agent)))
            }
        }
    }

    /// The send of outbound request `id` ended `wire`, as `sent` says -- its
    /// item, and the backend's reference if it took it: the request now
    /// waits for its backend's settlement, is uncertain, or ended unsent, and
    /// its holder's cancel meanwhile is asked of the backend now. One that
    /// ended as its send went is given now what it was owed, if its backend
    /// took it.
    fn request_sent(
        &mut self,
        id: u64,
        wire: &str,
        sent: (MessageId, Option<String>),
    ) -> (Sent, Option<Giving>) {
        let taken = matches!(wire, "accepted" | "uncertain");
        if taken {
            self.retain_restored_reference(id, &sent.1);
        }
        if let Some(outgoing) = self.outgoing.get_mut(&id) {
            if !taken {
                return (Sent::Told, None);
            }
            let withdraw = matches!(outgoing.state, Out::Sending { withdraw: true });
            outgoing.reference = sent.1;
            let (state, named) = match wire {
                "accepted" => (Out::Waiting, "waiting"),
                _ => (Out::Uncertain, "uncertain"),
            };
            outgoing.state = state;
            let cancelled = if withdraw {
                self.cancel_outgoing(id)
            } else {
                None
            };
            let giving = cancelled.map(|(asking, _)| Giving::Withdrawal(asking));
            return (Sent::Moved(named), giving);
        }
        // Ended before its send did: owed nothing by a backend that never took it.
        let owed = self
            .finished
            .get_mut(&id)
            .and_then(|finished| Some((finished.owed.take()?, finished.agent.clone()?)));
        match owed.filter(|_| taken) {
            Some((owed, agent)) => (Sent::Ended, Some(self.owe(id, &agent, sent, owed))),
            None => {
                if let Some(at) = self.at_close(id) {
                    at.acknowledged = true;
                }
                (Sent::Ended, None)
            }
        }
    }
}

/// An outbound request its backend has not settled.
struct Outgoing {
    question: Option<super::Question>,
    /// The agent that made it.
    agent: String,
    /// The id its send was given, and the backend's reference once it took it.
    item: MessageId,
    reference: Option<String>,
    state: Out,
}

impl Outgoing {
    /// It, request `id` on `channel`, withdrawn as `end` says.
    fn withdrawal(&self, channel: &str, id: u64, end: WithdrawEnd) -> Withdrawal {
        Withdrawal {
            channel: channel.to_string(),
            request: AgentRequestId::new(id),
            item: self.item,
            reference: self.reference.clone(),
            end,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Out {
    /// Its send is with the backend, unanswered; and whether its holder asked
    /// to withdraw it meanwhile.
    Sending { withdraw: bool },
    /// The backend took it.
    Waiting,
    /// Whether the backend took it is not known.
    Uncertain,
    /// Its backend is asked to withdraw it, and has not answered.
    Withdrawing,
    /// Its backend was asked to withdraw it, and did not answer within the
    /// call's bound: what became of the withdrawal is not known until a
    /// resolution says. It is asked to withdraw it no more.
    Doubtful,
    /// Its backend said how it ended -- answering its withdrawal, or a
    /// resolution -- and its holder is being told.
    Ending,
}

impl Out {
    /// As the registry's snapshot says it.
    fn public(self) -> OutboundState {
        match self {
            Self::Sending { .. } => OutboundState::Sending,
            Self::Waiting => OutboundState::Waiting,
            Self::Uncertain => OutboundState::Uncertain(ChannelOperation::Send),
            Self::Withdrawing => OutboundState::Withdrawing,
            Self::Doubtful => OutboundState::Uncertain(ChannelOperation::Withdrawal),
            Self::Ending => OutboundState::Ending,
        }
    }
}

/// An inbound request a channel took.
struct Asked {
    /// The id the session's owner gave it, and the backend's reference.
    item: String,
    reference: Option<String>,
    /// When its holder's code received it.
    received: Option<Instant>,
}

impl Asked {
    /// It, request `id`, as the registry lists it.
    fn inbound(&self, id: u64) -> InboundItem {
        InboundItem {
            item: self.item.clone(),
            delivery: DeliveryId::Request(AgentRequestId::new(id)),
            reference: self.reference.clone(),
        }
    }
}

/// A message whose send is uncertain.
struct Doubt {
    /// The agent that sent it.
    agent: String,
    /// Why, as its backend or OutRig last said.
    reason: String,
}

impl Doubt {
    /// Message `item`'s row in the close's report, as uncertain as this.
    fn at_close(self, item: MessageId) -> UncertainAtClose {
        UncertainAtClose {
            item,
            agent: self.agent,
            outcome: ItemOutcome::Uncertain,
            reason: Some(self.reason),
            reference: None,
        }
    }
}

/// How a request on a channel ended.
#[derive(Debug, Clone)]
struct Finished {
    end: RequestEnd,
    /// The agent whose request it was, if any held it.
    agent: Option<String>,
    /// The owner's settle that ended it, by number.
    settle: Option<u64>,
    /// What was wrong with a reply that ended it failed.
    problems: Vec<String>,
    /// What its backend is owed once its send is answered, for an outbound
    /// request that ended first, if the backend takes it.
    owed: Option<Owed>,
}

/// What an outbound request's backend is owed for how it ended.
#[derive(Debug, Clone)]
enum Owed {
    /// Told how it ended, an end it did not give itself: a reply that did not
    /// fit, the channel's close.
    Told(Settlement),
    /// Asked to withdraw it: its holder was released, or the session closed.
    Withdrawn,
}

/// What a channel's backend is given for a request, counted toward the drain
/// in the step that decided it, so the drain never finds the request ended
/// and what its backend is owed not yet begun.
enum Giving {
    /// Asked to withdraw it.
    Withdrawal(Asking),
    /// Told how it ended: whether a task must start to tell it.
    Notice(bool),
}

/// A withdrawal to ask of a channel's backend.
struct Asking {
    withdrawal: Withdrawal,
    calls: Calls,
}

/// How a channel's backend is called: no more calls at once than it has
/// permits, each given up on past its bound.
#[derive(Clone)]
struct Calls {
    backend: Arc<dyn ChannelBackend>,
    permits: Arc<Semaphore>,
    bound: Duration,
}

/// What a channel's backend is told, in order, until it acknowledges it, with
/// the agent it is of.
#[derive(Clone)]
enum Notice {
    /// The holder's code, the agent named, received an item.
    Consumed(Consumed, String),
    /// A request ended, or an answer to it was refused: the agent named is the
    /// holder whose request it was, if it was any agent's.
    Settled(Settled, Option<String>),
}

/// A send its backend has not answered.
struct Flight {
    /// The agent that sent it.
    agent: String,
    /// Cancelled once that agent gives the channel up, since nothing would
    /// hear its answer, or once the channel closes, since its far end is gone:
    /// a send still waiting for its turn at the backend is then refused. One
    /// handed to the backend already finishes.
    unsent: CancellationToken,
}

/// An item the channel took, or is taking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taken {
    /// Pushed, the interpreter not yet having said.
    Pushing,
    Queued(DeliveryId, Position),
}

/// How a push began.
enum Push {
    /// Answered at once.
    Answered(Result<Delivered, DeliverError>),
    /// Sent: the answer arrives here.
    Started(oneshot::Receiver<Result<Delivered, DeliverError>>),
    /// An item of its id is being pushed already: wait for that, then try
    /// again.
    Busy,
}

impl Channels {
    /// Seed portable registry identities before declaration or any holder's first round.
    /// Descriptors for names not supplied again are omitted; the resume notice lists those names.
    pub(crate) fn restore(&self, descriptors: &[Value]) -> Result<(), String> {
        let mut seeds: Vec<ChannelSeed> = descriptors
            .iter()
            .map(|value| {
                serde_json::from_value(value.clone())
                    .map_err(|e| format!("external channel descriptor: {e}"))
            })
            .collect::<Result<_, _>>()?;
        let high = self.0.with(|state| {
            for seed in &mut seeds {
                if seed.kind == "reconciled" {
                    if seed.consumed.is_some()
                        || seed.acknowledged.is_some()
                        || !seed.unread.is_empty()
                        || !seed.unacknowledged.is_empty()
                        || !seed.acknowledged_items.is_empty()
                        || !seed.received.is_empty()
                        || !seed.outstanding.is_empty()
                        || !seed.released_results.is_empty()
                        || !seed.settled.is_empty()
                    {
                        return Err(format!(
                            "channel {:?}: reconciliation-only descriptor contains saved positions",
                            seed.name
                        ));
                    }
                    if let Some(chan) = state.find(&seed.name) {
                        seed.kind = chan.definition.kind.to_string();
                        seed.direction = chan.definition.kind.direction().map(|d| d.to_string());
                    }
                }
            }
            let mut names = std::collections::BTreeSet::new();
            for seed in &seeds {
                if !names.insert(&seed.name) {
                    return Err(format!("duplicate channel descriptor {:?}", seed.name));
                }
                if let Some(chan) = state.find(&seed.name) {
                    seed.validate(chan)?;
                }
            }
            let mut request_ids = std::collections::BTreeSet::new();
            for seed in &seeds {
                for id in seed
                    .unread
                    .iter()
                    .filter(|i| i.delivery.kind == "request")
                    .map(|i| i.delivery.id)
                    .chain(seed.received.iter().chain(&seed.settled).map(|r| r.request))
                    .chain(seed.outstanding.iter().map(|r| r.request))
                    .chain(seed.released_results.iter().map(|r| r.request))
                    .chain(
                        seed.reconciled
                            .iter()
                            .filter(|i| i.delivery.kind == "request")
                            .map(|i| i.delivery.id),
                    )
                {
                    if !request_ids.insert(id) {
                        return Err(format!("duplicate restored request id {id}"));
                    }
                }
            }
            let mut high = 0;
            for seed in seeds {
                let Some(chan) = state.find_mut(&seed.name) else {
                    continue;
                };
                // Explicit sparse acknowledgements override a consumed prefix
                // entry for the same identity. Classify each record once.
                let acknowledged: HashSet<_> = seed
                    .acknowledged_items
                    .iter()
                    .map(|item| item.item.as_str())
                    .collect();
                for item in seed
                    .consumed
                    .iter()
                    .chain(&seed.acknowledged)
                    .chain(&seed.unacknowledged)
                    .chain(&seed.acknowledged_items)
                {
                    let item = item.inbound();
                    let position = if acknowledged.contains(item.item.as_str())
                        || seed.acknowledged.as_ref().is_some_and(|a| {
                            a.delivery.id >= item.delivery.message().unwrap().get()
                        }) {
                        Position::Acknowledged
                    } else {
                        Position::Consumed
                    };
                    high = high.max(item.delivery.message().unwrap().get());
                    chan.record_item(item.item.clone(), Taken::Queued(item.delivery, position));
                    chan.deliveries.insert(
                        item.delivery.message().unwrap(),
                        (item.item, item.reference),
                    );
                    chan.index_message(item.delivery.message().unwrap(), position);
                }
                chan.consumed = seed.consumed.as_ref().map(SeedItem::inbound);
                chan.acknowledged = seed.acknowledged.as_ref().map(SeedItem::inbound);
                for item in &seed.unread {
                    high = high.max(item.delivery.id);
                    if let Some(id) = item.inbound().delivery.message() {
                        chan.index_message(id, Position::Unread);
                    }
                    chan.awaiting_redelivery
                        .insert(item.item.clone(), item.inbound());
                }
                for request in &seed.received {
                    high = high.max(request.request);
                    // The old holder consumed this payload, not the fresh interpreter.
                    // Preserve its durable identity until the backend redelivers its body;
                    // do not suppress that first delivery or invent a bodyless handle.
                    chan.awaiting_redelivery.insert(
                        request.item.clone(),
                        InboundItem {
                            item: request.item.clone(),
                            delivery: DeliveryId::Request(AgentRequestId::new(request.request)),
                            reference: request.reference.clone(),
                        },
                    );
                }
                for request in &seed.settled {
                    high = high.max(request.request);
                    chan.record_item(
                        request.item.clone(),
                        Taken::Queued(
                            DeliveryId::Request(AgentRequestId::new(request.request)),
                            Position::Settled,
                        ),
                    );
                    chan.finished.insert(
                        request.request,
                        Finished {
                            end: RequestEnd::Accepted,
                            agent: None,
                            settle: None,
                            problems: Vec::new(),
                            owed: None,
                        },
                    );
                }
                for result in &seed.released_results {
                    high = high.max(result.request).max(result.item);
                    chan.finished.insert(
                        result.request,
                        Finished {
                            end: RequestEnd::named(&result.outcome),
                            agent: None,
                            settle: None,
                            problems: Vec::new(),
                            owed: None,
                        },
                    );
                    chan.released_results.insert(result.request, result.clone());
                }
                for request in &seed.outstanding {
                    high = high.max(request.request).max(request.item);
                    chan.restored_results.insert(
                        request.request,
                        RestoredResult {
                            item: request.item,
                            reference: request.reference.clone(),
                            holder: None,
                            observation: RestoredObservation::Awaiting,
                        },
                    );
                    chan.outgoing.insert(
                        request.request,
                        Outgoing {
                            question: None,
                            agent: request.agent.clone(),
                            item: MessageId::new(request.item),
                            reference: request.reference.clone(),
                            state: match request.state.as_str() {
                                "waiting" => Out::Waiting,
                                "uncertain_withdrawal" => Out::Doubtful,
                                _ => Out::Uncertain,
                            },
                        },
                    );
                }
                for item in &seed.reconciled {
                    high = high.max(item.delivery.id);
                    let position = if item.delivery.kind == "message" {
                        Position::Consumed
                    } else {
                        Position::Settled
                    };
                    chan.record_item(
                        item.item.clone(),
                        Taken::Queued(item.inbound().delivery, position),
                    );
                    if position == Position::Settled {
                        chan.finished.insert(
                            item.delivery.id,
                            Finished {
                                end: RequestEnd::Accepted,
                                agent: None,
                                settle: None,
                                problems: Vec::new(),
                                owed: None,
                            },
                        );
                    }
                }
                chan.restored = Some(seed);
            }
            Ok(high)
        })?;
        self.0.interpreter.reserve_ids_through(high);
        Ok(())
    }

    /// Apply authoritative newer channel positions without posting messages or sending requests.
    pub(crate) fn reconcile_positions(
        descriptors: &mut Vec<Value>,
        facts: &[super::ReconciliationFact],
    ) -> Result<(), String> {
        // Keep the original slots, including malformed duplicates, rather than
        // collecting records into identity-keyed maps that would discard them.
        // Each alias visits a slot at most once; removing a record never shifts
        // the remaining records or changes their serialized order.
        struct Slots<T> {
            values: Vec<Option<T>>,
            aliases: HashMap<String, VecDeque<usize>>,
        }
        impl<T> Slots<T> {
            fn new(values: Vec<T>, keys: impl Fn(&T) -> Vec<String>) -> Self {
                let mut aliases: HashMap<String, VecDeque<usize>> = HashMap::new();
                for (index, value) in values.iter().enumerate() {
                    for key in keys(value) {
                        aliases.entry(key).or_default().push_back(index);
                    }
                }
                Self {
                    values: values.into_iter().map(Some).collect(),
                    aliases,
                }
            }

            fn first(&mut self, key: &str) -> Option<T> {
                let indices = self.aliases.get_mut(key)?;
                while let Some(index) = indices.pop_front() {
                    if let Some(value) = self.values[index].take() {
                        return Some(value);
                    }
                }
                None
            }

            fn matching(&mut self, key: &str) -> impl Iterator<Item = T> + '_ {
                self.aliases
                    .remove(key)
                    .into_iter()
                    .flatten()
                    .filter_map(move |index| self.values[index].take())
            }

            fn finish(self) -> Vec<T> {
                self.values.into_iter().flatten().collect()
            }
        }

        fn request_keys(id: u64, item: &str) -> Vec<String> {
            let mut keys = vec![id.to_string()];
            if keys[0] != item {
                keys.push(item.to_string());
            }
            keys
        }

        struct IndexedSeed {
            seed: ChannelSeed,
            unread: Slots<SeedItem>,
            received: Slots<SeedReceived>,
            outstanding: Slots<SeedOutstanding>,
            unread_ids: BTreeMap<u64, usize>,
            known_messages: HashSet<String>,
            settled: HashSet<String>,
            reconciled: HashSet<String>,
            released: HashSet<String>,
        }
        impl IndexedSeed {
            fn new(mut seed: ChannelSeed) -> Self {
                let mut unread_ids = BTreeMap::new();
                for item in &seed.unread {
                    *unread_ids.entry(item.delivery.id).or_default() += 1;
                }
                let known_messages = seed
                    .unacknowledged
                    .iter()
                    .chain(&seed.acknowledged_items)
                    .chain(&seed.reconciled)
                    .chain(seed.acknowledged.iter())
                    .map(|item| item.item.clone())
                    .collect();
                let settled = seed
                    .settled
                    .iter()
                    .flat_map(|r| request_keys(r.request, &r.item))
                    .collect();
                let reconciled = seed.reconciled.iter().map(|i| i.item.clone()).collect();
                let released = seed
                    .released_results
                    .iter()
                    .map(|r| r.request.to_string())
                    .collect();
                let unread = Slots::new(std::mem::take(&mut seed.unread), |item| {
                    let mut keys = vec![format!("item:{}", item.item)];
                    if item.delivery.kind == "request" {
                        keys.extend(
                            request_keys(item.delivery.id, &item.item)
                                .into_iter()
                                .map(|key| format!("request:{key}")),
                        );
                    }
                    keys
                });
                let received = Slots::new(std::mem::take(&mut seed.received), |r| {
                    request_keys(r.request, &r.item)
                });
                let outstanding = Slots::new(std::mem::take(&mut seed.outstanding), |r| {
                    vec![r.request.to_string()]
                });
                Self {
                    seed,
                    unread,
                    received,
                    outstanding,
                    unread_ids,
                    known_messages,
                    settled,
                    reconciled,
                    released,
                }
            }

            fn finish(mut self) -> ChannelSeed {
                self.seed.unread = self.unread.finish();
                self.seed.received = self.received.finish();
                self.seed.outstanding = self.outstanding.finish();
                self.seed
            }
        }

        fn remove_gap(ids: &mut BTreeMap<u64, usize>, id: u64) {
            let count = ids
                .get_mut(&id)
                .expect("every unread slot has an indexed ID");
            *count -= 1;
            if *count == 0 {
                ids.remove(&id);
            }
        }

        let seeds: Vec<ChannelSeed> = descriptors
            .iter()
            .map(|value| {
                serde_json::from_value(value.clone())
                    .map_err(|e| format!("external channel descriptor: {e}"))
            })
            .collect::<Result<_, _>>()?;
        // Facts may remove outstanding records entirely. Reject duplicate
        // identities before that removal can hide malformed saved state from
        // restore's validator. Prefix aliases are intentionally not primary
        // records: consumed/acknowledged may repeat a sparse receipt.
        let mut names = HashSet::new();
        let mut requests = HashSet::new();
        for seed in &seeds {
            if !names.insert(&seed.name) {
                return Err(format!("duplicate channel descriptor {:?}", seed.name));
            }
            let duplicate =
                || format!("channel {:?}: duplicate reconciliation identity", seed.name);
            let mut items = HashSet::new();
            let mut ids = HashSet::new();
            for item in seed
                .unread
                .iter()
                .chain(&seed.unacknowledged)
                .chain(&seed.acknowledged_items)
                .chain(&seed.reconciled)
            {
                // Prefix slots may alias a sparse receipt, but may not rename or renumber
                // it. Check these two anchors before facts can replace a prefix and hide a
                // malformed identity. This adds constant work per receipt, not a history scan.
                for prefix in seed.consumed.iter().chain(seed.acknowledged.iter()) {
                    if (prefix.item == item.item || prefix.delivery.id == item.delivery.id)
                        && (prefix.item != item.item
                            || prefix.delivery.id != item.delivery.id
                            || prefix.delivery.kind != item.delivery.kind)
                    {
                        return Err(format!(
                            "channel {:?}: inconsistent prefix receipt identity",
                            seed.name
                        ));
                    }
                }
                if !items.insert(item.item.as_str())
                    || !ids.insert(item.delivery.id)
                    || (item.delivery.kind == "request" && !requests.insert(item.delivery.id))
                {
                    return Err(duplicate());
                }
            }
            for r in seed.received.iter().chain(&seed.settled) {
                if !items.insert(r.item.as_str())
                    || !ids.insert(r.request)
                    || !requests.insert(r.request)
                {
                    return Err(duplicate());
                }
            }
            for id in seed
                .outstanding
                .iter()
                .map(|r| r.request)
                .chain(seed.released_results.iter().map(|r| r.request))
            {
                if !ids.insert(id) || !requests.insert(id) {
                    return Err(duplicate());
                }
            }
        }
        let mut high = seeds.iter().map(ChannelSeed::highest_id).max().unwrap_or(0);
        for fact in facts {
            if let super::ReconciledFact::RequestAnswered { request_id, .. } = &fact.fact
                && let Ok(id) = request_id.parse::<u64>()
                && id <= i64::MAX as u64
            {
                high = high.max(id);
            }
        }
        // The checkpoint has no delivery identity for a newer item. Give its suppression
        // receipt a fresh local identity, never a payload, queue entry, or saved watermark.
        let mut tombstone = |item: &str, kind: &str| -> Result<SeedItem, String> {
            high = high
                .checked_add(1)
                .filter(|id| *id <= i64::MAX as u64)
                .ok_or("reconciled channel identities exceed the supported range")?;
            Ok(SeedItem {
                item: item.into(),
                delivery: SeedDelivery {
                    kind: kind.into(),
                    id: high,
                },
                reference: None,
            })
        };
        let mut channels = HashMap::new();
        let mut seeds: Vec<_> = seeds
            .into_iter()
            .enumerate()
            .map(|(index, seed)| {
                channels.insert(seed.name.clone(), index);
                IndexedSeed::new(seed)
            })
            .collect();
        for fact in facts {
            let channel = match &fact.fact {
                super::ReconciledFact::MessageConsumed { channel, .. }
                | super::ReconciledFact::RequestAnswered { channel, .. } => channel,
                _ => continue,
            };
            let index = *channels.entry(channel.clone()).or_insert_with(|| {
                seeds.push(IndexedSeed::new(
                    serde_json::from_value(json!({"name":channel, "kind":"reconciled"}))
                        .expect("empty reconciliation descriptor"),
                ));
                seeds.len() - 1
            });
            let indexed = &mut seeds[index];
            match &fact.fact {
                super::ReconciledFact::MessageConsumed { item_id, .. } => {
                    if let Some(item) = indexed.unread.first(&format!("item:{item_id}")) {
                        if item.delivery.kind != "message" {
                            return Err(format!(
                                "channel {channel:?}: a message-consumed fact names a request"
                            ));
                        }
                        remove_gap(&mut indexed.unread_ids, item.delivery.id);
                        // Advance only when this fact skips no remaining unread identity.
                        let advances = indexed
                            .unread_ids
                            .first_key_value()
                            .is_none_or(|(id, _)| *id > item.delivery.id)
                            && indexed
                                .seed
                                .consumed
                                .as_ref()
                                .is_none_or(|i| i.delivery.id < item.delivery.id);
                        let previous = if advances {
                            indexed.seed.consumed.replace(item.clone())
                        } else {
                            None
                        };
                        if let Some(previous) = previous
                            && !indexed.known_messages.contains(&previous.item)
                        {
                            // A legacy receipt may exist only in the prefix slot being replaced.
                            indexed.known_messages.insert(previous.item.clone());
                            indexed.seed.unacknowledged.push(previous);
                        }
                        indexed.known_messages.insert(item.item.clone());
                        indexed.seed.unacknowledged.push(item);
                    } else if !indexed.known_messages.contains(item_id)
                        && indexed
                            .seed
                            .consumed
                            .as_ref()
                            .is_none_or(|i| i.item != *item_id)
                    {
                        indexed.seed.reconciled.push(tombstone(item_id, "message")?);
                        indexed.reconciled.insert(item_id.clone());
                        indexed.known_messages.insert(item_id.clone());
                    }
                }
                super::ReconciledFact::RequestAnswered { request_id, .. } => {
                    // Removing matching slots is linear only in records removed,
                    // not in all historical receipts for every inherited fact.
                    for _ in indexed.outstanding.matching(request_id) {}
                    for r in indexed.received.matching(request_id) {
                        indexed.settled.extend(request_keys(r.request, &r.item));
                        indexed.seed.settled.push(r);
                    }
                    for item in indexed.unread.matching(&format!("request:{request_id}")) {
                        remove_gap(&mut indexed.unread_ids, item.delivery.id);
                        indexed
                            .settled
                            .extend(request_keys(item.delivery.id, &item.item));
                        indexed.seed.settled.push(SeedReceived {
                            request: item.delivery.id,
                            item: item.item,
                            reference: item.reference,
                        });
                    }
                    if !indexed.settled.contains(request_id)
                        && !indexed.reconciled.contains(request_id)
                        && !indexed.released.contains(request_id)
                    {
                        indexed
                            .seed
                            .reconciled
                            .push(tombstone(request_id, "request")?);
                        indexed.reconciled.insert(request_id.clone());
                        indexed.known_messages.insert(request_id.clone());
                    }
                }
                _ => unreachable!("only channel facts reach this match"),
            }
        }
        *descriptors = seeds.into_iter().map(|s| json!(s.finish())).collect();
        Ok(())
    }

    /// Capture durable positions before ending local handles. The caller holds the
    /// lifecycle pause and interpreter cut hold; suspension is irreversible even if
    /// staging or publication subsequently fails. Backend calls and kernel acks are bounded.
    pub(crate) async fn cut_positions(&self, sleep: bool) -> Result<Value, String> {
        if !sleep {
            return self.cut_positions_inner(false).await;
        }
        // Dropping a save's deadline future cannot undo a withdrawal already dispatched.
        // The bounded task owns its registry debt until backend and kernel acknowledgements.
        let channels = self.clone();
        tokio::spawn(async move { channels.cut_positions_inner(true).await })
            .await
            .map_err(|error| format!("external suspension task failed: {error}"))?
    }

    async fn cut_positions_inner(&self, sleep: bool) -> Result<Value, String> {
        let (mut seeds, inbound, outbound, _suspension) = {
            let _admission = self.0.lifecycle.cut_admission();
            let blockers = self.cut_blockers();
            if !blockers.is_empty() {
                return Err(blockers.join("; "));
            }
            let state = self.0.state.borrow();
            let seeds: Vec<_> = state
                .channels
                .iter()
                .map(ChannelSeed::from_channel)
                .collect();
            let mut inbound = Vec::new();
            let mut outbound = Vec::new();
            for chan in &state.channels {
                for (&id, asked) in &chan.asked {
                    if chan.open(id) {
                        inbound.push((
                            chan.definition.name.clone(),
                            id,
                            chan.holder.clone().unwrap_or_default(),
                            asked.item.clone(),
                            chan.definition.call_timeout,
                        ));
                    }
                }
                for (&id, out) in &chan.outgoing {
                    outbound.push((
                        out.withdrawal(&chan.definition.name, id, WithdrawEnd::Suspended),
                        out.agent.clone(),
                        chan.calls(),
                    ));
                }
            }
            drop(state);
            let suspension = sleep.then(|| {
                self.0.with(|state| state.suspending += 1);
                SuspensionGuard(Arc::clone(&self.0))
            });
            (seeds, inbound, outbound, suspension)
        };
        let mut dispositions = Vec::new();
        if sleep {
            for (channel, id, agent, item, bound) in inbound {
                tokio::time::timeout(
                    POST_TIMEOUT,
                    self.0.interpreter.suspend_channel_request(
                        &agent,
                        id,
                        "suspended",
                        Value::Null,
                    ),
                )
                .await
                .map_err(|e| {
                    format!("external request {id} suspension acknowledgement timed out: {e}")
                })?
                .map_err(|e| {
                    format!("external request {id} suspension may have taken effect: {e}")
                })?;
                // agent.ended queues the ordered, idempotent Settled notice. Wait only
                // a bounded time, not for the session-long notice retry loop.
                let mut state = self.0.state.subscribe();
                tokio::time::timeout(bound, state.wait_for(|state| {
                    state.find(&channel).is_some_and(|chan| {
                        chan.finished.contains_key(&id) && !chan.asked.contains_key(&id)
                    })
                })).await.map_err(|_| format!(
                    "external request {id} remains suspended; backend suspension acknowledgement timed out"
                ))?.map_err(|e| format!("external request {id} remains suspended: {e}"))?;
                let end = {
                    let state = self.0.state.borrow();
                    let chan = state.find(&channel).expect("declared channel");
                    let end = chan
                        .finished
                        .get(&id)
                        .expect("terminal acknowledgement")
                        .end;
                    // A reply may have won before the cut's terminal control line. Its
                    // settled receipt, not the old open position, is authoritative.
                    if end != RequestEnd::Suspended
                        && let Some(seed) = seeds.iter_mut().find(|seed| seed.name == channel)
                    {
                        *seed = ChannelSeed::from_channel(chan);
                    }
                    end
                };
                dispositions.push(json!({"kind":"external_inbound", "id":id.to_string(),
                    "channel":channel,"item":item,"disposition":end}));
            }
            for (withdrawal, agent, calls) in outbound {
                let channel = withdrawal.channel.clone();
                let id = withdrawal.request.get();
                // Reserve withdrawal once before awaiting: cancellation or shutdown
                // must not ask the backend a second time for the same local handle.
                let reserved = self.0.with(|state| {
                    let chan = state.find_mut(&channel)?;
                    let out = chan.outgoing.get_mut(&id)?;
                    if out.state != Out::Waiting {
                        return None;
                    }
                    out.state = Out::Withdrawing;
                    chan.cut_withdrawals.insert(id, false);
                    chan.withdrawing += 1;
                    Some(())
                });
                if reserved.is_none() {
                    return Err(format!(
                        "external request {id} changed while preparing suspension"
                    ));
                }
                let answer = self
                    .0
                    .call(&calls, || calls.backend.withdrawn(withdrawal))
                    .await;
                self.0.with(|state| {
                    if let Some(chan) = state.find_mut(&channel) {
                        chan.withdrawing -= 1;
                        chan.cut_withdrawals.insert(id, answer.is_ok());
                        if let Some(row) = chan.at_close(id)
                            && matches!(
                                row.end,
                                RequestEnd::Suspended | RequestEnd::Released | RequestEnd::Closed
                            )
                        {
                            row.acknowledged = answer.is_ok();
                        }
                        if let Some(out) = chan.outgoing.get_mut(&id) {
                            out.state = if answer.is_ok() {
                                Out::Ending
                            } else {
                                Out::Doubtful
                            };
                        }
                    }
                });
                let (outcome, value) = match &answer {
                    Ok(WithdrawAnswer::Replied(value)) => ("accepted", value.clone()),
                    Ok(WithdrawAnswer::Failed(error)) => ("failed", json!(error)),
                    Ok(WithdrawAnswer::Withdrawn) | Err(_) => ("suspended", Value::Null),
                };
                // Register the bounded result before waking its waiter: an observation
                // can reach the reader before the control acknowledgement does. Any prior
                // terminal belongs to another winner, even if its outcome kind is the same:
                // never overwrite or recreate that winner's (possibly observed) result.
                if outcome != "suspended" {
                    let result = if value.to_string().len() > MESSAGE_MAX {
                        json!({"id":id,"agent":agent,"channel":channel,"outcome":outcome,
                            "unsupported":"backend result exceeds the message bound"})
                    } else if outcome == "accepted" {
                        json!({"id":id,"agent":agent,"channel":channel,"outcome":outcome,"value":value})
                    } else {
                        json!({"id":id,"agent":agent,"channel":channel,"outcome":outcome,"error":value})
                    };
                    self.0.with(|state| {
                        if let Some(chan) = state.find_mut(&channel)
                            && !chan.finished.contains_key(&id)
                        {
                            chan.cut_results.insert(id, result);
                        }
                    });
                }
                let acknowledged = tokio::time::timeout(POST_TIMEOUT, self.0.interpreter.suspend_channel_request(&agent, id, outcome, value.clone()))
                    .await.map_err(|e| format!("external request {id} withdrawal took effect; kernel end acknowledgement timed out: {e}"))
                    .and_then(|ack| ack.map_err(|e| format!("external request {id} withdrawal took effect; kernel end unconfirmed: {e}")));
                // A terminal may beat the backend answer, or arrive before an acknowledgement
                // that fails (including missing work). Reconcile on every return path, not only
                // successful controls. With no terminal yet, keep the receipt for a late end.
                let end = self.0.with(|state| {
                    let chan = state.find_mut(&channel)?;
                    chan.reconcile_cut_result(id);
                    chan.finished.get(&id).map(|finished| finished.end)
                });
                acknowledged?;
                if end != Some(RequestEnd::named(outcome)) {
                    return Err(format!(
                        "external request {id} withdrawal took effect but its terminal end was {end:?}"
                    ));
                }
                if outcome != "suspended" {
                    self.0.with(|state| {
                        if let Some(chan) = state.find_mut(&channel) {
                            chan.observe_restored(&agent, id);
                        }
                    });
                    if let Some(seed) = seeds.iter_mut().find(|seed| seed.name == channel) {
                        seed.outstanding.retain(|request| request.request != id);
                    }
                    if value.to_string().len() > MESSAGE_MAX {
                        return Err(format!(
                            "external request {id} ended {outcome}, but its result exceeds the message bound"
                        ));
                    }
                }
                dispositions.push(json!({"kind":"external_outbound", "id":id.to_string(),
                    "channel":channel,"disposition":outcome}));
                if let Err(error) = answer {
                    return Err(format!(
                        "external request {id} remains suspended; backend withdrawal unconfirmed: {error}"
                    ));
                }
            }
        }
        for record in cut_position_records(&seeds, sleep) {
            if !dispositions
                .iter()
                .any(|ended| ended["kind"] == record["kind"] && ended["id"] == record["id"])
            {
                dispositions.push(record);
            }
        }
        let results = self.current_cut_results();
        Ok(json!({"positions": seeds, "accepted_results": results, "dispositions": dispositions}))
    }

    /// One post-hold view of identities and their nonterminal dispositions.
    pub(crate) fn cut_position_snapshot(&self, sleep: bool) -> (Vec<Value>, Vec<Value>) {
        let state = self.0.state.borrow();
        let seeds: Vec<_> = state
            .channels
            .iter()
            .map(ChannelSeed::from_channel)
            .collect();
        let records = cut_position_records(&seeds, sleep);
        (seeds.into_iter().map(|seed| json!(seed)).collect(), records)
    }

    /// Accepted backend results still uncollected now, not a pre-hold clone.
    pub(crate) fn current_cut_results(&self) -> Vec<Value> {
        self.0
            .state
            .borrow()
            .channels
            .iter()
            .flat_map(|chan| chan.cut_results.values().cloned())
            .collect()
    }

    /// Effects already applied, including work finishing after its save waiter was dropped.
    pub(crate) fn cut_effects(&self) -> Vec<Value> {
        let state = self.0.state.borrow();
        let mut effects = Vec::new();
        for chan in &state.channels {
            let channel = &chan.definition.name;
            for id in chan
                .suspended
                .unread
                .keys()
                .chain(chan.suspended.received.keys())
            {
                effects.push(json!({"kind":"external_inbound","id":id.to_string(),
                    "channel":channel,"disposition":"suspended"}));
            }
            for id in chan.suspended.outstanding.keys() {
                effects.push(json!({"kind":"external_outbound","id":id.to_string(),
                    "channel":channel,"disposition":"suspended"}));
            }
            for (id, result) in &chan.cut_results {
                if !chan.finished.get(id).is_some_and(|finished| {
                    finished.end
                        == RequestEnd::named(result["outcome"].as_str().unwrap_or_default())
                }) {
                    continue;
                }
                effects.push(json!({"kind":"external_outbound","id":id.to_string(),
                    "channel":channel,"disposition":result["outcome"]}));
            }
        }
        if state.suspending != 0 {
            effects.push(json!({"kind":"external","id":"suspension",
                "disposition":"in_progress"}));
        }
        effects
    }

    /// Registry descriptors captured at a continuation cut, with no live authority or payloads.
    pub(crate) fn restore_descriptors(&self) -> Vec<Value> {
        self.0.with(|state| {
            state
                .channels
                .iter()
                .map(|chan| json!(ChannelSeed::from_channel(chan)))
                .collect()
        })
    }

    pub(crate) fn question_id(&self, request: u64) -> String {
        self.0.question_ids.get(request)
    }

    pub(crate) fn name_question(&self, request: u64, name: Option<&str>) -> String {
        self.0.question_ids.asked(request, name)
    }

    /// The channels `declared`, each with its backend, for `interpreter`'s
    /// session: nothing is told the interpreter until [`Channels::declare`].
    /// `catalog` holds the session's skills, which an item may name.
    pub(crate) fn new(
        declared: Vec<(ChannelDefinition, Arc<dyn ChannelBackend>)>,
        interpreter: &Interpreter,
        lifecycle: &Arc<Lifecycle>,
        catalog: Option<Arc<Catalog>>,
    ) -> Self {
        let channels = declared
            .into_iter()
            .map(|(definition, backend)| Chan {
                definition,
                schemas: (None, None),
                sending: None,
                backend,
                permits: Arc::new(Semaphore::new(CALLS_MAX)),
                holder: None,
                question_holders: Default::default(),
                question_changes: Default::default(),
                closed: None,
                items: HashMap::new(),
                pushing: 0,
                awaiting_redelivery: BTreeMap::new(),
                restored: None,
                restored_ready: false,
                restored_results: HashMap::new(),
                released_results: BTreeMap::new(),
                asked: BTreeMap::new(),
                ending_inbound: BTreeSet::new(),
                ending_outbound: BTreeSet::new(),
                outgoing: BTreeMap::new(),
                finished: HashMap::new(),
                suspended: SuspendedPositions::default(),
                cut_results: BTreeMap::new(),
                cut_withdrawals: HashMap::new(),
                requests_after_close: Vec::new(),
                withdrawing: 0,
                deliveries: BTreeMap::new(),
                unread_messages: BTreeSet::new(),
                consumed_messages: BTreeSet::new(),
                acknowledged_messages: BTreeSet::new(),
                consumed: None,
                acknowledged: None,
                delivered: 0,
                unread: 0,
                flights: BTreeMap::new(),
                uncertain: BTreeMap::new(),
                resolving: 0,
                sent: BTreeMap::new(),
                after_close: Vec::new(),
                uncertain_at_close: Vec::new(),
                notices: VecDeque::new(),
                notifying: false,
            })
            .collect();
        let table = Arc::new(Table {
            question_ids: Default::default(),
            events: lifecycle.events().clone(),
            lifecycle: Arc::clone(lifecycle),
            catalog,
            interpreter: interpreter.downgrade(),
            to_interpreter: interpreter.relay_line(),
            state: watch::Sender::new(State {
                channels,
                closed: false,
                suspending: 0,
            }),
            rounds: OnceLock::new(),
            closing: CancellationToken::new(),
            stopping: CancellationToken::new(),
            settles: std::sync::atomic::AtomicU64::new(0),
        });
        // Weak: the lifecycle keeps its closers, and the table keeps it.
        let weak = Arc::downgrade(&table);
        lifecycle.on_close(Arc::new(move |_| {
            if let Some(table) = weak.upgrade() {
                table.admission_closed();
            }
        }));
        Self(table)
    }

    /// Tell the interpreter the channels, before any kernel opens, and wait
    /// within `bound` for each to be made -- a typed contract imports the
    /// application's code -- then push each definition's initial items, in
    /// order. Nothing is told for a session with none. `Err` says why the
    /// session cannot start: a channel the interpreter could not make, or an
    /// initial item one refused.
    pub(crate) async fn declare(
        &self,
        interpreter: &Interpreter,
        bound: Duration,
    ) -> Result<(), String> {
        // The initial items are the channels' to push once, and no definition
        // keeps them after.
        let (entries, initial) = self.0.with(|state| {
            let entries: Vec<Value> = state
                .channels
                .iter()
                .map(|chan| {
                    let mut entry = chan.definition.entry();
                    if let Some(seed) = &chan.restored {
                        entry["restored"] = json!(seed);
                    }
                    entry
                })
                .collect();
            let initial: Vec<(String, Inbound)> = state
                .channels
                .iter_mut()
                .flat_map(|chan| {
                    let name = chan.definition.name.clone();
                    std::mem::take(&mut chan.definition.initial)
                        .into_iter()
                        .map(move |item| (name.clone(), item))
                })
                .collect();
            (entries, initial)
        });
        if entries.is_empty() {
            return Ok(());
        }
        // The table's downgraded interpreter weakens stdin, not its callback table.
        // A strong capture here would retain both tables, including question IDs.
        let hook = Arc::downgrade(&self.0);
        interpreter.attach_channels(Arc::new(move |line: Value| {
            if let Some(table) = hook.upgrade() {
                table.line(line);
            }
        }));
        let schemas = interpreter
            .declare_channels(Value::Array(entries), bound)
            .await
            .map_err(|e| e.to_string())?;
        self.0.with(|state| -> Result<(), String> {
            for chan in &mut state.channels {
                let of = &schemas[&chan.definition.name];
                let text = |direction: &str| of[direction].as_str().map(str::to_string);
                chan.schemas = (text("receives"), text("sends"));
                if let Some(schema) = &chan.schemas.1 {
                    // Offline, as a service's schema is compiled: nothing outside it loads.
                    let compiled = serde_json::from_str(schema)
                        .map_err(|e| e.to_string())
                        .and_then(|schema: Value| {
                            jsonschema::options()
                                .offline()
                                .build(&schema)
                                .map_err(|e| e.to_string())
                        })
                        .map_err(|e| {
                            format!(
                                "channel {:?}'s sending type has a schema the host cannot check: \
                                 {e}",
                                chan.definition.name
                            )
                        })?;
                    chan.sending = Some(Arc::new(compiled));
                }
            }
            Ok(())
        })?;
        // Each is on its way, in order, as `deliver` returns: their answers are
        // then waited on together.
        let pushed: Vec<_> = initial
            .into_iter()
            .map(|(name, item)| {
                let id = item.item.clone();
                let answer = self.handle(&name).expect("declared").deliver(item);
                (name, id, answer)
            })
            .collect();
        for (name, id, answer) in pushed {
            answer
                .await
                .map_err(|e| format!("channel {name:?} refused its initial item {id:?}: {e}"))?;
        }
        Ok(())
    }

    /// Lend the channels the children registry's `rounds`.
    pub(crate) fn lend(&self, rounds: Rounds) {
        let _ = self.0.rounds.set(rounds);
    }

    /// The owner's end of the channel `name`, if the session declares it.
    pub(crate) fn handle(&self, name: &str) -> Option<Channel> {
        self.0.state.borrow().find(name)?;
        Some(Channel {
            table: Arc::clone(&self.0),
            name: name.to_string(),
        })
    }

    /// The plain channels `agent` holds whose arrivals are announced, as its
    /// announcer counts them: what waits unread, and every item ever queued.
    pub(crate) fn counts_of(&self, agent: &str) -> BTreeMap<String, Counts> {
        let mut counts: BTreeMap<String, Counts> = self
            .0
            .state
            .borrow()
            .channels
            .iter()
            // An inbound request channel's are counted from its holder's
            // requests, as every request of an agent's is.
            .filter(|chan| {
                chan.holder.as_deref() == Some(agent)
                    && chan.definition.wake != Wake::Silent
                    && chan.definition.kind == ChannelKind::Plain
            })
            .map(|chan| {
                (
                    chan.definition.name.clone(),
                    Counts {
                        pending: chan.unread,
                        delivered: chan.delivered,
                        requests: false,
                        restored: Vec::new(),
                        restored_omitted: 0,
                    },
                )
            })
            .collect();
        for chan in &self.0.state.borrow().channels {
            if let Some((delivered, unread)) = chan.question_changes.get(agent) {
                let restored: Vec<_> = unread
                    .iter()
                    .copied()
                    .filter(|id| {
                        chan.restored
                            .as_ref()
                            .is_some_and(|seed| seed.outstanding.iter().any(|r| r.request == *id))
                    })
                    .collect();
                let restored_omitted = restored.len().saturating_sub(8);
                let restored = restored.into_iter().take(8).collect();
                counts.insert(
                    chan.definition.name.clone(),
                    Counts {
                        pending: unread.len(),
                        delivered: *delivered,
                        requests: false,
                        restored,
                        restored_omitted,
                    },
                );
            }
        }
        counts
    }

    /// What `agent`'s instructions say of each channel it holds, in the order
    /// they were declared.
    pub(crate) fn manifest_of(&self, agent: &str) -> Vec<ExternalText> {
        self.0
            .state
            .borrow()
            .channels
            .iter()
            .filter(|chan| {
                chan.holder.as_deref() == Some(agent) || chan.question_holders.contains(agent)
            })
            .map(|chan| {
                let definition = &chan.definition;
                ExternalText {
                    name: definition.name.clone(),
                    kind: definition.kind,
                    receives: contract_text(&definition.receives, chan.schemas.0.as_deref()),
                    sends: contract_text(&definition.sends, chan.schemas.1.as_deref()),
                    description: definition.description.clone(),
                    wake: definition.wake,
                }
            })
            .collect()
    }

    /// Each channel `agent` sent on in its round `round`, with the items it
    /// sent, in order: the round's deliberate sends, read as the round ends.
    /// The registry keeps them for the agent's latest [`ROUNDS_KEPT`] rounds,
    /// as its handle keeps their facts, and drops what is older.
    pub(crate) fn sends_in(&self, agent: &str, round: u32) -> Vec<RoundSend> {
        let oldest = round.saturating_sub(ROUNDS_KEPT as u32 - 1);
        let key = (agent.to_string(), round);
        self.0.changing(|state| {
            let sends: Vec<RoundSend> = state
                .channels
                .iter_mut()
                .filter_map(|chan| {
                    chan.sent
                        .retain(|(sender, kept), _| sender != agent || *kept >= oldest);
                    let items = chan.sent.get(&key)?.clone();
                    Some(RoundSend::new(&chan.definition.name, items))
                })
                .collect();
            (sends, false)
        })
    }

    /// Each channel as the registry holds it now, in the order the owner
    /// declared them.
    /// Called under the lifecycle cut fence. One table borrow covers reservations and
    /// delivered positions, so Pushing -> Queued cannot disappear between separate snapshots.
    pub(crate) fn cut_blockers(&self) -> Vec<String> {
        if self.0.state.borrow().suspending != 0 {
            return vec!["external request suspension is still in progress".into()];
        }
        self.0
            .state
            .borrow()
            .channels
            .iter()
            .filter_map(|channel| {
                if let Some((id, result)) = channel.cut_results.iter().find(|(_, result)| result.get("unsupported").is_some()) {
                    return Some(format!("external channel {} request {id}: {}", channel.definition.name, result["unsupported"]));
                }
                if let Some((&id, _)) = channel.restored_results.iter()
                    .find(|(_, result)|result.observation == RestoredObservation::Unread) {
                    return Some(format!(
                        "external channel {} restored request {id} has an unobserved result; read runtime.continuation.restored[\"{id}\"] before saving",
                        channel.definition.name));
                }
                let open = (channel.definition.name == super::QUESTION_CHANNEL
                    && !channel.outgoing.is_empty())
                    || channel.withdrawing != 0
                    || channel.resolving != 0
                    || channel.pushing != 0
                    || !channel.ending_inbound.is_empty()
                    || !channel.ending_outbound.is_empty()
                    || !channel.notices.is_empty()
                    || !channel.flights.is_empty()
                    || channel.outgoing.values().any(|out| out.state != Out::Waiting)
                    || channel.restored_results.values().any(|result| result.observation == RestoredObservation::ObservedEarly)
                    || !channel.uncertain.is_empty();
                open.then(|| {
                    format!(
                        "external channel {} has open or reserved work",
                        channel.definition.name
                    )
                })
            })
            .collect()
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.0
            .state
            .borrow()
            .channels
            .iter()
            .map(|channel| channel.definition.name.clone())
            .collect()
    }

    pub(crate) fn snapshot(&self) -> Vec<ChannelSnapshot> {
        self.0
            .state
            .borrow()
            .channels
            .iter()
            .map(Chan::snapshot)
            .collect()
    }

    /// Admission has closed: ask, once, what became of each message whose
    /// send is uncertain, for the close's report. [`Channels::drained`] waits
    /// for the answers.
    pub(crate) fn resolve_uncertain(&self) {
        self.0.resolve_uncertain();
    }

    /// Resolves once no send, withdrawal or resolution is waiting on a
    /// backend, every request on a channel has ended, and every notice has
    /// been acknowledged.
    pub(crate) fn drained(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut state = self.0.state.subscribe();
        async move {
            let _ = state
                .wait_for(|state| {
                    state.suspending == 0
                        && state.channels.iter().all(|chan| {
                            chan.flights.is_empty()
                                && chan.notices.is_empty()
                                && chan.withdrawing == 0
                                && chan.resolving == 0
                                && !chan.requests_open()
                        })
                })
                .await;
        }
    }

    /// One line the interpreter sent about a request of an agent's on an
    /// inbound channel -- received, ended, or answered after it ended --
    /// which the children registry has recorded: what its backend is told.
    pub(crate) fn request_line(&self, line: &Value) {
        self.0.asked_line(line);
    }

    /// The session's drain has ended: give up on every send its backend has
    /// not answered -- each `uncertain` -- and on every notice.
    pub(crate) fn terminate(&self) {
        self.0.stopping.cancel();
    }

    /// What the close left on each channel: read last, once nothing more can
    /// reach the table.
    pub(crate) fn report(&self) -> Vec<ChannelClose> {
        self.terminate();
        let mut report = Vec::new();
        self.0.state.send_modify(|state| {
            for chan in &mut state.channels {
                let unread = chan
                    .messages_at(Position::Unread)
                    .map(|unread| unread.item)
                    .collect();
                let mut sends = std::mem::take(&mut chan.after_close);
                for (item, Flight { agent, .. }) in std::mem::take(&mut chan.flights) {
                    sends.push(SendAtClose {
                        item,
                        agent,
                        outcome: ItemOutcome::Uncertain,
                        reason: Some("the session ended before its backend answered".to_string()),
                    });
                }
                let unacknowledged = chan
                    .notices
                    .iter()
                    .filter_map(|notice| match notice {
                        Notice::Consumed(notice, _) => Some(notice.item.clone()),
                        Notice::Settled(..) => None,
                    })
                    .collect();
                let mut requests = std::mem::take(&mut chan.requests_after_close);
                // Nothing ended these: the interpreter was gone first.
                for (id, asked) in chan.asked.iter().filter(|(id, _)| chan.open(**id)) {
                    requests.push(ChannelRequestAtClose {
                        request: AgentRequestId::new(*id),
                        direction: Direction::Inbound,
                        item: Some(asked.item.clone()),
                        end: RequestEnd::Terminated,
                        acknowledged: false,
                    });
                }
                for id in chan.outgoing.keys() {
                    requests.push(ChannelRequestAtClose {
                        request: AgentRequestId::new(*id),
                        direction: Direction::Outbound,
                        item: None,
                        end: RequestEnd::Terminated,
                        acknowledged: false,
                    });
                }
                // None is left once the table has heard the close; listed all the same, so none
                // is lost.
                chan.list_doubts();
                let mut uncertain = std::mem::take(&mut chan.uncertain_at_close);
                uncertain.sort_by_key(|row| row.item);
                report.push(ChannelClose {
                    channel: chan.definition.name.clone(),
                    holder: chan.holder.clone(),
                    unread,
                    sends,
                    unacknowledged,
                    requests,
                    uncertain,
                });
            }
        });
        report
    }
}

impl Table {
    fn with<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let mut out = None;
        self.state.send_modify(|state| out = Some(change(state)));
        out.expect("the change ran")
    }

    /// [`Table::with`] for a change that may leave the state as it was: what
    /// waits on the state is woken only when `change` says it changed it.
    fn changing<T>(&self, change: impl FnOnce(&mut State) -> (T, bool)) -> T {
        let mut out = None;
        self.state.send_if_modified(|state| {
            let (value, changed) = change(state);
            out = Some(value);
            changed
        });
        out.expect("the change ran")
    }

    /// The events of `agent`, or, when there is none, the session's, which
    /// carry no subject: no agent is there to own them, the primary included.
    fn events_of(&self, agent: Option<&str>) -> Events {
        match agent {
            Some(agent) => self.events.for_agent(agent),
            None => self.events.for_session(),
        }
    }

    /// One line the interpreter sent about the session's channels, on its
    /// reader: recorded before the next is read.
    fn line(self: &Arc<Self>, mut line: Value) {
        let (Some(kind), Some(channel)) = (line["t"].as_str(), line["channel"].as_str()) else {
            tracing::warn!("ignored a channel line naming no channel: {line}");
            return;
        };
        let (kind, channel) = (kind.to_string(), channel.to_string());
        let agent = line["agent"].as_str().unwrap_or_default().to_string();
        match kind.as_str() {
            "channel.attached" => self.attached(&agent, &channel),
            "channel.ready" => {
                let _admission = self.lifecycle.cut_admission();
                self.with(|state| {
                    if let Some(chan) = state.find_mut(&channel)
                        && chan.holder.as_deref() == Some(&agent)
                    {
                        chan.restored_ready = true;
                    }
                });
            }
            "channel.detached" => self.detached(&agent, &channel),
            "channel.consumed" => match line["delivery"].as_u64() {
                Some(delivery) => self.consumed(
                    &agent,
                    &channel,
                    MessageId::new(delivery),
                    line["exec"].as_u64().map(ExecId::new),
                ),
                None => tracing::warn!("ignored a consumed notice naming no delivery: {line}"),
            },
            "channel.send" => match line["id"].as_u64() {
                Some(ask) => self.send(
                    &agent,
                    Waiter::Send(ask),
                    &channel,
                    line["body"].take(),
                    Vec::new(),
                ),
                None => tracing::warn!("ignored a send with no id: {line}"),
            },
            "channel.request" => match line["id"].as_u64() {
                Some(id) => self.send(
                    &agent,
                    Waiter::Request(id),
                    &channel,
                    line["body"].take(),
                    serde_json::from_value(line["chain"].take()).unwrap_or_default(),
                ),
                None => tracing::warn!("ignored a request with no id: {line}"),
            },
            "channel.withdraw" => match line["request"].as_u64() {
                Some(id) => self.withdraw(&channel, id),
                None => tracing::warn!("ignored a withdrawal naming no request: {line}"),
            },
            "channel.observed" => {
                let _admission = self.lifecycle.cut_admission();
                self.with(|state| {
                    let Some(chan) = state.find_mut(&channel) else {
                        return;
                    };
                    let Some(id) = line["request"].as_u64() else {
                        return;
                    };
                    if chan
                        .cut_results
                        .get(&id)
                        .is_some_and(|result| result["agent"] == agent)
                    {
                        chan.cut_results.remove(&id);
                    }
                    if chan.restored_results.contains_key(&id) {
                        chan.observe_restored(&agent, id);
                    } else if let Some((_, unread)) = chan.question_changes.get_mut(&agent) {
                        unread.remove(&id);
                    }
                });
            }
            "channel.ended" => match line["request"].as_u64() {
                Some(id) => self.outbound_ended(&agent, &channel, id, &line),
                None => tracing::warn!("ignored an end naming no request: {line}"),
            },
            "channel.resolve" => match line["id"].as_u64() {
                Some(ask) => self.resolve_asked(&agent, ask, &channel, &line),
                None => tracing::warn!("ignored a resolution with no id: {line}"),
            },
            _ => tracing::warn!("ignored a {kind} line, which nothing reads"),
        }
    }

    fn attached(self: &Arc<Self>, agent: &str, channel: &str) {
        let _admission = self.lifecycle.cut_admission();
        // Unclaim and the next claim run on different kernel threads. If the new attachment
        // reaches the host before the old detachment, retire the predecessor's restored
        // observation authority here rather than transferring its abandoned work implicitly.
        let superseded = self.with(|state| {
            let Some(chan) = state.find_mut(channel) else {
                return Vec::new();
            };
            if channel == super::QUESTION_CHANNEL {
                return Vec::new();
            }
            let old: Vec<_> = chan
                .restored_results
                .iter()
                .filter_map(|(&id, result)| {
                    let holder = result.holder.as_ref()?;
                    (holder != agent && result.observation != RestoredObservation::Released)
                        .then(|| (id, holder.clone()))
                })
                .collect();
            let waiting: Vec<_> = old
                .iter()
                .filter(|(id, _)| chan.outgoing.contains_key(id))
                .cloned()
                .collect();
            for (id, holder) in old {
                chan.release_restored(&holder, id);
            }
            waiting
        });
        for (id, holder) in superseded {
            self.outbound_ended_guarded(
                &holder,
                channel,
                id,
                &json!({"outcome":"released",
                "message":"the restored request's prior holder was replaced"}),
            );
        }
        let found = self.with(|state| {
            let chan = state.find_mut(channel)?;
            if chan.restored_results.values().any(|result| {
                result.holder.as_deref() == Some(agent)
                    && result.observation == RestoredObservation::Released
            }) {
                return None; // a late attachment cannot revive a released holder
            }
            if channel == super::QUESTION_CHANNEL {
                chan.question_holders.insert(agent.to_string());
            } else {
                chan.holder = Some(agent.to_string());
                chan.restored_ready = false;
                if let Some(seed) = &chan.restored {
                    for request in &seed.outstanding {
                        if let Some(out) = chan.outgoing.get_mut(&request.request) {
                            out.agent = agent.to_string();
                            if let Some(result) = chan.restored_results.get_mut(&request.request) {
                                result.holder = Some(agent.to_string());
                            }
                        }
                    }
                }
            }
            let definition = &chan.definition;
            Some(Payload::ChannelAttached {
                channel: channel.to_string(),
                kind: definition.kind.to_string(),
                direction: definition
                    .kind
                    .direction()
                    .map(|direction| direction.to_string()),
                receives: definition.receives.to_string(),
                sends: definition.sends.to_string(),
                bound: definition.bound,
                wake: definition.wake.to_string(),
            })
        });
        match found {
            Some(payload) => self.events.for_agent(agent).emit(payload),
            None => tracing::warn!("agent {agent} took channel {channel}, which is not declared"),
        }
    }

    fn detached(self: &Arc<Self>, agent: &str, channel: &str) {
        let _admission = self.lifecycle.cut_admission();
        let waiting = self.changing(|state| match state.find_mut(channel) {
            Some(chan)
                if chan.holder.as_deref() == Some(agent)
                    || chan.question_holders.contains(agent) =>
            {
                let owned: Vec<_> = chan
                    .restored_results
                    .iter()
                    .filter(|(_, result)| result.holder.as_deref() == Some(agent))
                    .map(|(&id, _)| id)
                    .collect();
                let waiting: Vec<_> = owned
                    .iter()
                    .copied()
                    .filter(|id| chan.outgoing.contains_key(id))
                    .collect();
                for id in owned {
                    chan.release_restored(agent, id);
                }
                chan.question_holders.remove(agent);
                chan.holder = None;
                chan.restored_ready = false;
                for flight in chan.flights.values().filter(|flight| flight.agent == agent) {
                    flight.unsent.cancel();
                }
                (waiting, true)
            }
            _ => (Vec::new(), false),
        });
        // A release normally tells its terminal ends first. If detachment wins the race,
        // finalize locally now; a late end is idempotent and cannot resurrect unread state.
        for id in waiting {
            self.outbound_ended_guarded(
                agent,
                channel,
                id,
                &json!({"outcome":"released",
                "message":"the restored request's holder was released"}),
            );
        }
    }

    /// Begin pushing `item` on `name`.
    fn push(self: &Arc<Self>, name: &str, item: &Inbound) -> Push {
        let _admission = self.lifecycle.cut_admission();
        // Read before the channels' state is locked: the close is the host's
        // table's, which is locked before it, never after.
        let closing = self.lifecycle.closed().is_some();
        let paused = self.lifecycle.paused();
        // `None` once the item is reserved, to post.
        let begun = self.with(|state| {
            let Some(chan) = state.find_mut(name) else {
                return Some(Push::Answered(Err(DeliverError::UnknownChannel(
                    name.to_string(),
                ))));
            };
            match chan.items.get(&item.item) {
                Some(Taken::Pushing) => return Some(Push::Busy),
                Some(Taken::Queued(delivery, position)) => {
                    return Some(Push::Answered(Ok(Delivered::Repeat {
                        delivery: *delivery,
                        position: *position,
                    })));
                }
                None => {}
            }
            if paused {
                return Some(Push::Answered(Err(DeliverError::Paused)));
            }
            let unfit = match (chan.definition.kind, item.kind) {
                (ChannelKind::Plain, ItemKind::Message)
                | (ChannelKind::Request(Direction::Inbound), ItemKind::Request) => None,
                (ChannelKind::Request(Direction::Outbound), kind) => Some(format!(
                    "a {kind} on an outbound request channel, which carries its holder's \
                     requests: settle each with `Channel::settle`"
                )),
                (ChannelKind::Plain, kind) => Some(format!(
                    "a {kind} on a plain channel, which carries messages"
                )),
                (_, kind) => Some(format!(
                    "a {kind} on an inbound request channel, which carries requests"
                )),
            };
            let refused = if let Some(reason) = &chan.closed {
                DeliverError::Closed(reason.clone())
            } else if closing {
                DeliverError::Closed("the session is closing".to_string())
            } else if let Some(unfit) = unfit {
                DeliverError::Contract(vec![unfit])
            } else if item.kind == ItemKind::Request && item.skill.is_some() {
                DeliverError::Contract(vec!["a request names no skill".to_string()])
            } else {
                chan.record_item(item.item.clone(), Taken::Pushing);
                return None;
            };
            Some(Push::Answered(Err(refused)))
        });
        if let Some(push) = begun {
            return push;
        }
        match self.post(name, item) {
            Ok(answered) => Push::Started(answered),
            Err(refused) => {
                self.with(|state| {
                    if let Some(chan) = state.find_mut(name) {
                        chan.forget_item(&item.item);
                    }
                });
                Push::Answered(Err(refused))
            }
        }
    }

    /// Post `item`, reserved on `name`, to the interpreter, and resolve the
    /// reservation once it answers, whoever still waits for it.
    fn post(
        self: &Arc<Self>,
        name: &str,
        item: &Inbound,
    ) -> Result<oneshot::Receiver<Result<Delivered, DeliverError>>, DeliverError> {
        let source = match &item.skill {
            None => None,
            Some(skill) => match self
                .catalog
                .as_ref()
                .and_then(|catalog| catalog.directed(skill))
            {
                Some((source, _)) => Some(source),
                None => return Err(DeliverError::UnknownSkill(skill.clone())),
            },
        };
        let body = item.body.to_string();
        if body.len() > MESSAGE_MAX {
            return Err(DeliverError::Contract(vec![format!(
                "$: the body is {} bytes as JSON, past the {MESSAGE_MAX} a channel carries",
                body.len()
            )]));
        }
        let saved = self.with(|state| {
            state
                .find(name)
                .and_then(|chan| chan.awaiting_redelivery.get(&item.item))
                .cloned()
        });
        let asking = item.kind == ItemKind::Request;
        let mut line = json!({
            "t": "channel.msg",
            "channel": name,
            "kind": item.kind.to_string(),
            "item": item.item,
            "body": item.body,
            "sender": item.sender,
        });
        if let Some(saved) = &saved {
            line["delivery"] = json!(match saved.delivery {
                DeliveryId::Message(id) => id.get(),
                DeliveryId::Request(id) => id.get(),
            });
            line["reference"] = json!(saved.reference);
        }
        if saved.is_none()
            && let Some(reference) = &item.reference
        {
            line["reference"] = json!(reference);
        }
        if let Some(skill) = &item.skill {
            line["skill"] = json!(skill);
        }
        if let Some(correlation) = &item.correlation {
            line["correlation"] = json!(correlation);
        }
        // Recorded before the line is sent, under the lock it is sent under, so the holder's
        // taking it -- which can reach the host ahead of this answer -- finds it. A request is
        // recorded by its id, which the interpreter gives it, and evented as one of its holder's.
        let mut delivery = None;
        let answer = self
            .interpreter
            .post_item(line, &mut |id| {
                let id = saved
                    .as_ref()
                    .and_then(|s| s.delivery.message())
                    .unwrap_or_else(|| id.message());
                delivery = Some(id);
                if asking {
                    return;
                }
                let holder = self.with(|state| {
                    let chan = state.find_mut(name)?;
                    chan.deliveries.insert(
                        id,
                        (
                            item.item.clone(),
                            saved
                                .as_ref()
                                .map_or_else(|| item.reference.clone(), |s| s.reference.clone()),
                        ),
                    );
                    chan.index_message(id, Position::Unread);
                    Some(chan.holder.clone())
                });
                let holder = holder.flatten();
                let events = self.events_of(holder.as_deref());
                events.emit_with(|| Payload::MessageSent {
                    message: id,
                    channel: name.to_string(),
                    from: BACKEND_END.to_string(),
                    to: events.end(),
                    sender: Some(item.sender.clone()),
                    body: body.clone(),
                });
                if let (Some(skill), Some(source)) = (&item.skill, &source) {
                    events.emit_with(|| Payload::SkillDirectiveReceived {
                        skill: skill.clone(),
                        source: source.clone(),
                        message: id,
                        channel: name.to_string(),
                    });
                }
            })
            .map_err(|e| {
                // Posting can fail after the before-send hook registered its ID.
                if !asking && let Some(delivery) = delivery {
                    self.with(|state| {
                        if let Some(chan) = state.find_mut(name) {
                            chan.forget_message(delivery, saved.is_some());
                        }
                    });
                }
                DeliverError::Closed(e.to_string())
            })?;
        let delivery = delivery.expect("given as the line was sent");
        let (answered, waiting) = oneshot::channel();
        let table = Arc::clone(self);
        let (name, id, reference) = (
            name.to_string(),
            item.item.clone(),
            saved
                .as_ref()
                .map_or_else(|| item.reference.clone(), |s| s.reference.clone()),
        );
        tokio::spawn(async move {
            let posted = answer.await;
            let _ = answered.send(table.posted(&name, &id, reference, delivery, posted));
        });
        Ok(waiting)
    }

    /// The interpreter answered for item `id`, pushed on `name` with the
    /// backend's `reference` as `delivery`.
    fn posted(
        &self,
        name: &str,
        id: &str,
        reference: Option<String>,
        delivery: MessageId,
        posted: Result<Result<Posted, PostRefusal>, InterpreterError>,
    ) -> Result<Delivered, DeliverError> {
        let _admission = self.lifecycle.cut_admission();
        let (refused, request) = match posted {
            Ok(Ok(posted)) => (None, posted.request),
            Ok(Err(refusal)) => (Some(refused(name, refusal)), None),
            Err(e) => (Some(DeliverError::Closed(e.to_string())), None),
        };
        let (holder, wakes) = self.with(|state| {
            let Some(chan) = state.find_mut(name) else {
                return (None, false);
            };
            if refused.is_some() {
                chan.forget_item(id);
                // A refused saved payload remains an unread gap for retry.
                chan.forget_message(delivery, chan.awaiting_redelivery.contains_key(id));
            } else if let Some(request) = request {
                chan.awaiting_redelivery.remove(id);
                // Its holder may have taken it, or it may have ended, before this answer came.
                if chan.items.get(id) == Some(&Taken::Pushing) {
                    chan.place(request, id, reference, Position::Unread);
                }
                // The children registry wakes its holder, as it records the request.
                return (chan.holder.clone(), false);
            } else {
                chan.awaiting_redelivery.remove(id);
                chan.delivered += 1;
                // The holder may have taken it before this answer came.
                if let Some(taken @ Taken::Pushing) = chan.items.get_mut(id) {
                    *taken = Taken::Queued(DeliveryId::Message(delivery), Position::Unread);
                    chan.pushing -= 1;
                    chan.unread += 1;
                }
            }
            (chan.holder.clone(), chan.definition.wake != Wake::Silent)
        });
        if let Some(error) = refused {
            let events = self.events_of(holder.as_deref());
            events.emit(Payload::MessageRefused {
                message: delivery,
                channel: name.to_string(),
                from: BACKEND_END.to_string(),
                to: events.end(),
                reason: error.to_string(),
            });
            return Err(error);
        }
        if wakes && let (Some(holder), Some(rounds)) = (&holder, self.rounds.get()) {
            (rounds.wake)(holder);
        }
        Ok(Delivered::Queued {
            delivery: match request {
                Some(request) => DeliveryId::Request(AgentRequestId::new(request)),
                None => DeliveryId::Message(delivery),
            },
        })
    }

    /// Wait until no push of item `id` on `name` is under way.
    async fn pushed(&self, name: &str, id: &str) {
        let mut state = self.state.subscribe();
        let _ = state
            .wait_for(|state| {
                state
                    .find(name)
                    .is_none_or(|chan| chan.items.get(id) != Some(&Taken::Pushing))
            })
            .await;
    }

    /// `agent`'s code received the item delivered on `channel` as `delivery`:
    /// recorded, and its backend told, in order.
    fn consumed(
        self: &Arc<Self>,
        agent: &str,
        channel: &str,
        delivery: MessageId,
        execid: Option<ExecId>,
    ) {
        let _admission = self.lifecycle.cut_admission();
        let start = self.with(|state| {
            let chan = state.find_mut(channel)?;
            let (id, reference) = chan.deliveries.get(&delivery)?;
            let notice = Consumed {
                channel: channel.to_string(),
                item: id.clone(),
                delivery,
                reference: reference.clone(),
            };
            let taken = chan.items.get_mut(id)?;
            match taken {
                Taken::Queued(_, position @ Position::Unread) => {
                    *position = Position::Consumed;
                    chan.unread -= 1;
                }
                // Taken before the push's answer came: never counted unread.
                Taken::Pushing => {
                    *taken = Taken::Queued(DeliveryId::Message(delivery), Position::Consumed);
                    chan.pushing -= 1;
                }
                Taken::Queued(..) => return None,
            }
            // Receipt proves the saved payload arrived even if the post acknowledgement
            // has not reached the host yet. It is no longer an unread gap.
            chan.awaiting_redelivery.remove(&notice.item);
            chan.index_message(delivery, Position::Consumed);
            // Stable restored IDs can arrive after newer IDs. Advance only a
            // contiguous prefix; per-item state records progress beyond gaps.
            chan.advance_prefixes();
            Some(chan.push_notice(Notice::Consumed(notice, agent.to_string())))
        });
        let Some(start) = start else {
            tracing::warn!("agent {agent} took {delivery} on {channel}, which it was never given");
            return;
        };
        self.events.for_agent(agent).emit(Payload::MessageReceived {
            execid,
            message: delivery,
            channel: channel.to_string(),
            from: BACKEND_END.to_string(),
            to: Subject::agent(agent).to_string(),
        });
        self.notifying(channel, start);
    }

    /// Start telling `channel`'s backend what it has not acknowledged, unless
    /// a task is telling it already: `start` says, as the notice was queued.
    fn notifying(self: &Arc<Self>, channel: &str, start: bool) {
        if start {
            let table = Arc::clone(self);
            let channel = channel.to_string();
            tokio::spawn(async move { table.notify(&channel).await });
        }
    }

    /// Queue `notice` for `channel`'s backend, and start telling it. Nothing
    /// waits on a notice queued, only on the last told, so no waiter is woken.
    fn queue(self: &Arc<Self>, channel: &str, notice: Notice) {
        let start = self.changing(|state| {
            let start = state
                .find_mut(channel)
                .is_some_and(|chan| chan.push_notice(notice));
            (start, false)
        });
        self.notifying(channel, start);
    }

    /// Tell `channel`'s backend of each item received and each request ended,
    /// in order, each until it acknowledges, while the session lasts.
    async fn notify(&self, channel: &str) {
        let mut wait = NOTICE_RETRY_FIRST;
        loop {
            // The next notice, or, with none left, this task's end: said in the
            // same step, so a notice queued after it starts another.
            let next = self.changing(|state| {
                let Some(chan) = state.find_mut(channel) else {
                    return (None, false);
                };
                let Some(notice) = chan.notices.front() else {
                    chan.notifying = false;
                    return (None, true);
                };
                (Some((notice.clone(), chan.calls())), false)
            });
            let Some((notice, calls)) = next else {
                return;
            };
            let what = match &notice {
                Notice::Consumed(notice, _) => format!("the notice of item {}", notice.item),
                Notice::Settled(notice, _) => {
                    format!("the notice of request {}'s end", notice.request)
                }
            };
            let answered = self
                .call(&calls, || match notice {
                    Notice::Consumed(notice, _) => calls.backend.consumed(notice),
                    Notice::Settled(notice, _) => calls.backend.settled(notice),
                })
                .await;
            match answered {
                Ok(()) => {
                    self.acknowledged(channel);
                    wait = NOTICE_RETRY_FIRST;
                }
                // The drain has ended: nothing more is told.
                Err(_) if self.stopping.is_cancelled() => {
                    self.with(|state| {
                        if let Some(chan) = state.find_mut(channel) {
                            chan.notifying = false;
                        }
                    });
                    return;
                }
                Err(why) => {
                    tracing::warn!(
                        "channel {channel}'s backend did not take {what}; telling it again in \
                         {wait:?}: {why}"
                    );
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = self.stopping.cancelled() => {}
                    }
                    wait = (wait * 2).min(NOTICE_RETRY_MAX);
                }
            }
        }
    }

    /// `channel`'s backend acknowledged the first of its notices: nothing
    /// reads it again, and it is evented under the agent it was of.
    fn acknowledged(&self, channel: &str) {
        let _admission = self.lifecycle.cut_admission();
        let told = self.with(|state| {
            let chan = state.find_mut(channel)?;
            let told = chan.notices.pop_front()?;
            match &told {
                Notice::Consumed(notice, _) => {
                    // Acknowledged: no notice, no report and no take reads it again.
                    if let Some(Taken::Queued(_, position)) = chan.items.get_mut(&notice.item) {
                        *position = Position::Acknowledged;
                        chan.index_message(notice.delivery, Position::Acknowledged);
                    }
                    chan.advance_prefixes();
                }
                Notice::Settled(notice, _) => {
                    let request = notice.request.get();
                    if let Some(at) = chan.at_close(request) {
                        at.acknowledged = true;
                    }
                    // An end, and not a refused answer after it: the request is done with.
                    if !matches!(notice.outcome, Settlement::Refused { .. })
                        && let Some(asked) = chan.asked.remove(&request)
                        && let Some(Taken::Queued(_, position)) = chan.items.get_mut(&asked.item)
                    {
                        *position = Position::Acknowledged;
                    }
                }
            }
            Some(told)
        });
        match told {
            // The receiver's, though another agent may hold the channel by now.
            Some(Notice::Consumed(notice, agent)) => {
                self.events
                    .for_agent(&agent)
                    .emit(Payload::ChannelConsumed {
                        channel: channel.to_string(),
                        item: notice.item,
                        delivery: notice.delivery,
                    });
            }
            Some(Notice::Settled(notice, agent)) => {
                self.events_of(agent.as_deref())
                    .emit(Payload::ChannelSettled {
                        channel: channel.to_string(),
                        request: notice.request,
                        item: notice.item,
                        refused: matches!(notice.outcome, Settlement::Refused { .. }),
                    });
            }
            None => {}
        }
    }

    /// `agent`'s code sent `body` on `channel` -- a message, its `send` waiting
    /// on the answer, or a request, by its id -- as `waiter` says: given an id,
    /// recorded with the round it has open, and handed to the backend, or
    /// refused.
    fn send(
        self: &Arc<Self>,
        agent: &str,
        waiter: Waiter,
        channel: &str,
        body: Value,
        mut chain: Vec<String>,
    ) {
        let _admission = self.lifecycle.cut_admission();
        if channel == super::QUESTION_CHANNEL {
            chain.push(agent.to_string());
        }
        let item = self.interpreter.mint().message();
        // Read before the channels' state is locked, as `push` reads the close.
        let round = self.rounds.get().and_then(|rounds| (rounds.round)(agent));
        let closing = self.lifecycle.closed().is_some();
        let paused = self.lifecycle.paused();
        let text = body.to_string();
        // Checked here whatever the holder's code checked: what it did to its own endpoint, or
        // a line it wrote itself, never gives the backend what the channel does not send.
        let contract = {
            let state = self.state.borrow();
            state
                .find(channel)
                .map(|chan| (chan.definition.sends.clone(), chan.sending.clone()))
        };
        let question_problem = if channel == super::QUESTION_CHANNEL {
            serde_json::from_value::<super::Question>(body.clone())
                .map_err(|e| e.to_string())
                .and_then(|q| q.validate(text.len()))
                .err()
        } else {
            None
        };
        let refused = question_problem.or_else(|| {
            contract.and_then(|(sends, schema)| {
                unsendable(channel, &sends, schema.as_deref(), &body, text.len())
            })
        });
        let unsent = CancellationToken::new();
        let decided = self.with(|state| {
            let Some(chan) = state.find_mut(channel) else {
                return Err(Ended::refused(
                    "refused",
                    &format!("the session declares no channel {channel:?}"),
                ));
            };
            if chan.holder.as_deref() != Some(agent) && !chan.question_holders.contains(agent) {
                return Err(Ended::refused(
                    "refused",
                    &format!("channel {channel:?} is not held by agent {agent:?}"),
                ));
            }
            if chan.definition.kind != waiter.carried_on() {
                return Err(Ended::refused(
                    "refused",
                    &format!("channel {channel:?} carries no such item"),
                ));
            }
            // A send between rounds belongs to none, and no round's facts read it.
            if let Some(round) = round {
                chan.sent
                    .entry((agent.to_string(), round))
                    .or_default()
                    .push(item);
            }
            if let Some(reason) = &chan.closed {
                return Err(Ended::refused("closed", reason));
            }
            if closing {
                return Err(Ended::refused("closing", "the session is closing"));
            }
            if paused {
                return Err(Ended::refused(
                    "refused",
                    "the session is paused for a continuation cut; retry after the cut",
                ));
            }
            if let Some(why) = refused {
                return Err(Ended::refused("refused", &why));
            }
            chan.flights.insert(
                item,
                Flight {
                    agent: agent.to_string(),
                    unsent: unsent.clone(),
                },
            );
            if let Some(id) = waiter.request() {
                chan.outgoing.insert(
                    id,
                    Outgoing {
                        question: if channel == super::QUESTION_CHANNEL {
                            serde_json::from_value(body.clone()).ok()
                        } else {
                            None
                        },
                        agent: agent.to_string(),
                        item,
                        reference: None,
                        state: Out::Sending { withdraw: false },
                    },
                );
            }
            Ok((chan.calls(), chan.definition.sends.to_string()))
        });
        let events = self.events.for_agent(agent);
        match waiter {
            Waiter::Send(_) => events.emit_with(|| Payload::MessageSent {
                message: item,
                channel: channel.to_string(),
                from: Subject::agent(agent).to_string(),
                to: BACKEND_END.to_string(),
                sender: None,
                body: text,
            }),
            Waiter::Request(id) => events.emit_with(|| Payload::ChannelRequestSent {
                channel: channel.to_string(),
                request: AgentRequestId::new(id),
                item,
                body: text,
            }),
        }
        if channel == super::QUESTION_CHANNEL
            && let Some(id) = waiter.request()
        {
            events.emit_with(|| Payload::QuestionAsked {
                request: AgentRequestId::new(id),
                question: self.question_ids.asked(id, body["name"].as_str()),
                body: body.to_string(),
                chain: chain.clone(),
            });
        }
        let (calls, body_type) = match decided {
            Ok(decided) => decided,
            Err(refused) => {
                self.finish_guarded(agent, waiter, channel, item, refused, false);
                return;
            }
        };
        let request = waiter.request().map(AgentRequestId::new);
        let outbound = Outbound {
            channel: channel.to_string(),
            item,
            kind: match request {
                None => ItemKind::Message,
                Some(_) => ItemKind::Request,
            },
            request,
            question_id: request
                .filter(|_| channel == super::QUESTION_CHANNEL)
                .map(|id| self.question_ids.asked(id.get(), body["name"].as_str())),
            body_type,
            sender: agent.to_string(),
            chain,
            correlation: None,
            reference: None,
            body,
        };
        let table = Arc::clone(self);
        let (agent, channel) = (agent.to_string(), channel.to_string());
        tokio::spawn(async move {
            let ended = table.handed(&agent, &calls, &unsent, outbound).await;
            table.finish(&agent, waiter, &channel, item, ended, true);
        });
    }

    /// Hand `outbound` to its backend once one of the permits `calls` holds
    /// is free, unless the session closes, or the channel closes or its
    /// sender gives it up -- `unsent` -- first, and say what became of it. A
    /// send that may have been taken is evented so, and its backend asked
    /// once, holding the same permit, what became of it: its answer is what
    /// the sender is told.
    async fn handed(
        &self,
        agent: &str,
        calls: &Calls,
        unsent: &CancellationToken,
        outbound: Outbound,
    ) -> Ended {
        let permit = tokio::select! {
            biased;
            () = self.closing.cancelled() => {
                return Ended::refused("closing", "the session closed before it was sent");
            }
            () = unsent.cancelled() => return self.unsent(&outbound.channel),
            permit = calls.permits.acquire() => permit.ok(),
        };
        let Some(_permit) = permit else {
            return Ended::refused("closing", "the session closed before it was sent");
        };
        // Said again with the permit in hand: a close that came as it was granted refuses
        // the send, and one after it finds the send handed.
        if unsent.is_cancelled() {
            return self.unsent(&outbound.channel);
        }
        let query = Query {
            channel: outbound.channel.clone(),
            item: outbound.item,
            request: outbound.request,
            reference: None,
        };
        let doubt = match self
            .bounded(calls.bound, calls.backend.send(outbound))
            .await
        {
            Ok(SendAnswer::Accepted { reference }) => return Ended::accepted(reference),
            Ok(SendAnswer::NotAccepted { reason }) => return Ended::not_accepted(reason),
            Ok(SendAnswer::Uncertain { reason }) => reason,
            // The drain has ended: nothing more is asked.
            Err(why) if self.stopping.is_cancelled() => return Ended::uncertain(&why),
            Err(why) => why,
        };
        // Evented as it is, before the backend is asked: the resolution follows it.
        self.events
            .for_agent(agent)
            .emit(Payload::ChannelItemOutcome {
                channel: query.channel.clone(),
                item: query.item,
                outcome: ItemOutcome::Uncertain,
                reason: Some(doubt.clone()),
                reference: None,
            });
        let resolution = self.resolution(calls, &query, ChannelOperation::Send).await;
        self.resolved(agent, &query, ChannelOperation::Send, &resolution);
        let mut ended = Ended::resolved(resolution);
        if let Some(reason) = ended
            .reason
            .as_mut()
            .filter(|_| ended.outcome == ItemOutcome::Uncertain)
        {
            *reason =
                format!("{doubt}; asked what became of it, the backend could not tell: {reason}");
        }
        ended.evented = true;
        ended
    }

    /// Ask the backend `calls` names to resolve `operation` on `query`, within
    /// its bound and the drain, the caller holding one of its permits: its
    /// answer, or uncertain when there is none.
    async fn resolution(
        &self,
        calls: &Calls,
        query: &Query,
        operation: ChannelOperation,
    ) -> Resolution {
        let (backend, query) = (&calls.backend, query.clone());
        let answered = match operation {
            ChannelOperation::Send => self
                .bounded(calls.bound, backend.resolve_send(query))
                .await
                .map(Resolution::from),
            ChannelOperation::Withdrawal => self
                .bounded(calls.bound, backend.resolve_withdrawal(query))
                .await
                .and_then(|answer| answer.map(Resolution::from).map_err(|e| e.to_string())),
        };
        answered.unwrap_or_else(|reason| Resolution::Uncertain { reason })
    }

    /// Ask the backend `calls` names to resolve `operation` on `query`,
    /// `agent`'s, once one
    /// of its permits is free; event its answer; and settle what it settles,
    /// counted off the drain in the same step. The answer, and what the
    /// request's kernel is to be told of it.
    async fn resolve(
        &self,
        agent: &str,
        calls: &Calls,
        query: &Query,
        operation: ChannelOperation,
    ) -> (Resolution, Option<(&'static str, Value)>) {
        let mut resolution = match self.permit(calls).await {
            Ok(_permit) => self.resolution(calls, query, operation).await,
            Err(reason) => Resolution::Uncertain { reason },
        };
        if let (Resolution::Replied(value), Some(request)) = (&mut resolution, query.request)
            && let Err(error) = self.validate_reply(&query.channel, request, agent, value)
        {
            resolution = Resolution::Uncertain {
                reason: error.to_string(),
            };
        }
        let _admission = self.lifecycle.cut_admission();
        self.resolved(agent, query, operation, &resolution);
        let told = self.with(|state| {
            let chan = state.find_mut(&query.channel)?;
            chan.resolving -= 1;
            chan.settle_by(query, &resolution)
        });
        (resolution, told)
    }

    /// The backend answered `operation` on `query`, of `agent`'s item, with
    /// `resolution`: evented under that agent.
    fn resolved(
        &self,
        agent: &str,
        query: &Query,
        operation: ChannelOperation,
        resolution: &Resolution,
    ) {
        let (answer, reason, reference) = resolution.parts();
        self.events
            .for_agent(agent)
            .emit(Payload::ChannelItemResolved {
                channel: query.channel.clone(),
                item: query.item,
                request: query.request,
                operation,
                answer,
                reason: reason.map(str::to_string),
                reference: reference.map(str::to_string),
            });
    }

    /// Why a send on `channel` was never handed to its backend, once its
    /// flight's token was cancelled: the channel closed, or its sender gave
    /// it up.
    fn unsent(&self, channel: &str) -> Ended {
        let closed = self
            .state
            .borrow()
            .find(channel)
            .and_then(|chan| chan.closed.clone());
        match closed {
            Some(reason) => Ended::refused("closed", &reason),
            None => Ended::refused(
                "refused",
                "its agent gave the channel up before it was sent",
            ),
        }
    }

    /// The send of `item` on `channel`, which `agent` -- or its request --
    /// waits on as `waiter` says, has `ended`: recorded in the report once
    /// admission has closed, evented, and answered. One `in_flight` that the
    /// report gave up on already is left as the report says it.
    fn finish(
        self: &Arc<Self>,
        agent: &str,
        waiter: Waiter,
        channel: &str,
        item: MessageId,
        ended: Ended,
        in_flight: bool,
    ) {
        let _admission = self.lifecycle.cut_admission();
        self.finish_guarded(agent, waiter, channel, item, ended, in_flight);
    }

    fn finish_guarded(
        self: &Arc<Self>,
        agent: &str,
        waiter: Waiter,
        channel: &str,
        item: MessageId,
        ended: Ended,
        in_flight: bool,
    ) {
        // What a request's send leaves to do is decided in the step that ends its flight, so the
        // drain never finds the flight gone and what its backend is owed not yet counted.
        let next = self.with(|state| {
            // The close the doubts were listed by: one that ends uncertain is a doubt before it,
            // and the close's send after.
            let closed = state.closed;
            let Some(chan) = state.find_mut(channel) else {
                return (!in_flight).then_some((Sent::Told, None));
            };
            if in_flight && chan.flights.remove(&item).is_none() {
                return None;
            }
            if closed {
                chan.after_close.push(SendAtClose {
                    item,
                    agent: agent.to_string(),
                    outcome: ended.outcome,
                    reason: ended.reason.clone(),
                });
            } else if waiter.request().is_none() && ended.outcome == ItemOutcome::Uncertain {
                // Its sender is told it is uncertain, with its id, by which it is resolved.
                chan.uncertain.insert(
                    item,
                    Doubt {
                        agent: agent.to_string(),
                        reason: ended.reason.clone().unwrap_or_default(),
                    },
                );
            }
            Some(match waiter.request() {
                Some(id) => chan.request_sent(id, ended.wire, (item, ended.reference.clone())),
                None => (Sent::Told, None),
            })
        });
        let Some((sent, giving)) = next else {
            return;
        };
        let reason = ended.reason.unwrap_or_default();
        if !ended.evented {
            self.events
                .for_agent(agent)
                .emit(Payload::ChannelItemOutcome {
                    channel: channel.to_string(),
                    item,
                    outcome: ended.outcome,
                    reason: (!reason.is_empty()).then(|| reason.clone()),
                    reference: ended.reference,
                });
        }
        match (waiter, sent) {
            (Waiter::Send(ask), _) => (self.to_interpreter)(json!({
                "t": "channel.sent",
                "agent": agent,
                "id": ask,
                "outcome": ended.wire,
                "reason": reason,
                "item": item,
            })),
            (Waiter::Request(id), Sent::Told) => self.tell(
                "channel.settle",
                agent,
                id,
                json!({"outcome": ended.wire, "message": reason}),
            ),
            (Waiter::Request(id), Sent::Moved(state)) => {
                self.tell("channel.requested", agent, id, json!({"state": state}));
            }
            (Waiter::Request(_), Sent::Ended) => {}
        }
        if let Some(giving) = giving {
            self.give(channel, agent, giving);
        }
    }

    /// Begin giving `channel`'s backend what `giving` says, for a request of
    /// `agent`'s.
    fn give(self: &Arc<Self>, channel: &str, agent: &str, giving: Giving) {
        match giving {
            Giving::Withdrawal(asking) => self.withdrawal(asking, agent),
            Giving::Notice(start) => self.notifying(channel, start),
        }
    }

    /// The holder's code cancelled its outbound request `id` on `channel`: its
    /// backend is asked to withdraw it, once its send has been answered.
    fn withdraw(self: &Arc<Self>, channel: &str, id: u64) {
        // No waiter reads an outstanding request's state, and one more withdrawal to drain can
        // only keep `drained` waiting.
        let asked = self.changing(|state| {
            let asked = state
                .find_mut(channel)
                .and_then(|chan| chan.cancel_outgoing(id));
            (asked, false)
        });
        if let Some((asking, agent)) = asked {
            self.withdrawal(asking, &agent);
        }
    }

    /// Ask the backend `asking` names to withdraw its request, `agent`'s,
    /// counted toward the drain already. One its holder cancelled settles on
    /// the answer, or reads uncertain without one; one released is told only,
    /// the request having ended.
    fn withdrawal(self: &Arc<Self>, asking: Asking, agent: &str) {
        let table = Arc::clone(self);
        let agent = agent.to_string();
        tokio::spawn(async move {
            let Asking { withdrawal, calls } = asking;
            let channel = withdrawal.channel.clone();
            let (id, end) = (withdrawal.request.get(), withdrawal.end);
            let answer = table
                .call(&calls, || calls.backend.withdrawn(withdrawal))
                .await
                .and_then(|mut answer| {
                    if let WithdrawAnswer::Replied(value) = &mut answer {
                        table
                            .validate_reply(&channel, AgentRequestId::new(id), &agent, value)
                            .map_err(|error| error.to_string())?;
                    }
                    Ok(answer)
                });
            let outstanding = table.with(|state| {
                let Some(chan) = state.find_mut(&channel) else {
                    return false;
                };
                chan.withdrawing -= 1;
                // The answer its close row waits on, when the request ended released or closed:
                // this withdrawal, or its holder's cancel's, standing for that end's.
                let released = chan.finished.get(&id).is_some_and(|finished| {
                    matches!(finished.end, RequestEnd::Released | RequestEnd::Closed)
                });
                if answer.is_ok()
                    && released
                    && let Some(at) = chan.at_close(id)
                {
                    at.acknowledged = true;
                }
                let Some(outgoing) = chan.outgoing.get_mut(&id) else {
                    return false;
                };
                if outgoing.state == Out::Withdrawing {
                    outgoing.state = if answer.is_ok() {
                        Out::Ending
                    } else {
                        Out::Doubtful
                    };
                }
                true
            });
            match (end, answer) {
                (WithdrawEnd::Released, Ok(_)) => {}
                (WithdrawEnd::Released, Err(why)) => tracing::warn!(
                    "channel {channel}'s backend did not answer the withdrawal of request {id}, \
                     whose holder is gone: {why}"
                ),
                // Ended meanwhile -- released, closed, settled -- so the answer changes nothing.
                (_, Ok(_)) if !outstanding => {}
                (_, Ok(answer)) => {
                    table.tell("channel.settle", &agent, id, withdrawn_line(answer));
                }
                (_, Err(why)) => {
                    tracing::warn!(
                        "channel {channel}'s backend did not answer the withdrawal of request \
                         {id}, which is uncertain until it is resolved: {why}"
                    );
                    if outstanding {
                        table.tell(
                            "channel.requested",
                            &agent,
                            id,
                            json!({"state": "uncertain"}),
                        );
                    }
                }
            }
        });
    }

    /// `agent`'s outbound request `id` on `channel` ended as `line` says:
    /// recorded, evented, and its backend told what it did not give itself --
    /// a reply that did not fit, the channel's close -- or asked to withdraw it,
    /// when its holder was released or the session closed.
    fn outbound_ended(self: &Arc<Self>, agent: &str, channel: &str, id: u64, line: &Value) {
        let _admission = self.lifecycle.cut_admission();
        self.outbound_ended_guarded(agent, channel, id, line);
    }

    fn outbound_ended_guarded(self: &Arc<Self>, agent: &str, channel: &str, id: u64, line: &Value) {
        let end = RequestEnd::named(line["outcome"].as_str().unwrap_or_default());
        let problems: Vec<String> = line["problems"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|problem| problem.as_str().map(str::to_string))
            .collect();
        let message = said_why(line);
        let closed = self.lifecycle.closed().is_some();
        let request = AgentRequestId::new(id);
        let owed = if matches!(end, RequestEnd::Released | RequestEnd::Closed) {
            Some(Owed::Withdrawn)
        } else if !problems.is_empty() {
            Some(Owed::Told(Settlement::Failed(message.clone())))
        } else if end == RequestEnd::Cancelled && line["by"].as_str() == Some("peer") {
            Some(Owed::Told(Settlement::Cancelled {
                by: CancelledBy::Peer,
                reason: message.clone(),
            }))
        } else {
            None
        };
        // What its backend is owed is begun in the step that ends it, so the drain never finds
        // it ended and that not yet counted.
        let given = self.with(|state| {
            let chan = state.find_mut(channel)?;
            if chan
                .restored_results
                .get(&id)
                .is_some_and(|result| result.holder.as_deref() != Some(agent))
            {
                return None;
            }
            // Owed nothing by a backend never handed it; by one whose send is unanswered, only
            // once it is answered, so the backend has the request before it hears its end.
            let state = chan.outgoing.get(&id).map(|out| out.state);
            if let Some(reference) = chan.outgoing.get(&id).map(|out| out.reference.clone()) {
                chan.retain_restored_reference(id, &reference);
            }
            let (owed, acknowledged) = match (owed, state) {
                (_, None) => (None, true),
                // Asked to withdraw it already, by its holder's cancel: that withdrawal stands for
                // this one, and its answer is the one the close waits on.
                (Some(Owed::Withdrawn), Some(Out::Withdrawing | Out::Doubtful)) => (None, false),
                (Some(Owed::Withdrawn), Some(Out::Ending)) => (None, true),
                (owed, Some(_)) => {
                    let acknowledged = owed.is_none();
                    (owed, acknowledged)
                }
            };
            let acknowledged = if matches!(
                end,
                RequestEnd::Suspended | RequestEnd::Released | RequestEnd::Closed
            ) {
                chan.cut_withdrawals
                    .get(&id)
                    .copied()
                    .unwrap_or(acknowledged)
            } else {
                acknowledged
            };
            let at_close =
                (closed || end == RequestEnd::Suspended).then_some(ChannelRequestAtClose {
                    request,
                    direction: Direction::Outbound,
                    item: None,
                    end,
                    acknowledged,
                });
            let (now, later) = match state {
                Some(Out::Sending { .. }) => (None, owed),
                _ => (owed, None),
            };
            let finished = Finished {
                end,
                agent: Some(agent.to_string()),
                settle: line["settle"].as_u64(),
                problems,
                owed: later,
            };
            chan.ending_outbound.remove(&id);
            if !chan.end_request(id, finished, at_close) {
                return None;
            }
            chan.reconcile_cut_result(id);
            let restored = chan.restored_results.contains_key(&id);
            if end == RequestEnd::Released && restored {
                chan.release_restored(agent, id);
            }
            let make_unread = if let Some(result) = chan.restored_results.get_mut(&id) {
                result.observation = match (end, result.observation) {
                    (RequestEnd::Suspended, _) => RestoredObservation::Observed,
                    (_, RestoredObservation::Awaiting) => RestoredObservation::Unread,
                    (_, RestoredObservation::ObservedEarly) => RestoredObservation::Observed,
                    (_, other) => other,
                };
                result.observation == RestoredObservation::Unread
            } else {
                channel == super::QUESTION_CHANNEL
            };
            if channel == super::QUESTION_CHANNEL || restored {
                let (delivered, unread) =
                    chan.question_changes.entry(agent.to_string()).or_default();
                *delivered += 1;
                if make_unread {
                    unread.insert(id);
                } else {
                    unread.remove(&id);
                }
            }
            let outgoing = chan.outgoing.remove(&id);
            Some(
                outgoing
                    .zip(now)
                    .map(|(out, owed)| chan.owe(id, agent, (out.item, out.reference), owed)),
            )
        });
        let Some(giving) = given else {
            return;
        };
        if end == RequestEnd::Suspended {
            self.events.emit(Payload::ContinuationDisposition {
                kind: "external_outbound".into(),
                id: id.to_string(),
                disposition: "suspended".into(),
            });
        }
        let restored_unread = self.with(|state| {
            state
                .find(channel)
                .and_then(|chan| chan.restored_results.get(&id))
                .is_some_and(|result| result.observation == RestoredObservation::Unread)
        });
        if (channel == super::QUESTION_CHANNEL || restored_unread)
            && let Some(rounds) = self.rounds.get()
        {
            (rounds.wake)(agent);
        }
        if channel == super::QUESTION_CHANNEL {
            let payload = match end {
                RequestEnd::Accepted => Payload::QuestionAnswered {
                    question: self.question_ids.get(id),
                    answer: line.get("answer").filter(|v| !v.is_null()).cloned(),
                },
                RequestEnd::Cancelled | RequestEnd::Closed | RequestEnd::Released => {
                    Payload::QuestionCancelled {
                        question: self.question_ids.get(id),
                        reason: format!("{end:?}").to_lowercase(),
                    }
                }
                _ => Payload::QuestionDeclined {
                    question: self.question_ids.get(id),
                    reason: message.clone(),
                },
            };
            self.events.for_agent(agent).emit(payload);
        }
        self.events
            .for_agent(agent)
            .emit(Payload::ChannelRequestEnded {
                channel: channel.to_string(),
                request,
                outcome: end,
                reason: (!message.is_empty()).then_some(message),
            });
        if let Some(giving) = giving {
            self.give(channel, agent, giving);
        }
    }

    /// A line about an inbound request -- received, ended, or answered after
    /// it ended -- naming its channel, the owner's id for it and the backend's
    /// reference: recorded, and its backend told each end.
    fn asked_line(self: &Arc<Self>, line: &Value) {
        let external = &line["external"];
        let (Some(channel), Some(item), Some(id)) = (
            external["channel"].as_str(),
            external["item"].as_str(),
            line["request"].as_u64(),
        ) else {
            return;
        };
        let agent = line["agent"]
            .as_str()
            .filter(|agent| !agent.is_empty())
            .map(str::to_string);
        let request = AgentRequestId::new(id);
        let reference = || external["reference"].as_str().map(str::to_string);
        let notice = |outcome| Settled {
            channel: channel.to_string(),
            request,
            item: Some(item.to_string()),
            reference: reference(),
            outcome,
        };
        match line["t"].as_str().unwrap_or_default() {
            "agent.received" => self.changing(|state| match state.find_mut(channel) {
                // Received is as open as unread: no waiter is woken for it.
                Some(chan) if !chan.finished.contains_key(&id) => {
                    chan.place(id, item, reference(), Position::Consumed);
                    ((), false)
                }
                _ => ((), false),
            }),
            "agent.ended" => {
                let end = RequestEnd::named(line["outcome"].as_str().unwrap_or_default());
                let outcome = match end {
                    RequestEnd::Accepted => Settlement::Replied(
                        serde_json::from_str(line["json"].as_str().unwrap_or("null"))
                            .unwrap_or(Value::Null),
                    ),
                    RequestEnd::Rejected => Settlement::Failed(text_of(&line["error"])),
                    RequestEnd::Cancelled => Settlement::Cancelled {
                        by: match line["by"].as_str() {
                            Some("owner") => CancelledBy::Owner,
                            Some("peer") => CancelledBy::Peer,
                            _ => CancelledBy::Host,
                        },
                        reason: text_of(&line["message"]),
                    },
                    RequestEnd::Budget | RequestEnd::Limit => Settlement::Cancelled {
                        by: CancelledBy::Host,
                        reason: said_why(line),
                    },
                    RequestEnd::Released => Settlement::Released,
                    RequestEnd::Suspended => Settlement::Suspended,
                    RequestEnd::Closed | RequestEnd::Terminated => Settlement::Closed,
                    _ => Settlement::Failed(said_why(line)),
                };
                let closed = self.lifecycle.closed().is_some();
                let start = self.with(|state| {
                    let chan = state.find_mut(channel)?;
                    let finished = Finished {
                        end,
                        agent: agent.clone(),
                        settle: None,
                        problems: Vec::new(),
                        owed: None,
                    };
                    let at_close =
                        (closed || end == RequestEnd::Suspended).then(|| ChannelRequestAtClose {
                            request,
                            direction: Direction::Inbound,
                            item: Some(item.to_string()),
                            end,
                            acknowledged: false,
                        });
                    chan.ending_inbound.remove(&id);
                    // Told again, for a settle sent again: it ended once.
                    if !chan.end_request(id, finished, at_close) {
                        return None;
                    }
                    chan.place(id, item, reference(), Position::Settled);
                    // Queued in the step that ends it, so the drain never finds it ended and its
                    // notice not yet queued.
                    Some(chan.push_notice(Notice::Settled(notice(outcome), agent)))
                });
                if let Some(start) = start {
                    if end == RequestEnd::Suspended {
                        self.events.emit(Payload::ContinuationDisposition {
                            kind: "external_inbound".into(),
                            id: id.to_string(),
                            disposition: "suspended".into(),
                        });
                    }
                    self.notifying(channel, start);
                }
            }
            "agent.refused" => {
                let ended = RequestEnd::named(line["ended"].as_str().unwrap_or_default());
                let notice = notice(Settlement::Refused { ended });
                self.queue(channel, Notice::Settled(notice, agent));
            }
            _ => {}
        }
    }

    /// `agent`'s code asked, under `ask`, what became of the operation `line`
    /// names on `channel`: a message's send, by its item id, or an outbound
    /// request's send or withdrawal, by its id. Its backend is asked, and the
    /// answer settles what it can -- a message no longer uncertain, a request
    /// now waiting or ended as the backend says -- before the code is told
    /// it. One that names nothing uncertain is refused, the backend not
    /// asked.
    fn resolve_asked(self: &Arc<Self>, agent: &str, ask: u64, channel: &str, line: &Value) {
        let _admission = self.lifecycle.cut_admission();
        if self.lifecycle.paused() {
            return self.tell("channel.resolved", agent, ask, json!({"error":"the session is paused for a continuation cut; retry after the cut"}));
        }
        let operation = match line["operation"].as_str() {
            Some("withdrawal") => ChannelOperation::Withdrawal,
            _ => ChannelOperation::Send,
        };
        let decided = self.changing(|state| {
            let Some(chan) = state.find_mut(channel) else {
                return (
                    Err(format!("the session declares no channel {channel:?}")),
                    false,
                );
            };
            let query = chan.query(agent, operation, line);
            if query.is_ok() {
                chan.resolving += 1;
            }
            (query.map(|query| (query, chan.calls())), false)
        });
        let (query, calls) = match decided {
            Ok(decided) => decided,
            Err(why) => return self.tell("channel.resolved", agent, ask, json!({"error": why})),
        };
        let table = Arc::clone(self);
        let agent = agent.to_string();
        tokio::spawn(async move {
            let (resolution, told) = table.resolve(&agent, &calls, &query, operation).await;
            // What the answer settles is told the request's kernel before the code hears the
            // answer, so a status read after it has moved.
            if let (Some((kind, line)), Some(id)) = (told, query.request) {
                table.tell(kind, &agent, id.get(), line);
            }
            let (outcome, reason, reference) = resolution.parts();
            table.tell(
                "channel.resolved",
                &agent,
                ask,
                json!({"outcome": outcome, "reason": reason, "reference": reference}),
            );
        });
    }

    /// Admission has closed, as each of the lifecycle's closers hears: in one
    /// step, the table says so and lists each message whose send is uncertain
    /// in the close's report, so an answer that comes after -- to the agent's
    /// own question still running, or to the drain's -- settles its row; and a
    /// send still waiting for its turn at the backend is refused.
    fn admission_closed(&self) {
        self.with(|state| {
            state.closed = true;
            for chan in &mut state.channels {
                chan.list_doubts();
            }
        });
        self.closing.cancel();
    }

    /// The drain has begun: ask each message's backend, once, what became of
    /// each message uncertain at the close that no answer since has settled.
    /// The drain waits for the answers.
    fn resolve_uncertain(self: &Arc<Self>) {
        // Admission has closed, but the lifecycle may not have told the table yet: an exit's
        // hook still to run, or another caller's close still telling its closers. Hearing it
        // twice changes nothing.
        self.admission_closed();
        let asked: Vec<(String, Query, Calls)> = self.with(|state| {
            let mut asked = Vec::new();
            for chan in &mut state.channels {
                let calls = chan.calls();
                let before = asked.len();
                for row in &chan.uncertain_at_close {
                    if row.outcome == ItemOutcome::Uncertain {
                        let query = Query {
                            channel: chan.definition.name.clone(),
                            item: row.item,
                            request: None,
                            reference: None,
                        };
                        asked.push((row.agent.clone(), query, calls.clone()));
                    }
                }
                chan.resolving += asked.len() - before;
            }
            asked
        });
        for (agent, query, calls) in asked {
            let table = Arc::clone(self);
            tokio::spawn(async move {
                table
                    .resolve(&agent, &calls, &query, ChannelOperation::Send)
                    .await
            });
        }
    }

    /// The owner cancelled inbound request `id` on `name`.
    fn cancel(&self, name: &str, id: AgentRequestId) -> Result<(), SettleError> {
        let _admission = self.lifecycle.cut_admission();
        {
            let state = self.state.borrow();
            let chan = state.find(name).ok_or(SettleError::Unknown(id))?;
            if let Some(finished) = chan.finished.get(&id.get()) {
                return Err(SettleError::Ended(finished.end));
            }
            if !chan.open(id.get()) {
                return Err(SettleError::Unknown(id));
            }
        }
        if self.lifecycle.paused() || self.state.borrow().suspending != 0 {
            return Err(SettleError::Paused);
        }
        self.with(|state| {
            if let Some(chan) = state.find_mut(name) {
                chan.ending_inbound.insert(id.get());
            }
        });
        (self.to_interpreter)(json!({"t": "channel.cancel", "channel": name, "request": id}));
        Ok(())
    }

    /// Check and normalize any reply to a question before a producer changes its state.
    /// Direct owner settlements, withdrawals, and recovered withdrawals share this path.
    fn validate_reply(
        &self,
        name: &str,
        id: AgentRequestId,
        agent: &str,
        value: &mut Value,
    ) -> Result<(), SettleError> {
        if name != super::QUESTION_CHANNEL {
            return Ok(());
        }
        let checked = {
            let state = self.state.borrow();
            state.find(name).and_then(|channel| {
                if channel.finished.contains_key(&id.get()) {
                    // A cleanup/recovery receipt can arrive after close. Its reply
                    // is no longer delivered; the terminal-state paths arbitrate it.
                    return Some(Ok(value.clone()));
                }
                channel
                    .outgoing
                    .get(&id.get())
                    .and_then(|out| out.question.as_ref())
                    .map(|question| question.answer(value))
            })
        };
        match checked {
            Some(Ok(normalized)) => {
                *value = normalized;
                Ok(())
            }
            Some(Err(reason)) => {
                self.events_of(Some(agent)).emit(Payload::QuestionRefused {
                    question: self.question_ids.get(id.get()),
                    reason: reason.clone(),
                });
                Err(SettleError::InvalidAnswer(reason))
            }
            None => Err(SettleError::Unknown(id)),
        }
    }

    /// Begin the owner's `settle` of outbound request `id` on `name`: the
    /// settle's number, which its end names if this settle made it.
    fn settle(
        &self,
        name: &str,
        id: AgentRequestId,
        mut settle: Settle,
    ) -> Result<u64, SettleError> {
        let _admission = self.lifecycle.cut_admission();
        let number = self
            .settles
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        // Whose it is, or how it ended, or neither.
        let found = {
            let state = self.state.borrow();
            state.find(name).and_then(|chan| {
                if let Some(finished) = chan.finished.get(&id.get()) {
                    return Some(Err((finished.end, finished.agent.clone())));
                }
                let out = chan.outgoing.get(&id.get())?;
                let restored = chan.restored_results.contains_key(&id.get());
                Some(Ok((out.agent.clone(), !restored || chan.restored_ready)))
            })
        };
        let agent = match found {
            Some(Ok((agent, true))) => agent,
            Some(Ok((_, false))) => return Err(SettleError::NotReady),
            Some(Err((end, agent))) => {
                self.refused_settle(name, id, end, agent.as_deref());
                return Err(SettleError::Ended(end));
            }
            None => return Err(SettleError::Unknown(id)),
        };
        if self.lifecycle.paused() || self.state.borrow().suspending != 0 {
            return Err(SettleError::Paused);
        }
        if let Settle::Reply(value) = &mut settle {
            self.validate_reply(name, id, &agent, value)?;
        }
        // A settlement admitted before the cut remains a reservation until the
        // interpreter publishes its terminal notice, even though its send is stable.
        self.with(|state| {
            if let Some(chan) = state.find_mut(name) {
                chan.ending_outbound.insert(id.get());
            }
        });
        let mut line = settle_line(settle);
        line["by"] = json!("owner");
        line["settle"] = json!(number);
        self.tell("channel.settle", &agent, id.get(), line);
        Ok(number)
    }

    /// The answer to the owner's settle `number` of outbound request `id` on
    /// `name`, once the request has ended.
    async fn settled_by(
        &self,
        name: &str,
        id: AgentRequestId,
        number: u64,
    ) -> Result<(), SettleError> {
        let mut state = self.state.subscribe();
        let finished = tokio::select! {
            found = state.wait_for(|state| {
                state.find(name).is_some_and(|chan| chan.finished.contains_key(&id.get()))
            }) => found.ok().and_then(|state| state.find(name)?.finished.get(&id.get()).cloned()),
            () = self.stopping.cancelled() => None,
        };
        let finished = finished.ok_or(SettleError::Gone)?;
        if finished.settle != Some(number) {
            self.refused_settle(name, id, finished.end, finished.agent.as_deref());
            return Err(SettleError::Ended(finished.end));
        }
        match finished.problems {
            problems if problems.is_empty() => Ok(()),
            problems => Err(SettleError::Rejected(problems)),
        }
    }

    /// The owner's settle of request `id` on `name`, `agent`'s, came after it
    /// ended `end`, and was refused.
    fn refused_settle(&self, name: &str, id: AgentRequestId, end: RequestEnd, agent: Option<&str>) {
        if name == super::QUESTION_CHANNEL {
            self.events_of(agent).emit(Payload::QuestionRefused {
                question: self.question_ids.get(id.get()),
                reason: format!("question already ended: {end:?}"),
            });
        }
        self.events_of(agent).emit(Payload::ChannelRequestRefused {
            channel: name.to_string(),
            request: id,
            ended: end,
        });
    }

    /// Call a channel's backend as `call` does, once one of the permits
    /// `calls` holds is free, within its call timeout and the drain: its
    /// answer, or why there is none.
    async fn call<'a, T>(
        &self,
        calls: &Calls,
        call: impl FnOnce() -> BackendFuture<'a, io::Result<T>>,
    ) -> Result<T, String> {
        let _permit = self.permit(calls).await?;
        self.bounded(calls.bound, call())
            .await?
            .map_err(|e| e.to_string())
    }

    /// One of the permits `calls` holds, once it is free, held while the
    /// call it is for runs; or why none came: the drain ended first.
    async fn permit<'a>(
        &self,
        calls: &'a Calls,
    ) -> Result<tokio::sync::SemaphorePermit<'a>, String> {
        tokio::select! {
            // The permits are never closed.
            permit = calls.permits.acquire() => permit.map_err(|e| e.to_string()),
            () = self.stopping.cancelled() => Err(DRAINED.to_string()),
        }
    }

    /// `call`, a call of a channel's backend, given up on past `bound` or
    /// once the session's drain has ended: its answer, or why there is none.
    async fn bounded<T>(
        &self,
        bound: Duration,
        call: impl Future<Output = T>,
    ) -> Result<T, String> {
        tokio::select! {
            answer = tokio::time::timeout(bound, call) => {
                answer.map_err(|_| format!("the backend did not answer within {bound:?}"))
            }
            () = self.stopping.cancelled() => Err(DRAINED.to_string()),
        }
    }

    /// Tell `agent`'s kernel `kind` of request `id`, with `line`'s fields.
    fn tell(&self, kind: &str, agent: &str, id: u64, mut line: Value) {
        line["t"] = json!(kind);
        line["agent"] = json!(agent);
        line["id"] = json!(id);
        (self.to_interpreter)(line);
    }

    /// The owner closed `name`, saying `reason`.
    fn close(&self, name: &str, reason: &str) {
        let closed = self.changing(|state| match state.find_mut(name) {
            Some(chan) if chan.closed.is_none() => {
                chan.closed = Some(reason.to_string());
                // Its far end is gone: what waits for its turn is never handed over.
                for flight in chan.flights.values() {
                    flight.unsent.cancel();
                }
                (Some(chan.holder.clone()), true)
            }
            _ => (None, false),
        });
        let Some(holder) = closed else {
            return;
        };
        (self.to_interpreter)(json!({"t": "channel.close", "channel": name, "reason": reason}));
        self.events_of(holder.as_deref())
            .emit(Payload::ChannelClosed {
                channel: name.to_string(),
                reason: reason.to_string(),
            });
    }
}

/// What waits on a send's answer: a message's `send`, under the interpreter's
/// ask; or an outbound request, by its id.
#[derive(Debug, Clone, Copy)]
enum Waiter {
    Send(u64),
    Request(u64),
}

impl Waiter {
    /// The request's id, for a request.
    fn request(self) -> Option<u64> {
        match self {
            Self::Send(_) => None,
            Self::Request(id) => Some(id),
        }
    }

    /// The kind of channel it is sent on.
    fn carried_on(self) -> ChannelKind {
        match self {
            Self::Send(_) => ChannelKind::Plain,
            Self::Request(_) => ChannelKind::Request(Direction::Outbound),
        }
    }
}

/// What a send's answer leaves its waiter to be told.
enum Sent {
    /// How the send ended: a message's `send` is told whatever it was, and a
    /// request's holder that it ended unsent.
    Told,
    /// The request waits on its backend, or is uncertain, as the state named
    /// says.
    Moved(&'static str),
    /// The request had ended: nothing.
    Ended,
}

/// What became of a send at its backend.
struct Ended {
    outcome: ItemOutcome,
    /// As the interpreter is told it.
    wire: &'static str,
    reason: Option<String>,
    reference: Option<String>,
    /// Whether its `channel.item.outcome` was evented already: an uncertain
    /// send's is, before its backend is asked to resolve it.
    evented: bool,
}

impl Ended {
    /// What a send's `resolution` makes of it.
    fn resolved(resolution: Resolution) -> Self {
        match resolution {
            Resolution::Accepted { reference } => Self::accepted(reference),
            Resolution::NotAccepted { reason } => Self::not_accepted(reason),
            // A send's resolution is one of the three a send answers.
            other => Self::uncertain(other.parts().1.unwrap_or_default()),
        }
    }

    fn accepted(reference: Option<String>) -> Self {
        Self {
            outcome: ItemOutcome::Accepted,
            wire: "accepted",
            reason: None,
            reference,
            evented: false,
        }
    }

    fn not_accepted(reason: String) -> Self {
        Self {
            outcome: ItemOutcome::NotAccepted,
            wire: "not_accepted",
            reason: Some(reason),
            reference: None,
            evented: false,
        }
    }

    fn refused(wire: &'static str, reason: &str) -> Self {
        Self {
            outcome: ItemOutcome::Refused,
            wire,
            reason: Some(reason.to_string()),
            reference: None,
            evented: false,
        }
    }

    fn uncertain(reason: &str) -> Self {
        Self {
            outcome: ItemOutcome::Uncertain,
            wire: "uncertain",
            reason: Some(reason.to_string()),
            reference: None,
            evented: false,
        }
    }
}

/// What crosses one way under `contract`, as the holder's instructions say it:
/// a typed one with its JSON Schema, `schema`, when the interpreter rendered
/// one.
fn contract_text(contract: &Contract, schema: Option<&str>) -> String {
    match (contract, schema) {
        (Contract::Text, _) => "a `str`".to_string(),
        (Contract::Json, _) => {
            "any JSON value, as the `dict`, `list` or scalar it decodes to".to_string()
        }
        (Contract::Nothing, _) => "nothing".to_string(),
        (Contract::Typed(path), schema) => {
            let (module, name) = path.split_once(':').unwrap_or(("", path));
            let mut text = format!("a `{name}`, the class `{module}` holds");
            if let Some(schema) = schema {
                text.push_str(", whose JSON Schema is:");
                for line in schema.lines() {
                    text.push_str("\n      ");
                    text.push_str(line);
                }
            }
            text
        }
    }
}

/// Why `body`, `size` bytes as JSON, cannot be sent on `channel`, whose
/// contract that way is `sends` -- `schema` compiled for a typed one -- if it
/// cannot.
fn unsendable(
    channel: &str,
    sends: &Contract,
    schema: Option<&jsonschema::Validator>,
    body: &Value,
    size: usize,
) -> Option<String> {
    if size > MESSAGE_MAX {
        return Some(format!(
            "the message is {size} bytes as JSON, past the {MESSAGE_MAX} a channel carries"
        ));
    }
    match (sends, schema) {
        (Contract::Nothing, _) => Some(format!("channel {channel:?} sends nothing")),
        (Contract::Text, _) if !body.is_string() => {
            Some(format!("channel {channel:?} sends str, not that"))
        }
        (Contract::Typed(path), Some(schema)) => schema.validate(body).err().map(|error| {
            // Masked, so the message names the problem and not the value.
            let at = error.instance_path().to_string();
            format!(
                "channel {channel:?} sends {path}: at {}: {}",
                if at.is_empty() { "/" } else { &at },
                error.masked()
            )
        }),
        (Contract::Typed(path), None) => Some(format!(
            "channel {channel:?} sends {path}, whose schema the host does not have"
        )),
        _ => None,
    }
}

/// The text of `value`, a field of a line, or nothing.
fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// Why a request ended, as its end's line says it: its message, else its
/// error's text.
fn said_why(line: &Value) -> String {
    match text_of(&line["message"]) {
        message if message.is_empty() => text_of(&line["error"]),
        message => message,
    }
}

/// The fields of a `channel.settle` line ending an outbound request as
/// `settle` says.
fn settle_line(settle: Settle) -> Value {
    match settle {
        Settle::Reply(value) => json!({"outcome": "replied", "value": value}),
        Settle::Fail(message) => json!({"outcome": "failed", "message": message}),
        Settle::Cancel(reason) => json!({"outcome": "cancelled", "message": reason}),
    }
}

/// The `channel.settle` line ending an outbound request as its backend's
/// `answer` to its withdrawal says.
fn withdrawn_line(answer: WithdrawAnswer) -> Value {
    let settle = match answer {
        WithdrawAnswer::Withdrawn => Settle::Cancel("its far end withdrew it".to_string()),
        WithdrawAnswer::Replied(value) => Settle::Reply(value),
        WithdrawAnswer::Failed(message) => Settle::Fail(message),
    };
    let mut line = settle_line(settle);
    line["by"] = json!("backend");
    line
}

/// What the interpreter's `refusal` of an item pushed on `name` is to its
/// owner.
fn refused(name: &str, refusal: PostRefusal) -> DeliverError {
    match refusal.code.as_deref() {
        Some("full") => DeliverError::Full,
        Some("closed") => DeliverError::Closed(refusal.message),
        Some("unknown") => DeliverError::UnknownChannel(name.to_string()),
        _ if !refusal.problems.is_empty() => DeliverError::Contract(refusal.problems),
        _ => DeliverError::Contract(vec![refusal.message]),
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use crate::harness::{DEFAULT_DRAIN, QUESTION_CHANNEL, QuestionBackend, SessionBuilder};
    use crate::python::testing::within;

    #[tokio::test]
    async fn shutdown_releases_channels_and_question_ids_while_the_interpreter_table_lives() {
        let config = crate::config::Config::load_from_str("").expect("empty config");
        let (backend, _notices) = QuestionBackend::new();
        let session = within(
            SessionBuilder::new(config, None, None)
                .no_primary()
                .question_backend(backend)
                .start_on_host(),
        )
        .await
        .expect("session");
        let interpreter = session.interpreter().downgrade();
        let channel = session.channel(QUESTION_CHANNEL).expect("question channel");
        let table = Arc::downgrade(&channel.table);
        let name = channel
            .table
            .question_ids
            .asked(1, Some("channel-shutdown-reservation-test"));
        drop(channel);
        within(session.shutdown(DEFAULT_DRAIN)).await;
        assert!(
            table.upgrade().is_none(),
            "the interpreter callback retained the channel table"
        );
        let next = super::super::questions::QuestionIds::default();
        assert_eq!(
            next.asked(1, Some(&name)),
            name,
            "the reservation was not released"
        );
        drop(interpreter);
    }
}

#[cfg(test)]
mod plain_completion_cut_tests {
    use super::*;
    use crate::harness::{SessionBuilder, event::Received};
    use crate::python::testing::within;
    struct Never;
    impl ChannelBackend for Never {
        fn send(&self, _: Outbound) -> BackendFuture<'_, SendAnswer> {
            unreachable!()
        }
        fn consumed(&self, _: Consumed) -> BackendFuture<'_, io::Result<()>> {
            unreachable!()
        }
        fn settled(&self, _: Settled) -> BackendFuture<'_, io::Result<()>> {
            unreachable!()
        }
        fn withdrawn(&self, _: Withdrawal) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
            unreachable!()
        }
        fn resolve_send(&self, _: Query) -> BackendFuture<'_, SendAnswer> {
            unreachable!()
        }
        fn resolve_withdrawal(&self, _: Query) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
            unreachable!()
        }
        fn positions(&self, _: Positions) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }
    #[tokio::test]
    async fn cut_checks_ignore_retained_history_and_track_only_live_reservations() {
        let session = within(
            SessionBuilder::new(crate::config::Config::default(), None, None)
                .no_primary()
                .channel(ChannelDefinition::new("inbox"), Arc::new(Never))
                .start_on_host(),
        )
        .await
        .unwrap();
        let table = session.channel("inbox").unwrap().table;
        let channels = Channels(table.clone());
        let delivery = table.interpreter.mint().message();
        table.with(|state| {
            let channel = state.find_mut("inbox").unwrap();
            for index in 0..100_000 {
                channel.record_item(
                    format!("old-{index}"),
                    Taken::Queued(DeliveryId::Message(delivery), Position::Acknowledged),
                );
            }
            assert_eq!(channel.pushing, 0);
        });
        let end = Instant::now() + Duration::from_secs(5);
        let mut checks = 0;
        while checks < 10_000 && Instant::now() < end {
            assert!(channels.cut_blockers().is_empty());
            checks += 1;
        }
        assert_eq!(
            checks, 10_000,
            "cut checks grew with retained historical IDs"
        );
        assert_eq!(
            channels.names(),
            ["inbox".to_string(), "__questions".to_string()]
        );
        table.with(|state| {
            let channel = state.find_mut("inbox").unwrap();
            channel.record_item("pending".into(), Taken::Pushing);
            channel.record_item("pending".into(), Taken::Pushing);
            assert_eq!(channel.pushing, 1);
            channel
                .deliveries
                .insert(delivery, ("pending".into(), None));
            channel.notifying = true;
        });
        assert!(!channels.cut_blockers().is_empty());
        table.consumed("primary", "inbox", delivery, None); // receipt may beat the post answer
        assert_eq!(table.state.borrow().find("inbox").unwrap().pushing, 0);
        table
            .posted(
                "inbox",
                "pending",
                None,
                delivery,
                Ok(Ok(Posted {
                    pending: 0,
                    request: None,
                })),
            )
            .unwrap();
        assert!(
            !channels.cut_blockers().is_empty(),
            "consumption notice remains live"
        );
        table.acknowledged("inbox");
        table.with(|state| state.find_mut("inbox").unwrap().notifying = false);
        assert!(channels.cut_blockers().is_empty());
        table.with(|state| {
            let channel = state.find_mut("inbox").unwrap();
            channel.record_item("removed".into(), Taken::Pushing);
            channel.forget_item("removed");
            assert_eq!(channel.pushing, 0);
        });
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn unresolved_plain_push_blocks_a_cut_but_queued_plain_unread_does_not() {
        let session = within(
            SessionBuilder::new(crate::config::Config::default(), None, None)
                .no_primary()
                .storage(Arc::new(super::super::cut::MemoryStorage::default()))
                .channel(ChannelDefinition::new("inbox"), Arc::new(Never))
                .start_on_host(),
        )
        .await
        .unwrap();
        let table = session.channel("inbox").unwrap().table;
        let channels = Channels(table.clone());
        table.with(|state| {
            state
                .find_mut("inbox")
                .unwrap()
                .record_item("pre-cut-push".into(), Taken::Pushing);
        });
        assert!(
            channels
                .cut_blockers()
                .iter()
                .any(|why| why.contains("inbox"))
        );
        let options = super::super::SaveOptions {
            preparation: None,
            ..Default::default()
        };
        let unresolved = within(session.save(options.clone())).await;
        assert_eq!(
            unresolved.status,
            super::super::CutStatus::Refused,
            "{unresolved:?}"
        );
        assert!(!unresolved.staged);
        assert!(
            unresolved
                .blockers
                .iter()
                .any(|why| why.contains("external channel inbox"))
        );
        let delivery = table.interpreter.mint().message();
        table
            .posted(
                "inbox",
                "pre-cut-push",
                None,
                delivery,
                Ok(Ok(Posted {
                    pending: 1,
                    request: None,
                })),
            )
            .unwrap();
        assert!(
            channels.cut_blockers().is_empty(),
            "queued plain unread is not an open request"
        );
        let queued = within(session.save(options)).await;
        assert_eq!(queued.status, super::super::CutStatus::Staged, "{queued:?}");
        assert!(queued.staged);
        // A refused post also leaves no reservation, without making plain unread work open.
        table.with(|state| {
            state
                .find_mut("inbox")
                .unwrap()
                .record_item("refused-push".into(), Taken::Pushing);
        });
        assert!(!channels.cut_blockers().is_empty());
        let refused = table.posted(
            "inbox",
            "refused-push",
            None,
            table.interpreter.mint().message(),
            Ok(Err(PostRefusal {
                code: Some("full".into()),
                message: "full".into(),
                problems: Vec::new(),
            })),
        );
        assert!(refused.is_err());
        assert!(channels.cut_blockers().is_empty());
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn plain_post_refusal_keeps_the_reservation_until_its_event_is_fenced() {
        let mut builder = SessionBuilder::new(crate::config::Config::default(), None, None)
            .no_primary()
            .channel(ChannelDefinition::new("inbox"), Arc::new(Never));
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let table = session.channel("inbox").unwrap().table;
        let delivery = table.interpreter.mint().message();
        table.with(|state| {
            state
                .find_mut("inbox")
                .unwrap()
                .record_item("pending".into(), Taken::Pushing);
        });
        let lifecycle = table.lifecycle.clone();
        let sequence = {
            let fence = lifecycle.cut_admission();
            let attempts = lifecycle.cut_attempts();
            let completing = table.clone();
            let worker = std::thread::spawn(move || {
                completing.posted(
                    "inbox",
                    "pending",
                    None,
                    delivery,
                    Ok(Err(PostRefusal {
                        code: Some("full".into()),
                        message: "full".into(),
                        problems: Vec::new(),
                    })),
                )
            });
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while lifecycle.cut_attempts() == attempts {
                assert!(std::time::Instant::now() < end);
                std::thread::yield_now();
            }
            assert_eq!(
                table
                    .state
                    .borrow()
                    .find("inbox")
                    .unwrap()
                    .items
                    .get("pending"),
                Some(&Taken::Pushing)
            );
            let sequence = lifecycle.events().tally().last;
            drop(fence);
            assert!(worker.join().unwrap().is_err());
            sequence
        };
        assert!(Channels(table.clone()).cut_blockers().is_empty());
        let mut refused = false;
        while let Ok(Received::Event(event)) = events.try_recv() {
            if matches!(event.payload, Payload::MessageRefused { message, .. } if message == delivery)
            {
                refused = true;
                assert!(event.id > sequence);
            }
        }
        assert!(refused);
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn consumed_position_and_receipt_publish_before_notice_acknowledgement() {
        let mut builder = SessionBuilder::new(crate::config::Config::default(), None, None)
            .no_primary()
            .channel(ChannelDefinition::new("inbox"), Arc::new(Never));
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let table = session.channel("inbox").unwrap().table;
        let delivery = table.interpreter.mint().message();
        table.with(|state| {
            let channel = state.find_mut("inbox").unwrap();
            channel
                .deliveries
                .insert(delivery, ("plain-item".into(), None));
            channel.record_item(
                "plain-item".into(),
                Taken::Queued(DeliveryId::Message(delivery), Position::Unread),
            );
            channel.unread += 1;
            channel.notifying = true; // a notice worker is already running
        });
        let lifecycle = table.lifecycle.clone();
        let sequence = {
            let fence = lifecycle.cut_admission();
            let attempts = lifecycle.cut_attempts();
            let receiving = table.clone();
            let worker =
                std::thread::spawn(move || receiving.consumed("primary", "inbox", delivery, None));
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while lifecycle.cut_attempts() == attempts {
                assert!(std::time::Instant::now() < end);
                std::thread::yield_now();
            }
            let unread = table.state.borrow().find("inbox").unwrap().unread;
            assert_eq!(
                unread, 1,
                "consumption crossed the fence before MessageReceived"
            );
            let sequence = lifecycle.events().tally().last;
            drop(fence);
            worker.join().unwrap();
            sequence
        };
        table.acknowledged("inbox");
        table.with(|state| state.find_mut("inbox").unwrap().notifying = false);
        let (mut receipt, mut acknowledgement) = (None, None);
        while let Ok(Received::Event(event)) = events.try_recv() {
            match event.payload {
                Payload::MessageReceived { message, .. } if message == delivery => {
                    receipt = Some(event.id)
                }
                Payload::ChannelConsumed { delivery: id, .. } if id == delivery => {
                    acknowledgement = Some(event.id)
                }
                _ => {}
            }
        }
        assert!(receipt.unwrap() > sequence);
        assert!(acknowledgement.unwrap() > receipt.unwrap());
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn outbound_terminal_removal_and_event_share_the_cut_fence() {
        let mut builder = SessionBuilder::new(crate::config::Config::default(), None, None)
            .no_primary()
            .channel(
                ChannelDefinition::new("out").kind(ChannelKind::Request(Direction::Outbound)),
                Arc::new(Never),
            );
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let table = session.channel("out").unwrap().table;
        let item = table.interpreter.mint().message();
        table.with(|state| {
            state.find_mut("out").unwrap().outgoing.insert(
                888,
                Outgoing {
                    agent: "primary".into(),
                    item,
                    reference: None,
                    state: Out::Waiting,
                    question: None,
                },
            );
        });
        let lifecycle = table.lifecycle.clone();
        let sequence = {
            let fence = lifecycle.cut_admission();
            let attempts = lifecycle.cut_attempts();
            let ending = table.clone();
            let worker = std::thread::spawn(move || {
                ending.outbound_ended("primary", "out", 888, &json!({"outcome":"accepted"}))
            });
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while lifecycle.cut_attempts() == attempts {
                assert!(std::time::Instant::now() < end);
                std::thread::yield_now();
            }
            assert!(
                table
                    .state
                    .borrow()
                    .find("out")
                    .unwrap()
                    .outgoing
                    .contains_key(&888)
            );
            let sequence = lifecycle.events().tally().last;
            drop(fence);
            worker.join().unwrap();
            sequence
        };
        assert!(
            table
                .state
                .borrow()
                .find("out")
                .unwrap()
                .outgoing
                .is_empty()
        );
        let mut published = false;
        while let Ok(Received::Event(event)) = events.try_recv() {
            if matches!(event.payload, Payload::ChannelRequestEnded { request, .. } if request.get() == 888)
            {
                published = true;
                assert!(event.id > sequence);
            }
        }
        assert!(published);
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn accepted_plain_completion_keeps_its_flight_until_outcome_and_handoff_are_fenced() {
        let mut builder = SessionBuilder::new(crate::config::Config::default(), None, None)
            .no_primary()
            .channel(ChannelDefinition::new("out"), Arc::new(Never));
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let table = session.channel("out").unwrap().table;
        let item = table.interpreter.mint().message();
        table.with(|state| {
            state.find_mut("out").unwrap().flights.insert(
                item,
                Flight {
                    agent: "primary".into(),
                    unsent: CancellationToken::new(),
                },
            );
        });
        let lifecycle = table.lifecycle.clone();
        let sequence = {
            let fence = lifecycle.cut_admission();
            let attempts = lifecycle.cut_attempts();
            let completing = table.clone();
            let worker = std::thread::spawn(move || {
                completing.finish(
                    "primary",
                    Waiter::Send(987),
                    "out",
                    item,
                    Ended::accepted(None),
                    true,
                )
            });
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while lifecycle.cut_attempts() == attempts {
                assert!(std::time::Instant::now() < end);
                std::thread::yield_now();
            }
            assert!(
                table
                    .state
                    .borrow()
                    .find("out")
                    .unwrap()
                    .flights
                    .contains_key(&item)
            );
            let sequence = lifecycle.events().tally().last;
            drop(fence);
            worker.join().unwrap();
            sequence
        };
        assert!(table.state.borrow().find("out").unwrap().flights.is_empty());
        let mut published = false;
        while let Ok(Received::Event(event)) = events.try_recv() {
            if matches!(event.payload, Payload::ChannelItemOutcome { item: id, outcome: ItemOutcome::Accepted, .. } if id == item)
            {
                published = true;
                assert!(event.id > sequence);
            }
        }
        assert!(published);
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }
}

#[cfg(test)]
mod restore_tests {
    use super::*;
    use crate::python::host::{Outcome, PRIMARY};
    use crate::python::testing::{ok, start_on_host_rpyc, within};

    struct Backend;
    impl ChannelBackend for Backend {
        fn send(&self, _: Outbound) -> BackendFuture<'_, SendAnswer> {
            panic!("restore must never send")
        }
        fn consumed(&self, _: Consumed) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn settled(&self, _: Settled) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn withdrawn(&self, _: Withdrawal) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
            Box::pin(async { Ok(WithdrawAnswer::Withdrawn) })
        }
        fn resolve_send(&self, _: Query) -> BackendFuture<'_, SendAnswer> {
            panic!("restore must not resolve automatically")
        }
        fn resolve_withdrawal(&self, _: Query) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
            panic!("restore must not resolve automatically")
        }
        fn positions(&self, _: Positions) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn item(name: &str, id: u64) -> Value {
        json!({"item":name, "delivery":{"kind":"message", "id":id}, "reference":format!("row-{name}")})
    }
    fn seeds() -> Vec<Value> {
        vec![
            json!({"name":"inbox", "kind":"plain", "unread":[item("a",102),item("b",103)],
            "consumed":item("consumed",101), "acknowledged":item("acknowledged",100),
            "unacknowledged":[item("consumed",101)], "acknowledged_items":[item("older",99)]}),
            json!({"name":"requests", "kind":"request", "direction":"outbound", "outstanding":[
                {"request":201,"item":104,"agent":"old-root","state":"waiting","reference":"ticket-201"},
                {"request":202,"item":105,"agent":"old-root","state":"uncertain_send","reference":"ticket-202"}
            ]}),
        ]
    }
    async fn run(interpreter: &Interpreter, source: &str) -> Outcome {
        within(interpreter.submit(source).unwrap().outcome()).await
    }
    async fn fixture() -> (Interpreter, Channels) {
        let interpreter = start_on_host_rpyc(Events::off(), None).await;
        let lifecycle = Lifecycle::starting(Events::off());
        let channels = Channels::new(
            vec![
                (ChannelDefinition::new("inbox").bound(2), Arc::new(Backend)),
                (
                    ChannelDefinition::new("requests")
                        .kind(ChannelKind::Request(Direction::Outbound)),
                    Arc::new(Backend),
                ),
            ],
            &interpreter,
            &lifecycle,
            None,
        );
        (interpreter, channels)
    }

    // Exercise the production receipt/ack handlers, including receipts which
    // beat the post answer. Suppress the backend worker so acknowledgements are
    // deterministic; no full snapshots are constructed inside this loop.
    fn receive_indexed_message(table: &Arc<Table>, id: u64, final_prefix: u64) {
        let delivery = MessageId::new(id);
        let name = format!("receipt-{id}");
        table.with(|state| {
            let chan = state.find_mut("inbox").unwrap();
            chan.notifying = true;
            chan.record_item(name.clone(), Taken::Pushing);
            chan.deliveries.insert(delivery, (name.clone(), None));
            chan.index_message(delivery, Position::Unread);
        });
        if id.is_multiple_of(2) {
            table.consumed(PRIMARY, "inbox", delivery, None);
        }
        assert_eq!(
            table
                .posted(
                    "inbox",
                    &name,
                    None,
                    delivery,
                    Ok(Ok(Posted {
                        pending: 1,
                        request: None
                    })),
                )
                .unwrap(),
            Delivered::Queued {
                delivery: DeliveryId::Message(delivery)
            },
        );
        table.consumed(PRIMARY, "inbox", delivery, None);
        table.with(|state| {
            let chan = state.find_mut("inbox").unwrap();
            assert_eq!(
                chan.notices.len(),
                1,
                "duplicate receipt must not notify twice"
            );
            assert_eq!(
                chan.consumed.as_ref().unwrap().delivery,
                DeliveryId::Message(MessageId::new(final_prefix))
            );
            assert_eq!(chan.unread, 0);
            assert_eq!(chan.pushing, 0);
        });
        table.acknowledged("inbox");
        table.with(|state| {
            let chan = state.find_mut("inbox").unwrap();
            assert_eq!(
                chan.acknowledged.as_ref().unwrap().delivery,
                DeliveryId::Message(MessageId::new(final_prefix))
            );
            assert!(chan.notices.is_empty());
        });
        assert!(matches!(
            table.push("inbox", &Inbound::message(&name, "backend", json!("duplicate"))),
            Push::Answered(Ok(Delivered::Repeat {
                delivery: DeliveryId::Message(repeated),
                position: Position::Acknowledged,
            })) if repeated == delivery
        ));
    }

    #[tokio::test]
    async fn hundred_thousand_normal_receipts_keep_incremental_prefixes() {
        let (interpreter, channels) = fixture().await;
        // Large enough to catch lifetime rescanning without timing assertions.
        for id in 1..=100_000 {
            receive_indexed_message(&channels.0, id, id);
        }
        let snapshot = channels.snapshot();
        assert_eq!(snapshot[0].acknowledged_items.len(), 100_000);
        assert!(snapshot[0].unread.is_empty());
        assert!(snapshot[0].unacknowledged.is_empty());
        drop(interpreter);
    }

    #[tokio::test]
    async fn hundred_thousand_restored_receipts_keep_sparse_gaps_and_prefixes() {
        const N: u64 = 100_000;
        let (interpreter, channels) = fixture().await;
        let receipt = |id| item(&format!("receipt-{id}"), id);
        channels
            .restore(&[json!({
                "name": "inbox", "kind": "plain",
                "unread": (1..=N).map(receipt).collect::<Vec<_>>(),
                "acknowledged_items": (N + 1..=2 * N).map(receipt).collect::<Vec<_>>(),
            })])
            .unwrap();
        channels.0.with(|state| {
            let chan = state.find_mut("inbox").unwrap();
            assert_eq!(chan.unread_messages.len(), N as usize);
            assert_eq!(chan.acknowledged_messages.len(), N as usize);
            chan.advance_prefixes();
            assert!(chan.consumed.is_none());
            assert!(chan.acknowledged.is_none());
        });
        for id in 1..=N {
            // The last gap releases the entire sparse acknowledged suffix.
            receive_indexed_message(&channels.0, id, if id == N { 2 * N } else { id });
        }
        let snapshot = channels.snapshot();
        assert_eq!(snapshot[0].acknowledged_items.len(), (2 * N) as usize);
        assert!(snapshot[0].awaiting_redelivery.is_empty());
        assert!(snapshot[0].unacknowledged.is_empty());
        drop(interpreter);
    }

    #[tokio::test]
    async fn restored_explicit_acknowledgement_overrides_consumed_prefix_entry() {
        let (_interpreter, channels) = fixture().await;
        channels
            .restore(&[json!({
                "name": "inbox", "kind": "plain",
                "acknowledged": item("receipt-1", 1),
                "consumed": item("receipt-2", 2),
                "acknowledged_items": [
                {"item": "receipt-1", "delivery": {"kind": "message", "id": 1}},
                item("receipt-2", 2), item("receipt-5", 5)
            ],
                "unread": [item("receipt-3", 3)],
                "unacknowledged": [item("receipt-4", 4)],
            })])
            .unwrap();
        channels.0.with(|state| {
            let chan = state.find_mut("inbox").unwrap();
            assert_eq!(
                chan.items["receipt-2"],
                Taken::Queued(
                    DeliveryId::Message(MessageId::new(2)),
                    Position::Acknowledged
                )
            );
            assert_eq!(
                chan.acknowledged_items()[0].reference.as_deref(),
                Some("row-receipt-1")
            );
            chan.advance_prefixes();
            assert_eq!(chan.acknowledged.as_ref().unwrap().item, "receipt-2");
            assert_eq!(chan.consumed.as_ref().unwrap().item, "receipt-2");
            chan.notifying = true;
        });
        // Acknowledge a consumed receipt beyond an unread gap: still sparse.
        channels.0.with(|state| {
            let chan = state.find_mut("inbox").unwrap();
            chan.push_notice(Notice::Consumed(
                Consumed {
                    channel: "inbox".into(),
                    item: "receipt-4".into(),
                    delivery: MessageId::new(4),
                    reference: None,
                },
                PRIMARY.into(),
            ));
        });
        channels.0.acknowledged("inbox");
        assert_eq!(
            channels.snapshot()[0].acknowledged.as_ref().unwrap().item,
            "receipt-2"
        );
        receive_indexed_message(&channels.0, 3, 5);
    }

    #[tokio::test]
    async fn restored_positions_redeliver_once_and_settle_without_replaying() {
        let (interpreter, channels) = fixture().await;
        channels.restore(&seeds()).unwrap();
        within(interpreter.restore_continuation(
            serde_json::Map::from_iter([("ticket".into(), json!("u-42"))]),
            json!({}),
        ))
        .await
        .unwrap();
        let inbox = channels.handle("inbox").unwrap();
        assert_eq!(inbox.awaiting_redelivery().len(), 2);
        let snapshot = channels.snapshot();
        assert!(snapshot[0].unread.is_empty());
        assert_eq!(snapshot[0].unacknowledged[0].item, "consumed");
        assert_eq!(snapshot[0].consumed.as_ref().unwrap().item, "consumed");
        assert_eq!(
            snapshot[0].acknowledged.as_ref().unwrap().item,
            "acknowledged"
        );
        assert_eq!(
            snapshot[1].outstanding[0].reference.as_deref(),
            Some("ticket-201")
        );
        within(channels.declare(&interpreter, Duration::from_secs(10)))
            .await
            .unwrap();
        within(interpreter.open(PRIMARY)).await.unwrap();
        assert_eq!(
            run(
                &interpreter,
                "ch = runtime.channels['inbox']; print(ch.pending(), ch.awaiting_redelivery)"
            )
            .await,
            ok("0 ('a', 'b')\n")
        );
        // Invalid payloads do not lose the saved reservation.
        assert!(matches!(
            within(inbox.deliver(Inbound::message("a", "backend", json!(12)))).await,
            Err(DeliverError::Contract(_))
        ));
        assert_eq!(inbox.awaiting_redelivery().len(), 2);
        for (name, id) in [("a", 102), ("b", 103)] {
            assert_eq!(
                within(inbox.deliver(Inbound::message(name, "backend", json!(name))))
                    .await
                    .unwrap(),
                Delivered::Queued {
                    delivery: DeliveryId::Message(MessageId::new(id))
                }
            );
            assert_eq!(
                within(inbox.deliver(Inbound::message(name, "backend", json!(name))))
                    .await
                    .unwrap(),
                Delivered::Repeat {
                    delivery: DeliveryId::Message(MessageId::new(id)),
                    position: Position::Unread
                }
            );
        }
        assert!(inbox.awaiting_redelivery().is_empty());
        assert_eq!(
            run(&interpreter, "print(ch.pending(), ch.awaiting_redelivery)").await,
            ok("2 ()\n")
        );
        assert_eq!(
            within(inbox.deliver(Inbound::message("consumed", "backend", json!("old"))))
                .await
                .unwrap(),
            Delivered::Repeat {
                delivery: DeliveryId::Message(MessageId::new(101)),
                position: Position::Consumed
            }
        );
        assert_eq!(
            within(inbox.deliver(Inbound::message("acknowledged", "backend", json!("old"))))
                .await
                .unwrap(),
            Delivered::Repeat {
                delivery: DeliveryId::Message(MessageId::new(100)),
                position: Position::Acknowledged
            }
        );
        assert_eq!(
            within(inbox.deliver(Inbound::message("older", "backend", json!("old"))))
                .await
                .unwrap(),
            Delivered::Repeat {
                delivery: DeliveryId::Message(MessageId::new(99)),
                position: Position::Acknowledged
            }
        );
        assert_eq!(
            run(
                &interpreter,
                "print((await ch.receive()).id, (await ch.receive()).id)"
            )
            .await,
            ok("102 103\n")
        );
        let delivered = within(inbox.deliver(Inbound::message("new", "backend", json!("new"))))
            .await
            .unwrap();
        assert!(delivered.delivery().message().unwrap().get() > 202);
        assert_eq!(
            run(&interpreter, "print((await ch.receive()).body)").await,
            ok("new\n")
        );
        let requests = channels.handle("requests").unwrap();
        within(requests.settle(AgentRequestId::new(201), Settle::Reply(json!("yes"))))
            .await
            .unwrap();
        assert_eq!(run(&interpreter, "print(runtime.continuation.restored['ticket'])\nassert '201' in runtime.continuation.restored\nassert '201' in list(runtime.continuation.restored)").await, ok("u-42\n"));
        assert_eq!(channels.counts_of(PRIMARY)["requests"].pending, 1);
        assert_eq!(channels.counts_of(PRIMARY)["requests"].restored, vec![201]);
        let counted = within(interpreter.pending()).await.unwrap();
        assert_eq!(counted["requests"].restored, vec![201]);
        assert_eq!(run(&interpreter, "sleeping = asyncio.create_task(asyncio.sleep(60))\ntry:\n    await runtime.wait({sleeping})\nexcept runtime.MessageAvailable as e:\n    print('arrival')\nfinally:\n    sleeping.cancel()").await, ok("arrival\n"));
        assert_eq!(
            run(&interpreter, "print(runtime.continuation.restored['201'])").await,
            ok("yes\n")
        );
        assert_eq!(channels.counts_of(PRIMARY)["requests"].pending, 0);
        assert_eq!(run(&interpreter, "print(runtime.continuation.restored['201'])\nfinished = asyncio.create_task(asyncio.sleep(0))\nawait runtime.wait({finished})\nprint('no stale arrival')").await,
            ok("yes\nno stale arrival\n"));
        within(requests.settle(AgentRequestId::new(202), Settle::Fail("declined".into())))
            .await
            .unwrap();
        assert_eq!(
            run(
                &interpreter,
                "print(runtime.continuation.restored.get('202'))"
            )
            .await,
            ok("{'outcome': 'failed', 'error': 'declined'}\n")
        );
        assert!(channels.snapshot()[1].outstanding.is_empty());
        assert!(matches!(
            within(requests.settle(AgentRequestId::new(201), Settle::Reply(json!("again")))).await,
            Err(SettleError::Ended(_))
        ));
        interpreter.stop_live();
    }

    fn session_builder(
        addr: std::net::SocketAddr,
        id: &str,
        workspace: &std::path::Path,
        storage: Arc<dyn crate::harness::Storage>,
    ) -> crate::harness::SessionBuilder {
        session_builder_with_backend(addr, id, workspace, storage, Arc::new(Backend))
    }

    fn session_builder_with_backend(
        addr: std::net::SocketAddr,
        id: &str,
        workspace: &std::path::Path,
        storage: Arc<dyn crate::harness::Storage>,
        requests: Arc<dyn ChannelBackend>,
    ) -> crate::harness::SessionBuilder {
        let config = crate::config::Config::load_from_str(&format!(
            r#"
default-model = "mock"
[providers.mock]
style = "messages"
base-url = "http://{addr}"
api-key = "${{OUTRIG_TEST_CHANNEL_RESUME_KEY}}"
[models.mock]
provider = "mock"
identifier = "{}"
"#,
            crate::agent::mock_http::MODEL
        ))
        .unwrap();
        crate::harness::SessionBuilder::new(config, None, None)
            .secrets(|_: &str| Some("test".into()))
            .host_id(id)
            .host_workspace(workspace)
            .host_no_children()
            .storage(storage)
            .channel(ChannelDefinition::new("inbox"), Arc::new(Backend))
            .channel(
                ChannelDefinition::new("requests").kind(ChannelKind::Request(Direction::Outbound)),
                requests,
            )
    }

    fn capture_options() -> crate::harness::SaveOptions {
        crate::harness::SaveOptions {
            preparation: None,
            ..Default::default()
        }
    }

    async fn saved_checkpoint(session: &crate::harness::Session) -> crate::harness::Checkpoint {
        let mut saved = within(session.save(capture_options())).await;
        assert!(saved.staged, "{saved:?}");
        assert!(matches!(
            within(saved.publication.as_mut().unwrap().outcome()).await,
            crate::harness::PublicationOutcome::Committed { .. }
        ));
        saved.checkpoint.unwrap()
    }

    fn channel_snapshot(session: &crate::harness::Session, name: &str) -> ChannelSnapshot {
        session
            .channels()
            .into_iter()
            .find(|c| c.name == name)
            .unwrap()
    }

    #[tokio::test]
    async fn session_channel_saved_unread_gap_survives_two_real_checkpoints() {
        use crate::agent::mock_http;
        use crate::harness::{DEFAULT_DRAIN, Reconciliation, Storage};
        use crate::python::testing::until;
        let workspace = tempfile::tempdir().unwrap();
        let (addr, mut model_requests) = mock_http::start(vec![]).await;
        let storage: Arc<dyn Storage> = Arc::new(crate::harness::cut::MemoryStorage::default());
        let a = within(
            session_builder(addr, "channel-gap-a", workspace.path(), storage.clone())
                .start_on_host(),
        )
        .await
        .unwrap();
        let old = within(a.channel("inbox").unwrap().deliver(Inbound::message(
            "old",
            "backend",
            json!("old payload"),
        )))
        .await
        .unwrap()
        .delivery();
        assert_eq!(channel_snapshot(&a, "inbox").unread[0].delivery, old);
        let first = saved_checkpoint(&a).await;
        within(a.shutdown(DEFAULT_DRAIN)).await;

        let b = within(
            session_builder(addr, "channel-gap-b", workspace.path(), storage.clone())
                .resume(first.clone(), Reconciliation::default())
                .start_on_host(),
        )
        .await
        .unwrap();
        assert_eq!(b.resumed().unwrap().checkpoint.as_ref(), Some(&first));
        assert_eq!(
            run(
                b.interpreter(),
                "ch = runtime.channels['inbox']; print(ch.pending(), ch.awaiting_redelivery)"
            )
            .await,
            ok("0 ('old',)\n")
        );
        let fresh = within(b.channel("inbox").unwrap().deliver(Inbound::message(
            "fresh",
            "backend",
            json!("fresh payload"),
        )))
        .await
        .unwrap()
        .delivery();
        assert!(fresh.message().unwrap() > old.message().unwrap());
        assert_eq!(
            run(b.interpreter(), "print((await ch.receive()).body)").await,
            ok("fresh payload\n")
        );
        until(
            "fresh consumption acknowledged before the second save",
            || {
                channel_snapshot(&b, "inbox")
                    .acknowledged_items
                    .iter()
                    .any(|i| i.delivery == fresh)
            },
        )
        .await;
        let snapshot = channel_snapshot(&b, "inbox");
        assert!(snapshot.consumed.is_none());
        assert!(snapshot.acknowledged.is_none());
        assert_eq!(snapshot.awaiting_redelivery[0].delivery, old);
        let second = saved_checkpoint(&b).await;
        assert_eq!(second.resumed_from.as_deref(), Some(&first));
        within(b.shutdown(DEFAULT_DRAIN)).await;

        // Exercise storage lookup, package validation and SessionBuilder restore before
        // the old payload has ever been supplied to either resumed interpreter.
        let c = within(
            session_builder(addr, "channel-gap-c", workspace.path(), storage.clone())
                .resume(second.clone(), Reconciliation::default())
                .start_on_host(),
        )
        .await
        .unwrap();
        assert_eq!(c.resumed().unwrap().checkpoint.as_ref(), Some(&second));
        assert_eq!(
            run(
                c.interpreter(),
                "ch = runtime.channels['inbox']; print(ch.pending(), ch.awaiting_redelivery)"
            )
            .await,
            ok("0 ('old',)\n")
        );
        let inbox = c.channel("inbox").unwrap();
        assert_eq!(
            within(inbox.deliver(Inbound::message("fresh", "backend", json!("duplicate"))))
                .await
                .unwrap(),
            Delivered::Repeat {
                delivery: fresh,
                position: Position::Acknowledged
            }
        );
        assert_eq!(
            within(inbox.deliver(Inbound::message("old", "backend", json!("old payload"))))
                .await
                .unwrap(),
            Delivered::Queued { delivery: old }
        );
        assert_eq!(
            run(
                c.interpreter(),
                "d = await ch.receive(); print(d.id, d.body)"
            )
            .await,
            ok(&format!("{} old payload\n", old.message().unwrap().get()))
        );
        until("old receipt closes the prefix gap", || {
            channel_snapshot(&c, "inbox")
                .acknowledged
                .as_ref()
                .is_some_and(|i| i.delivery == fresh)
        })
        .await;
        let snapshot = channel_snapshot(&c, "inbox");
        assert_eq!(snapshot.consumed.as_ref().unwrap().delivery, fresh);
        assert!(snapshot.awaiting_redelivery.is_empty());
        assert!(snapshot.unread.is_empty());
        assert!(
            mock_http::drain(&mut model_requests).is_empty(),
            "no model rounds or replay"
        );
        within(c.shutdown(DEFAULT_DRAIN)).await;
    }

    /// A real MemoryStorage with an independent count at the staging boundary: a
    /// refused wrapper operation must not merely report failure after saving bytes.
    #[derive(Default)]
    struct CountedStorage {
        memory: crate::harness::cut::MemoryStorage,
        stages: std::sync::atomic::AtomicUsize,
    }
    impl crate::harness::Storage for CountedStorage {
        fn stage<'a>(
            &'a self,
            identity: &'a str,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, ()> {
            self.stages
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.memory.stage(identity, package)
        }
        fn read<'a>(
            &'a self,
            identity: &'a str,
        ) -> crate::harness::StorageFuture<'a, Option<crate::harness::Package>> {
            self.memory.read(identity)
        }
        fn publish<'a>(
            &'a self,
            checkpoint: &'a crate::harness::Checkpoint,
            package: crate::harness::Package,
        ) -> crate::harness::StorageFuture<'a, crate::harness::PublishAnswer> {
            self.memory.publish(checkpoint, package)
        }
        fn acknowledged<'a>(
            &'a self,
            checkpoint: &'a crate::harness::Checkpoint,
        ) -> crate::harness::StorageFuture<'a, bool> {
            self.memory.acknowledged(checkpoint)
        }
    }

    #[tokio::test]
    async fn session_channel_unobserved_reply_refuses_save_and_sleep_before_staging() {
        use crate::agent::mock_http;
        use crate::harness::{
            CutStatus, DEFAULT_DRAIN, Designation, Manifest, Package, Reconciliation,
            SleepPreparation, Storage,
        };
        use std::sync::atomic::Ordering;
        let workspace = tempfile::tempdir().unwrap();
        let (addr, mut model_requests) = mock_http::start(vec![]).await;
        let storage = Arc::new(CountedStorage::default());
        // Open outgoing work is not capturable by today's cut policy; synthesize
        // only this first checkpoint, then use real SessionBuilder/cut/storage paths.
        let package = Package::new(
            Manifest {
                version: 1,
                identity: "outgoing-seed-1".into(),
                sequence: 0,
                designation: Designation::default(),
                files: vec![],
                unsupported: vec![],
                quiesced: vec![],
                mount_captures: Vec::new(),
                uncontrolled: vec![],
                dispositions: vec![],
                uncertainty: vec![],
                obligations: json!({"channels":["requests"], "positions":[{
                    "name":"requests", "kind":"request", "direction":"outbound", "outstanding":[{
                        "request":201, "item":104, "agent":"old-root", "state":"waiting", "reference":"ticket-201"
                    }]
                }]}),
            },
            [(
                "primary".into(),
                serde_json::from_value(
                    json!({"format":"outrig.conversation", "version":1, "turns":[]}),
                )
                .unwrap(),
            )]
            .into(),
            Default::default(),
        );
        let session = within(
            session_builder(addr, "channel-result-a", workspace.path(), storage.clone())
                .resume(package, Reconciliation::default())
                .start_on_host(),
        )
        .await
        .unwrap();
        let requests = session.channel("requests").unwrap();
        within(requests.settle(
            AgentRequestId::new(201),
            Settle::Reply(json!("accepted reply")),
        ))
        .await
        .unwrap();
        assert!(
            channel_snapshot(&session, "requests")
                .outstanding
                .is_empty()
        );
        let refused = within(session.save(capture_options())).await;
        assert_eq!(refused.status, CutStatus::Refused, "{refused:?}");
        assert!(!refused.staged && refused.identity.is_none(), "{refused:?}");
        assert!(
            refused
                .blockers
                .iter()
                .any(|b| b.contains("unobserved result")),
            "{refused:?}"
        );
        assert_eq!(storage.stages.load(Ordering::SeqCst), 0);
        let sleep = within(session.prepare_sleep(capture_options())).await;
        let SleepPreparation::NotStaged { cut } = sleep else {
            panic!("unobserved result must refuse sleep before staging")
        };
        assert_eq!(cut.status, CutStatus::Refused, "{cut:?}");
        assert!(!cut.staged && cut.identity.is_none(), "{cut:?}");
        assert!(
            cut.blockers.iter().any(|b| b.contains("unobserved result")),
            "{cut:?}"
        );
        assert_eq!(
            storage.stages.load(Ordering::SeqCst),
            0,
            "neither refused cut may stage a package"
        );
        assert!(
            channel_snapshot(&session, "requests")
                .outstanding
                .is_empty()
        );
        assert_eq!(
            run(
                session.interpreter(),
                "print(runtime.continuation.restored['201'])"
            )
            .await,
            ok("accepted reply\n")
        );
        let checkpoint = saved_checkpoint(&session).await;
        assert_eq!(storage.stages.load(Ordering::SeqCst), 1);
        let package = storage
            .read(&format!("{}-{}", checkpoint.session, checkpoint.sequence))
            .await
            .unwrap()
            .unwrap();
        let outgoing = package.manifest().obligations["positions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "requests")
            .unwrap();
        assert!(outgoing["outstanding"].as_array().unwrap().is_empty());
        within(session.shutdown(DEFAULT_DRAIN)).await;
        let resumed = within(
            session_builder(addr, "channel-result-b", workspace.path(), storage.clone())
                .resume(checkpoint, Reconciliation::default())
                .start_on_host(),
        )
        .await
        .unwrap();
        assert!(
            channel_snapshot(&resumed, "requests")
                .outstanding
                .is_empty()
        );
        assert_eq!(
            within(
                resumed
                    .channel("requests")
                    .unwrap()
                    .settle(AgentRequestId::new(201), Settle::Reply(json!("replay")))
            )
            .await,
            Err(SettleError::Unknown(AgentRequestId::new(201)))
        );
        assert_eq!(
            run(
                resumed.interpreter(),
                "assert '201' not in runtime.continuation.restored"
            )
            .await,
            ok("")
        );
        assert!(
            mock_http::drain(&mut model_requests).is_empty(),
            "no model rounds or replay"
        );
        within(resumed.shutdown(DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn saved_unread_gap_survives_fresh_ack_and_another_resume() {
        let (interpreter, channels) = fixture().await;
        channels
            .restore(&[json!({"name":"inbox", "kind":"plain",
            "unread":[item("a",102), item("b",103)]})])
            .unwrap();
        within(channels.declare(&interpreter, Duration::from_secs(10)))
            .await
            .unwrap();
        within(interpreter.open(PRIMARY)).await.unwrap();
        let inbox = channels.handle("inbox").unwrap();
        let delivered = within(inbox.deliver(Inbound::message("fresh", "backend", json!("fresh"))))
            .await
            .unwrap();
        let Delivered::Queued {
            delivery: DeliveryId::Message(fresh),
        } = delivered
        else {
            panic!("fresh item was not queued: {delivered:?}");
        };
        assert!(fresh.get() > 103);
        assert_eq!(
            run(
                &interpreter,
                "print((await runtime.channels['inbox'].receive()).body)"
            )
            .await,
            ok("fresh\n")
        );
        let mut state = channels.0.state.subscribe();
        within(state.wait_for(|s| {
            s.find("inbox").unwrap().items.get("fresh")
                == Some(&Taken::Queued(
                    DeliveryId::Message(fresh),
                    Position::Acknowledged,
                ))
        }))
        .await
        .unwrap();
        let snapshot = channels.snapshot();
        assert!(snapshot[0].consumed.is_none());
        assert!(snapshot[0].acknowledged.is_none());
        assert_eq!(
            snapshot[0].acknowledged_items[0].delivery,
            DeliveryId::Message(fresh)
        );
        let positions = channels.0.state.borrow().find("inbox").unwrap().positions();
        assert_eq!(positions.unread.len(), 2);
        assert_eq!(positions.acknowledged_items, snapshot[0].acknowledged_items);
        // Portable save descriptor, before either old payload has returned.
        let descriptors = channels.restore_descriptors();
        interpreter.stop_live();
        let (resumed, restored) = fixture().await;
        let mut invalid = descriptors.clone();
        invalid[0]["consumed"] = item("fresh", fresh.get());
        assert!(
            restored
                .restore(&invalid)
                .unwrap_err()
                .contains("unread item")
        );
        restored.restore(&descriptors).unwrap();
        assert_eq!(restored.restore_descriptors(), descriptors);
        within(restored.declare(&resumed, Duration::from_secs(10)))
            .await
            .unwrap();
        within(resumed.open(PRIMARY)).await.unwrap();
        let inbox = restored.handle("inbox").unwrap();
        assert_eq!(
            within(inbox.deliver(Inbound::message("fresh", "backend", json!("duplicate"))))
                .await
                .unwrap(),
            Delivered::Repeat {
                delivery: DeliveryId::Message(fresh),
                position: Position::Acknowledged
            }
        );
        for (name, id) in [("a", 102), ("b", 103)] {
            assert_eq!(
                within(inbox.deliver(Inbound::message(name, "backend", json!(name))))
                    .await
                    .unwrap(),
                Delivered::Queued {
                    delivery: DeliveryId::Message(MessageId::new(id))
                }
            );
            assert_eq!(
                run(
                    &resumed,
                    "d = await runtime.channels['inbox'].receive(); print(d.id, d.body)"
                )
                .await,
                ok(&format!("{id} {name}\n"))
            );
        }
        let mut state = restored.0.state.subscribe();
        within(state.wait_for(|s| {
            s.find("inbox")
                .unwrap()
                .acknowledged
                .as_ref()
                .is_some_and(|i| i.delivery == DeliveryId::Message(fresh))
        }))
        .await
        .unwrap();
        assert_eq!(
            restored.snapshot()[0].consumed.as_ref().unwrap().delivery,
            DeliveryId::Message(fresh)
        );
        let final_descriptors = restored.restore_descriptors();
        let (third, third_channels) = fixture().await;
        third_channels.restore(&final_descriptors).unwrap();
        assert!(
            third_channels
                .handle("inbox")
                .unwrap()
                .awaiting_redelivery()
                .is_empty()
        );
        third.stop_live();
        resumed.stop_live();
    }

    #[tokio::test]
    async fn restored_outgoing_unobserved_result_blocks_cut_until_mapping_observation() {
        let (interpreter, channels) = fixture().await;
        channels
            .restore(&[
                json!({"name":"requests", "kind":"request", "direction":"outbound",
            "outstanding":[{"request":201,"item":104,"agent":"old-root","state":"waiting"}]}),
            ])
            .unwrap();
        within(channels.declare(&interpreter, Duration::from_secs(10)))
            .await
            .unwrap();
        within(interpreter.open(PRIMARY)).await.unwrap();
        let requests = channels.handle("requests").unwrap();
        within(requests.settle(
            AgentRequestId::new(201),
            Settle::Reply(json!("accepted reply")),
        ))
        .await
        .unwrap();
        assert!(channels.snapshot()[1].outstanding.is_empty());
        assert!(
            channels
                .cut_blockers()
                .iter()
                .any(|s| s.contains("unobserved result"))
        );
        assert_eq!(run(&interpreter, "assert '201' in runtime.continuation.restored\nassert '201' in list(runtime.continuation.restored)").await, ok(""));
        assert!(
            channels
                .cut_blockers()
                .iter()
                .any(|s| s.contains("unobserved result"))
        );
        assert_eq!(
            within(requests.settle(AgentRequestId::new(201), Settle::Reply(json!("again")))).await,
            Err(SettleError::Ended(RequestEnd::Accepted))
        );
        assert_eq!(
            run(&interpreter, "print(runtime.continuation.restored['201'])").await,
            ok("accepted reply\n")
        );
        within(channels.drained()).await;
        assert!(channels.cut_blockers().is_empty());
        assert!(
            channels.restore_descriptors()[1]["outstanding"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        interpreter.stop_live();
    }

    #[tokio::test]
    async fn restored_outgoing_retries_until_late_root_installs_handles() {
        use crate::python::testing::{Flag, until};
        let (interpreter, channels) = fixture().await;
        channels
            .restore(&[
                json!({"name":"requests", "kind":"request", "direction":"outbound",
            "outstanding":[{"request":201,"item":104,"agent":"old-root","state":"waiting"}]}),
            ])
            .unwrap();
        within(channels.declare(&interpreter, Duration::from_secs(10)))
            .await
            .unwrap();
        let requests = channels.handle("requests").unwrap();
        // Startup has no primary, and the owner has not constructed a root.
        assert_eq!(
            within(requests.settle(AgentRequestId::new(201), Settle::Reply(json!("yes")))).await,
            Err(SettleError::NotReady)
        );
        let entered = Flag::new();
        let release = Flag::new();
        let app = tempfile::tempdir().unwrap();
        std::fs::write(
            app.path().join("late_holder.py"),
            format!(
                r#"
import outrig, __main__ as engine, pathlib, time
class Holder(outrig.Agent):
    '''A late owner-created root.'''
    @outrig.agent
    async def ask(self, prompt: str) -> str:
        '''Answer the prompt.'''
        ...
original_attach = engine._Outbound._attach
def paused_attach(endpoint):
    pathlib.Path({entered}).touch()
    {waiting}
    original_attach(endpoint)
engine._Outbound._attach = paused_attach
"#,
                entered = entered.py(),
                waiting = release.blocked().replace('\n', "\n    ")
            ),
        )
        .unwrap();
        within(interpreter.provision(
            &[app.path().to_str().unwrap().to_string()],
            &["late_holder".into()],
            Duration::from_secs(10),
            |_| {},
        ))
        .await
        .unwrap();
        within(interpreter.open_child(
            "c1",
            json!({"kind":"request", "construct":"Holder",
            "model":"test", "requests_max":2}),
        ))
        .await
        .unwrap();
        let root = interpreter.for_agent("c1");
        assert_eq!(
            within(requests.settle(AgentRequestId::new(201), Settle::Reply(json!("yes")))).await,
            Err(SettleError::NotReady)
        );
        let constructing = {
            let root = root.clone();
            tokio::spawn(async move {
                root.construct(&json!({"class":"late_holder:Holder", "args":[{"name":"facilities",
                    "facilities":{"requests":{"kind":"channel","name":"requests"}}}], "aliases":[]})).await
            })
        };
        until("root paused before installing restored handles", || {
            entered.exists()
        })
        .await;
        let mut state = channels.0.state.subscribe();
        within(state.wait_for(|s| s.find("requests").unwrap().holder.as_deref() == Some("c1")))
            .await
            .unwrap();
        // Even channel.attached is too early: no work handle exists in this window.
        assert_eq!(
            within(requests.settle(AgentRequestId::new(201), Settle::Reply(json!("yes")))).await,
            Err(SettleError::NotReady)
        );
        assert_eq!(channels.snapshot()[1].outstanding.len(), 1);
        release.raise();
        within(constructing).await.unwrap().unwrap().unwrap();
        within(requests.settle(AgentRequestId::new(201), Settle::Reply(json!("yes"))))
            .await
            .unwrap();
        assert_eq!(
            run(&root, "print(runtime.continuation.restored['201'])").await,
            ok("yes\n")
        );
        assert!(channels.cut_blockers().is_empty());
        interpreter.stop_live();
    }

    #[tokio::test]
    async fn restored_descriptors_round_trip_and_invalid_seed_is_atomic() {
        let (interpreter, channels) = fixture().await;
        let mut invalid = seeds();
        invalid[1]["outstanding"][0]["request"] = json!(0);
        assert!(
            channels
                .restore(&invalid)
                .unwrap_err()
                .contains("request identity")
        );
        assert!(
            channels
                .handle("inbox")
                .unwrap()
                .awaiting_redelivery()
                .is_empty()
        );
        channels.restore(&seeds()).unwrap();
        let descriptors = channels.restore_descriptors();
        assert_eq!(descriptors[0]["unread"].as_array().unwrap().len(), 2);
        assert_eq!(descriptors[0]["consumed"]["delivery"]["id"], 101);
        assert_eq!(descriptors[1]["outstanding"][0]["reference"], "ticket-201");
        let (fresh_interpreter, fresh_channels) = fixture().await;
        fresh_channels.restore(&descriptors).unwrap();
        assert_eq!(fresh_channels.restore_descriptors(), descriptors);
        fresh_interpreter.stop_live();
        assert!(
            channels
                .restore(&descriptors)
                .unwrap_err()
                .contains("not fresh")
        );
        interpreter.stop_live();
    }

    #[tokio::test]
    async fn received_requests_await_redelivery_and_answered_requests_stay_suppressed() {
        let interpreter = start_on_host_rpyc(Events::off(), None).await;
        let lifecycle = Lifecycle::starting(Events::off());
        let channels = Channels::new(
            vec![(
                ChannelDefinition::new("inbound")
                    .kind(ChannelKind::Request(Direction::Inbound))
                    .bound(2),
                Arc::new(Backend),
            )],
            &interpreter,
            &lifecycle,
            None,
        );
        let mut descriptors = vec![
            json!({"name":"inbound", "kind":"request", "direction":"inbound",
            "unread":[{"item":"unread", "delivery":{"kind":"request", "id":401}},
                      {"item":"answered", "delivery":{"kind":"request", "id":402}}],
            "received":[{"request":400,"item":"received","reference":"row-received"}]}),
        ];
        let facts = serde_json::from_value::<Vec<super::super::ReconciliationFact>>(
            json!([{"source":"owner", "kind":"request_answered",
            "channel":"inbound", "request_id":"402", "answer":"done"}]),
        )
        .unwrap();
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        channels.restore(&descriptors).unwrap();
        let channel = channels.handle("inbound").unwrap();
        assert!(channels.snapshot()[0].received.is_empty());
        assert_eq!(channels.snapshot()[0].awaiting_redelivery.len(), 2);
        within(channels.declare(&interpreter, Duration::from_secs(10)))
            .await
            .unwrap();
        // Neither saved receipt invents a live request before its payload arrives.
        for (item, id, body) in [
            ("unread", 401, "question"),
            ("received", 400, "backend body"),
        ] {
            assert_eq!(
                within(channel.deliver(Inbound::request(item, "backend", json!(body))))
                    .await
                    .unwrap(),
                Delivered::Queued {
                    delivery: DeliveryId::Request(AgentRequestId::new(id))
                }
            );
            assert_eq!(
                within(channel.deliver(Inbound::request(item, "backend", json!("repeat ignored"))))
                    .await
                    .unwrap(),
                Delivered::Repeat {
                    delivery: DeliveryId::Request(AgentRequestId::new(id)),
                    position: Position::Unread
                }
            );
        }
        assert!(matches!(
            within(channel.deliver(Inbound::request("new", "backend", json!("question")))).await,
            Err(DeliverError::Full)
        ));
        assert_eq!(
            within(channel.deliver(Inbound::request(
                "answered",
                "backend",
                json!("not reposted")
            )))
            .await
            .unwrap(),
            Delivered::Repeat {
                delivery: DeliveryId::Request(AgentRequestId::new(402)),
                position: Position::Settled
            }
        );
        within(interpreter.open(PRIMARY)).await.unwrap();
        assert_eq!(run(&interpreter, "ch = runtime.channels['inbound']; print(ch.pending()); one = await ch.receive(); two = await ch.receive(); print(one.id, one.body, two.id, two.body)").await,
            ok("2\n401 question 400 backend body\n"));
        interpreter.stop_live();
    }

    #[tokio::test]
    async fn unresolved_builtin_question_seed_is_refused_unless_reconciled() {
        let interpreter = start_on_host_rpyc(Events::off(), None).await;
        let lifecycle = Lifecycle::starting(Events::off());
        let channels = Channels::new(
            vec![(
                ChannelDefinition::new(super::super::QUESTION_CHANNEL)
                    .kind(ChannelKind::Request(Direction::Outbound)),
                Arc::new(Backend),
            )],
            &interpreter,
            &lifecycle,
            None,
        );
        let mut descriptors = vec![
            json!({"name":"__questions", "kind":"request", "direction":"outbound",
            "outstanding":[{"request":403,"item":404,"agent":"old-root","state":"waiting"}]}),
        ];
        assert!(
            channels
                .restore(&descriptors)
                .unwrap_err()
                .contains("original question contracts")
        );
        assert!(channels.snapshot()[0].outstanding.is_empty());
        let facts = serde_json::from_value::<Vec<super::super::ReconciliationFact>>(json!([
            {"source":"owner", "kind":"request_answered", "channel":"__questions", "request_id":"403", "answer":"yes"}
        ])).unwrap();
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        channels.restore(&descriptors).unwrap();
        assert!(channels.snapshot()[0].outstanding.is_empty());
        interpreter.stop_live();
    }

    #[tokio::test]
    async fn newer_unknown_items_are_suppressed_even_without_saved_channel_positions() {
        let definitions = || {
            vec![
                (
                    ChannelDefinition::new("inbox"),
                    Arc::new(Backend) as Arc<dyn ChannelBackend>,
                ),
                (
                    ChannelDefinition::new("requests")
                        .kind(ChannelKind::Request(Direction::Outbound)),
                    Arc::new(Backend),
                ),
                (
                    ChannelDefinition::new("saved_inbound")
                        .kind(ChannelKind::Request(Direction::Inbound)),
                    Arc::new(Backend),
                ),
                (ChannelDefinition::new("fresh_messages"), Arc::new(Backend)),
                (
                    ChannelDefinition::new("fresh_requests")
                        .kind(ChannelKind::Request(Direction::Inbound)),
                    Arc::new(Backend),
                ),
            ]
        };
        let mut descriptors = seeds();
        descriptors.push(json!({"name":"saved_inbound", "kind":"request", "direction":"inbound"}));
        let facts = serde_json::from_value::<Vec<super::super::ReconciliationFact>>(json!([
            {"source":"owner", "kind":"message_consumed", "channel":"inbox", "item_id":"newer-message"},
            {"source":"owner", "kind":"request_answered", "channel":"saved_inbound", "request_id":"newer-request", "answer":"done"},
            {"source":"owner", "kind":"message_consumed", "channel":"fresh_messages", "item_id":"fresh-message"},
            {"source":"owner", "kind":"request_answered", "channel":"fresh_requests", "request_id":"fresh-request", "answer":"done"},
            {"source":"owner", "kind":"request_answered", "channel":"requests", "request_id":"201", "answer":"yes"}
        ])).unwrap();
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        let once = descriptors.clone();
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        assert_eq!(descriptors, once, "facts must be idempotent");
        let interpreter = start_on_host_rpyc(Events::off(), None).await;
        let lifecycle = Lifecycle::starting(Events::off());
        let channels = Channels::new(definitions(), &interpreter, &lifecycle, None);
        channels.restore(&descriptors).unwrap();
        let inbox = &channels.snapshot()[0];
        assert_eq!(
            inbox
                .consumed
                .as_ref()
                .unwrap()
                .delivery
                .message()
                .unwrap()
                .get(),
            101
        );
        assert_eq!(
            inbox
                .acknowledged
                .as_ref()
                .unwrap()
                .delivery
                .message()
                .unwrap()
                .get(),
            100
        );
        assert_eq!(
            inbox.unacknowledged.len(),
            1,
            "suppression is not a fabricated consumption receipt"
        );
        assert!(inbox.unread.is_empty());
        assert_eq!(inbox.awaiting_redelivery.len(), 2);
        let portable = channels.restore_descriptors();
        let high = portable
            .iter()
            .flat_map(|s| s["reconciled"].as_array().unwrap())
            .map(|i| i["delivery"]["id"].as_u64().unwrap())
            .max()
            .unwrap();
        assert!(high > 202);
        within(channels.declare(&interpreter, Duration::from_secs(10)))
            .await
            .unwrap();
        within(interpreter.open(PRIMARY)).await.unwrap();
        assert_eq!(run(&interpreter, "print([runtime.channels[n].pending() for n in ['inbox','saved_inbound','fresh_messages','fresh_requests']])").await,
            ok("[0, 0, 0, 0]\n"));
        for (name, item, request) in [
            ("inbox", "newer-message", false),
            ("saved_inbound", "newer-request", true),
            ("fresh_messages", "fresh-message", false),
            ("fresh_requests", "fresh-request", true),
        ] {
            let incoming = if request {
                Inbound::request(item, "backend", json!("must not queue"))
            } else {
                Inbound::message(item, "backend", json!("must not queue"))
            };
            let handle = channels.handle(name).unwrap();
            let one = within(handle.deliver(incoming.clone())).await.unwrap();
            assert!(
                matches!(one, Delivered::Repeat { position, .. } if position == if request { Position::Settled } else { Position::Consumed })
            );
            assert_eq!(within(handle.deliver(incoming)).await.unwrap(), one);
        }
        assert_eq!(run(&interpreter, "print([runtime.channels[n].pending() for n in ['inbox','saved_inbound','fresh_messages','fresh_requests']])").await,
            ok("[0, 0, 0, 0]\n"));
        let fresh = within(
            channels
                .handle("fresh_messages")
                .unwrap()
                .deliver(Inbound::message("live", "backend", json!("live"))),
        )
        .await
        .unwrap();
        assert!(fresh.delivery().message().unwrap().get() > high);
        let fresh = within(
            channels
                .handle("fresh_requests")
                .unwrap()
                .deliver(Inbound::request("live", "backend", json!("live"))),
        )
        .await
        .unwrap();
        assert!(fresh.delivery().request().unwrap().get() > high);
        // A subsequent save/resume retains the newer facts, not only the original checkpoint's IDs.
        let next_interpreter = start_on_host_rpyc(Events::off(), None).await;
        let next_lifecycle = Lifecycle::starting(Events::off());
        let next = Channels::new(definitions(), &next_interpreter, &next_lifecycle, None);
        next.restore(&portable).unwrap();
        assert_eq!(next.restore_descriptors(), portable);
        assert!(matches!(
            within(
                next.handle("fresh_requests")
                    .unwrap()
                    .deliver(Inbound::request(
                        "fresh-request",
                        "backend",
                        json!("not reposted")
                    ))
            )
            .await
            .unwrap(),
            Delivered::Repeat {
                position: Position::Settled,
                ..
            }
        ));
        interpreter.stop_live();
        next_interpreter.stop_live();
    }

    fn consumed_fact(channel: &str, item: impl Into<String>) -> super::super::ReconciliationFact {
        super::super::ReconciliationFact::new(
            "owner",
            super::super::ReconciledFact::MessageConsumed {
                channel: channel.into(),
                item_id: item.into(),
            },
        )
    }

    fn answered_fact(channel: &str, request: &str) -> super::super::ReconciliationFact {
        super::super::ReconciliationFact::new(
            "owner",
            super::super::ReconciledFact::RequestAnswered {
                channel: channel.into(),
                request_id: request.into(),
                answer: None,
            },
        )
    }

    #[test]
    fn hundred_thousand_acknowledged_receipts_reconcile_repeated_facts_without_rescanning() {
        const N: u64 = 100_000;
        let receipt = |id| item(&format!("receipt-{id}"), id);
        let mut descriptors = vec![json!({
            "name":"inbox", "kind":"plain",
            "unread": (1..=N).map(receipt).collect::<Vec<_>>(),
            "acknowledged_items": (N + 1..=2 * N).map(receipt).collect::<Vec<_>>(),
        })];
        let mut facts = Vec::new();
        for id in N + 1..=2 * N {
            facts.push(consumed_fact("inbox", format!("receipt-{id}")));
            facts.push(consumed_fact("inbox", format!("receipt-{id}")));
        }
        // Reverse order exercises first-gap maintenance and avoids hiding a
        // repeated vector scan behind removal of its first element.
        for id in (1..=N).rev() {
            facts.push(consumed_fact("inbox", format!("receipt-{id}")));
        }
        facts.push(consumed_fact("inbox", "newer"));
        facts.push(consumed_fact("inbox", "newer"));
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        let seed = &descriptors[0];
        assert!(seed["unread"].as_array().unwrap().is_empty());
        let unacknowledged = seed["unacknowledged"].as_array().unwrap();
        assert_eq!(unacknowledged.len(), N as usize);
        for (offset, record) in unacknowledged.iter().enumerate() {
            assert_eq!(record["delivery"]["id"], N - offset as u64);
        }
        let acknowledged = seed["acknowledged_items"].as_array().unwrap();
        assert_eq!(acknowledged.len(), N as usize);
        for (offset, record) in acknowledged.iter().enumerate() {
            assert_eq!(record["delivery"]["id"], N + 1 + offset as u64);
        }
        // Reconciliation preserves its conservative fact-by-fact prefix rule:
        // consuming the last gap advances to that receipt, not to a later one.
        assert_eq!(seed["consumed"]["delivery"]["id"], 1);
        assert_eq!(seed["reconciled"].as_array().unwrap().len(), 1);
        assert_eq!(seed["reconciled"][0]["delivery"]["id"], 2 * N + 1);
        let once = descriptors.clone();
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        assert_eq!(descriptors, once, "repeated inherited facts are idempotent");
    }

    #[tokio::test]
    async fn hundred_thousand_reconciled_request_receipts_snapshot_without_rescanning() {
        const N: u64 = 100_000;
        let interpreter = start_on_host_rpyc(Events::off(), None).await;
        let channels = Channels::new(
            vec![(
                ChannelDefinition::new("inbound").kind(ChannelKind::Request(Direction::Inbound)),
                Arc::new(Backend),
            )],
            &interpreter,
            &Lifecycle::starting(Events::off()),
            None,
        );
        let reconciled: Vec<_> = (1..=N)
            .map(|id| {
                json!({
                    "item": format!("request-{id}"), "delivery": {"kind":"request", "id":id}
                })
            })
            .collect();
        channels
            .restore(&[json!({
                "name":"inbound", "kind":"request", "direction":"inbound",
                "reconciled":reconciled,
                "settled":[{"item":"ordinary", "request":N + 1}],
            })])
            .unwrap();
        let descriptors = channels.restore_descriptors();
        assert_eq!(
            descriptors[0]["reconciled"].as_array().unwrap().len(),
            N as usize
        );
        assert_eq!(descriptors[0]["settled"].as_array().unwrap().len(), 1);
        assert_eq!(descriptors[0]["settled"][0]["item"], "ordinary");
        for (offset, receipt) in descriptors[0]["reconciled"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            assert_eq!(receipt["delivery"]["id"], offset as u64 + 1);
        }
        interpreter.stop_live();
    }

    #[tokio::test]
    async fn reconciliation_indexes_do_not_hide_malformed_duplicate_records() {
        let (interpreter, channels) = fixture().await;
        for mut descriptors in [
            vec![json!({"name":"inbox", "kind":"plain",
                "acknowledged_items":[item("duplicate",1),item("duplicate",2)]})],
            vec![json!({"name":"inbox", "kind":"plain",
                "unread":[item("duplicate",1),item("duplicate",2)]})],
            vec![
                json!({"name":"inbox", "kind":"plain"}),
                json!({"name":"inbox", "kind":"plain"}),
            ],
        ] {
            let before = descriptors.clone();
            let facts = [
                consumed_fact("inbox", "duplicate"),
                consumed_fact("inbox", "duplicate"),
            ];
            match Channels::reconcile_positions(&mut descriptors, &facts) {
                Ok(()) => assert!(
                    channels.restore(&descriptors).is_err(),
                    "identity indexes must not make malformed duplicates valid"
                ),
                Err(_) => assert_eq!(descriptors, before, "validation is atomic"),
            }
        }
        interpreter.stop_live();
    }

    #[test]
    fn reconciliation_rejects_duplicates_before_answered_facts_can_erase_them() {
        let outstanding = json!({"request":201,"item":104,"agent":"old","state":"waiting"});
        let released = json!({"request":201,"item":104,"agent":"old","outcome":"accepted",
            "disposition":"released_unobserved"});
        for mut descriptors in [
            vec![
                json!({"name":"requests","kind":"request","direction":"outbound",
                "outstanding":[outstanding,outstanding]}),
            ],
            vec![
                json!({"name":"requests","kind":"request","direction":"outbound",
                "outstanding":[outstanding],"released_results":[released]}),
            ],
            vec![
                json!({"name":"requests","kind":"request","direction":"outbound",
                "outstanding":[outstanding]}),
                json!({"name":"other","kind":"request","direction":"outbound",
                    "outstanding":[outstanding]}),
            ],
        ] {
            let before = descriptors.clone();
            assert!(
                Channels::reconcile_positions(
                    &mut descriptors,
                    &[
                        answered_fact("requests", "201"),
                        answered_fact("other", "201"),
                    ]
                )
                .is_err()
            );
            assert_eq!(descriptors, before);
        }
        // Prefix aliases are not duplicate primary records. An explicit sparse
        // acknowledgement remains authoritative over its consumed-prefix alias.
        let mut descriptors = vec![json!({"name":"inbox","kind":"plain",
            "consumed":item("sparse",2), "acknowledged":item("prefix",1),
            "acknowledged_items":[item("sparse",2)]})];
        Channels::reconcile_positions(&mut descriptors, &[consumed_fact("inbox", "sparse")])
            .unwrap();
        assert_eq!(
            descriptors[0]["acknowledged_items"],
            json!([item("sparse", 2)])
        );
        assert!(
            descriptors[0]["unacknowledged"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(descriptors[0]["reconciled"].as_array().unwrap().is_empty());
    }

    #[test]
    fn reconciliation_index_errors_leave_descriptors_unchanged() {
        for (mut descriptors, facts) in [
            (
                vec![
                    json!({"name":"incoming", "kind":"request", "direction":"inbound",
                "unread":[{"item":"a", "delivery":{"kind":"request", "id":1}}]}),
                ],
                vec![consumed_fact("incoming", "a")],
            ),
            (
                vec![json!({"name":"inbox", "kind":"plain",
                "acknowledged_items":[item("last",i64::MAX as u64)]})],
                vec![consumed_fact("inbox", "new")],
            ),
        ] {
            let before = descriptors.clone();
            assert!(Channels::reconcile_positions(&mut descriptors, &facts).is_err());
            assert_eq!(descriptors, before);
        }
    }

    #[test]
    fn reconciliation_indexes_preserve_alias_order_prefixes_released_results_and_ids() {
        let request = |name: &str, id| {
            json!({
                "item":name, "delivery":{"kind":"request", "id":id}, "reference":null
            })
        };
        let released = json!([{"request":33, "item":43, "agent":"old-root",
            "outcome":"accepted", "reference":"result", "disposition":"released_unobserved"}]);
        let mut descriptors = vec![
            json!({"name":"inbox", "kind":"plain", "consumed":item("prefix-only",1),
                "unread":[item("four",4),item("two",2),item("six",6)],
                "acknowledged_items":[item("eight",8)]}),
            json!({"name":"incoming", "kind":"request", "direction":"inbound",
                "unread":[request("alias",20),request("23",21),request("stay",22)],
                "received":[{"request":23,"item":"20"},{"request":24,"item":"stay-received"}],
                "settled":[{"request":25,"item":"settled"}]}),
            json!({"name":"outgoing", "kind":"request", "direction":"outbound",
                "released_results":released,
                "outstanding":[
                    {"request":30,"item":40,"agent":"old","state":"waiting"},
                    {"request":31,"item":41,"agent":"old","state":"waiting"},
                    {"request":32,"item":42,"agent":"old","state":"waiting"}]}),
        ];
        let facts = vec![
            consumed_fact("inbox", "four"),
            consumed_fact("inbox", "two"),
            consumed_fact("inbox", "four"),
            consumed_fact("inbox", "unknown"),
            consumed_fact("inbox", "six"),
            consumed_fact("inbox", "prefix-only"),
            answered_fact("incoming", "20"),
            answered_fact("incoming", "23"),
            answered_fact("incoming", "alias"),
            answered_fact("incoming", "022"),
            answered_fact("incoming", "022"),
            answered_fact("outgoing", "31"),
            answered_fact("outgoing", "33"),
            answered_fact("outgoing", "33"),
            answered_fact("missing", "999"),
        ];
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        assert_eq!(descriptors[0]["consumed"]["item"], "six");
        assert_eq!(
            descriptors[0]["acknowledged_items"],
            json!([item("eight", 8)])
        );
        assert_eq!(descriptors[0]["reconciled"][0]["delivery"]["id"], 1000);
        assert_eq!(descriptors[0]["reconciled"].as_array().unwrap().len(), 1);
        assert!(
            descriptors[0]["unacknowledged"]
                .as_array()
                .unwrap()
                .contains(&item("prefix-only", 1)),
            "advancing a legacy prefix preserves its actual receipt instead of inventing a tombstone"
        );
        assert_eq!(
            descriptors[1]["settled"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["request"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![25, 23, 20, 21]
        );
        assert_eq!(descriptors[1]["received"][0]["request"], 24);
        assert_eq!(descriptors[1]["unread"], json!([request("stay", 22)]));
        assert_eq!(descriptors[1]["reconciled"][0]["delivery"]["id"], 1001);
        assert_eq!(
            descriptors[2]["outstanding"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["request"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![30, 32]
        );
        assert_eq!(descriptors[2]["released_results"], released);
        assert_eq!(descriptors[2]["reconciled"].as_array().unwrap().len(), 1);
        assert_eq!(descriptors[2]["reconciled"][0]["delivery"]["id"], 1002);
        assert_eq!(descriptors[3]["name"], "missing");
        assert_eq!(descriptors[3]["reconciled"][0]["delivery"]["id"], 1003);
        let once = descriptors.clone();
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        assert_eq!(descriptors, once);
    }

    #[test]
    fn reconciliation_suppresses_consumed_items_and_answered_requests() {
        let mut descriptors = seeds();
        let facts = serde_json::from_value::<Vec<super::super::ReconciliationFact>>(json!([
            {"source":"owner database", "kind":"message_consumed", "channel":"inbox", "item_id":"a"},
            {"source":"owner database", "kind":"request_answered", "channel":"requests", "request_id":"201", "answer":"yes"}
        ])).unwrap();
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        assert_eq!(descriptors[0]["unread"].as_array().unwrap().len(), 1);
        assert_eq!(descriptors[0]["unread"][0]["item"], "b");
        assert_eq!(descriptors[0]["consumed"]["item"], "a");
        assert_eq!(descriptors[1]["outstanding"].as_array().unwrap().len(), 1);
        assert_eq!(descriptors[1]["outstanding"][0]["request"], 202);
    }

    // The Python value can be fetched before its channel.ended notice reaches the reader.
    // Drive those two wire notices explicitly rather than relying on scheduler timing.
    #[tokio::test]
    async fn restored_result_lifecycle_observation_orders_and_authority() {
        for observe_first in [true, false] {
            let (interpreter, channels) = fixture().await;
            channels.restore(&[lifecycle_outgoing_seed()]).unwrap();
            let table = &channels.0;
            table.attached("holder", "requests");
            let observe = |agent: &str, id| {
                table.line(json!({
                    "t":"channel.observed", "channel":"requests", "agent":agent, "request":id
                }))
            };
            observe("holder", 999);
            observe("intruder", 201);
            observe("old-root", 201);
            table.with(|state| {
                let chan = state.find("requests").unwrap();
                assert_eq!(chan.restored_results.len(), 1);
                assert_eq!(
                    chan.restored_results[&201].observation,
                    RestoredObservation::Awaiting
                );
            });
            if observe_first {
                observe("holder", 201);
                observe("holder", 201);
                table.with(|state| {
                    assert_eq!(
                        state.find("requests").unwrap().restored_results[&201].observation,
                        RestoredObservation::ObservedEarly,
                    )
                });
                assert!(
                    !channels.cut_blockers().is_empty(),
                    "early observation cannot settle a request"
                );
            }
            table.outbound_ended("holder", "requests", 201, &json!({"outcome":"accepted"}));
            if !observe_first {
                observe("intruder", 201);
                observe("old-root", 201);
                assert_eq!(channels.counts_of("holder")["requests"].restored, vec![201]);
                assert!(
                    channels
                        .cut_blockers()
                        .iter()
                        .any(|b| b.contains("unobserved result"))
                );
            }
            observe("holder", 201);
            observe("holder", 201);
            table.outbound_ended("holder", "requests", 201, &json!({"outcome":"accepted"}));
            assert!(channels.cut_blockers().is_empty());
            table.with(|state| {
                let chan = state.find("requests").unwrap();
                assert_eq!(
                    chan.restored_results[&201].observation,
                    RestoredObservation::Observed
                );
                let (delivered, unread) = &chan.question_changes["holder"];
                assert_eq!(*delivered, 1, "duplicate terminal notices are not arrivals");
                assert!(unread.is_empty());
                assert!(chan.released_results.is_empty());
            });
            interpreter.stop_live();
        }
    }

    fn lifecycle_outgoing_seed() -> Value {
        json!({"name":"requests", "kind":"request", "direction":"outbound", "outstanding":[{
            "request":201, "item":104, "agent":"old-root", "state":"waiting", "reference":"ticket-201"
        }]})
    }

    #[derive(Default)]
    struct LifecycleWithdrawal {
        entered: tokio::sync::Notify,
        acknowledge: tokio::sync::Notify,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl ChannelBackend for LifecycleWithdrawal {
        fn send(&self, _: Outbound) -> BackendFuture<'_, SendAnswer> {
            panic!("restored work must not be sent again")
        }
        fn consumed(&self, _: Consumed) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn settled(&self, _: Settled) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn withdrawn(
            &self,
            withdrawal: Withdrawal,
        ) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
            assert_eq!(withdrawal.request, AgentRequestId::new(201));
            assert_eq!(withdrawal.end, WithdrawEnd::Released);
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entered.notify_one();
            Box::pin(async {
                self.acknowledge.notified().await;
                Ok(WithdrawAnswer::Withdrawn)
            })
        }
        fn resolve_send(&self, _: Query) -> BackendFuture<'_, SendAnswer> {
            panic!("no automatic resolution")
        }
        fn resolve_withdrawal(&self, _: Query) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
            panic!("no automatic resolution")
        }
        fn positions(&self, _: Positions) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn restored_result_lifecycle_detach_retains_withdrawal_debt_and_rejects_late_notices() {
        for handoff_before_detach in [false, true] {
            let interpreter = start_on_host_rpyc(Events::off(), None).await;
            let backend = Arc::new(LifecycleWithdrawal::default());
            let lifecycle = Lifecycle::starting(Events::off());
            let channels = Channels::new(
                vec![(
                    ChannelDefinition::new("requests")
                        .kind(ChannelKind::Request(Direction::Outbound)),
                    backend.clone(),
                )],
                &interpreter,
                &lifecycle,
                None,
            );
            channels.restore(&[lifecycle_outgoing_seed()]).unwrap();
            channels.0.attached("holder", "requests");
            if handoff_before_detach {
                channels.0.attached("replacement", "requests");
            } else {
                channels.0.detached("holder", "requests");
            }
            within(backend.entered.notified()).await;
            let descriptor = channels.restore_descriptors().remove(0);
            assert_eq!(
                descriptor["released_results"],
                json!([{
                    "request":201, "item":104, "agent":"holder", "outcome":"released",
                    "reference":"ticket-201", "disposition":"released_unobserved"
                }])
            );
            assert!(descriptor["outstanding"].as_array().unwrap().is_empty());
            assert!(
                channels
                    .cut_blockers()
                    .iter()
                    .any(|b| b.contains("open or reserved work")),
                "a durable release does not discharge backend withdrawal debt"
            );
            channels.0.attached("replacement", "requests");
            for agent in ["holder", "replacement"] {
                channels
                    .0
                    .line(json!({"t":"channel.observed", "channel":"requests",
                "agent":agent, "request":201}));
                channels
                    .0
                    .outbound_ended(agent, "requests", 201, &json!({"outcome":"accepted"}));
            }
            channels.0.detached("holder", "requests");
            channels.0.attached("holder", "requests"); // stale ownership cannot revive disposed work
            channels.0.with(|state| {
                let chan = state.find("requests").unwrap();
                assert_eq!(chan.holder.as_deref(), Some("replacement"));
                assert_eq!(
                    chan.restored_results[&201].observation,
                    RestoredObservation::Released
                );
                assert!(
                    chan.question_changes
                        .values()
                        .all(|(_, unread)| unread.is_empty())
                );
                assert_eq!(chan.withdrawing, 1);
            });
            assert_eq!(
                channels.restore_descriptors()[0]["released_results"],
                descriptor["released_results"]
            );
            backend.acknowledge.notify_one();
            within(channels.drained()).await;
            assert!(channels.cut_blockers().is_empty());
            assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            interpreter.stop_live();
        }
    }

    fn lifecycle_root_spec() -> crate::harness::ConstructSpec {
        use crate::harness::{Argument, ConstructSpec, Facility};
        ConstructSpec::new("lifecycle_holder:Holder", "mock").arg(
            "facilities",
            Argument::Facilities(
                [
                    ("requests".into(), Facility::channel("requests")),
                    ("inbox".into(), Facility::channel("inbox")),
                ]
                .into(),
            ),
        )
    }

    fn lifecycle_owner_package() -> crate::harness::Package {
        use crate::harness::{Designation, Manifest, Package};
        Package::new(
            Manifest {
                version: 1,
                identity: "lifecycle-owner-seed".into(),
                sequence: 0,
                designation: Designation::default(),
                files: vec![],
                unsupported: vec![],
                quiesced: vec![],
                mount_captures: Vec::new(),
                uncontrolled: vec![],
                dispositions: vec![],
                uncertainty: vec![],
                obligations: json!({"channels":["requests"], "positions":[lifecycle_outgoing_seed()]}),
            },
            [(
                "old-root".into(),
                serde_json::from_value(json!({
                    "format":"outrig.conversation", "version":1, "turns":[],
                    "agent":{"id":"old-root", "depth":1, "parent":"owner", "model":"mock"}
                }))
                .unwrap(),
            )]
            .into(),
            Default::default(),
        )
    }

    async fn lifecycle_assert_empty_root(
        session: &crate::harness::Session,
        root: &crate::harness::RootHandle,
    ) {
        let mut execution = session
            .interpreter()
            .for_agent(root.agent().unwrap())
            .submit(
                r#"
assert '201' not in runtime.continuation.restored
channel = runtime.channels['requests']
assert channel.pending() == 0
assert not channel._question_unread
assert not channel._restored_handles
assert not channel._open
"#,
            )
            .unwrap();
        assert_eq!(within(execution.outcome()).await, ok(""));
        assert!(channel_snapshot(session, "requests").outstanding.is_empty());
    }

    #[tokio::test]
    async fn restored_result_lifecycle_root_release_survives_save_sleep_and_storage_resume() {
        use crate::harness::{
            ApplicationSpec, CutStatus, DEFAULT_DRAIN, Reconciliation, SleepPreparation, Storage,
        };
        for settled_before_release in [false, true] {
            let expected_end = if settled_before_release {
                RequestEnd::Accepted
            } else {
                RequestEnd::Released
            };
            let workspace = tempfile::tempdir().unwrap();
            let app = tempfile::tempdir().unwrap();
            std::fs::write(
                app.path().join("lifecycle_holder.py"),
                r#"
import outrig
class Holder(outrig.Agent):
    "Hold external channels without reading restored replies."
    def __init__(self, facilities=None):
        super().__init__(facilities=facilities)
"#,
            )
            .unwrap();
            let application = ApplicationSpec::directory(app.path()).imports(["lifecycle_holder"]);
            // Text only: the mock cannot observe a restored result on our behalf.
            let (addr, _model_requests) =
                crate::agent::mock_http::start(vec![crate::agent::mock_http::text_reply("Ready.")])
                    .await;
            let storage = Arc::new(CountedStorage::default());
            let builder = |id: &str| {
                session_builder(addr, id, workspace.path(), storage.clone())
                    .no_primary()
                    .application(application.clone())
            };
            let session = within(
                builder("lifecycle-root-a")
                    .resume(lifecycle_owner_package(), Reconciliation::default())
                    .start_on_host(),
            )
            .await
            .unwrap();
            let root = within(session.construct(lifecycle_root_spec()))
                .await
                .unwrap();
            within(root.ready()).await.unwrap();
            let original_agent = root.agent().unwrap().to_string();
            if settled_before_release {
                within(session.channel("requests").unwrap().settle(
                    AgentRequestId::new(201),
                    Settle::Reply(json!("unread accepted reply")),
                ))
                .await
                .unwrap();
                // Membership is intentionally nonobserving; the mock never executes Python.
                let mut execution = session
                    .interpreter()
                    .for_agent(&original_agent)
                    .submit("assert '201' in runtime.continuation.restored")
                    .unwrap();
                assert_eq!(within(execution.outcome()).await, ok(""));
            }
            let captured = within(session.save(capture_options())).await;
            if settled_before_release {
                assert_eq!(captured.status, CutStatus::Refused, "{captured:?}");
                assert!(
                    captured
                        .blockers
                        .iter()
                        .any(|b| b.contains("unobserved result"))
                );
            } else {
                // A stable external obligation is now portable at a save, without ending it.
                assert_eq!(captured.status, CutStatus::Staged, "{captured:?}");
                assert_eq!(
                    Channels(Arc::clone(&session.channel("requests").unwrap().table))
                        .snapshot()
                        .iter()
                        .find(|chan| chan.name == "requests")
                        .unwrap()
                        .outstanding
                        .len(),
                    1
                );
            }
            assert_eq!(
                storage.stages.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(!settled_before_release)
            );
            within(root.release()).await;
            let channel = session.channel("requests").unwrap();
            within(Channels(Arc::clone(&channel.table)).drained()).await;
            // Disposing a result does not permit an empty-history checkpoint after releasing
            // the last required root. This refusal is remedied by constructing a replacement.
            let without_root = within(session.save(capture_options())).await;
            assert_eq!(without_root.status, CutStatus::Refused, "{without_root:?}");
            assert!(
                without_root
                    .blockers
                    .iter()
                    .any(|b| b.contains("required resumed root"))
            );
            assert!(!without_root.staged);
            assert!(matches!(
                within(session.prepare_sleep(capture_options())).await,
                SleepPreparation::NotStaged { .. }
            ));
            let replacement = within(session.construct(lifecycle_root_spec()))
                .await
                .unwrap();
            within(replacement.ready()).await.unwrap();
            assert_ne!(replacement.agent(), Some(original_agent.as_str()));
            lifecycle_assert_empty_root(&session, &replacement).await;
            let saved = saved_checkpoint(&session).await;
            let package = storage
                .read(&format!("{}-{}", saved.session, saved.sequence))
                .await
                .unwrap()
                .unwrap();
            let position = package.manifest().obligations["positions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == "requests")
                .unwrap();
            let disposition = json!([{
                "request":201, "item":104, "agent":original_agent, "outcome":expected_end,
                "reference":"ticket-201", "disposition":"released_unobserved"
            }]);
            assert_eq!(position["released_results"], disposition);
            assert!(position["outstanding"].as_array().unwrap().is_empty());
            let sleep = within(session.prepare_sleep(capture_options())).await;
            let checkpoint = match sleep {
                SleepPreparation::Committed { checkpoint, .. } => checkpoint,
                SleepPreparation::NotStaged { cut } | SleepPreparation::Paused { cut, .. } => {
                    panic!("released unobserved reply must not permanently block sleep: {cut:?}")
                }
            };
            within(session.shutdown(DEFAULT_DRAIN)).await;
            // Actual Storage lookup and SessionBuilder restore, not map-only serialization.
            let resumed = within(
                builder("lifecycle-root-b")
                    .resume(checkpoint, Reconciliation::default())
                    .start_on_host(),
            )
            .await
            .unwrap();
            let root = within(resumed.construct(lifecycle_root_spec()))
                .await
                .unwrap();
            within(root.ready()).await.unwrap();
            lifecycle_assert_empty_root(&resumed, &root).await;
            assert_eq!(
                within(resumed.channel("requests").unwrap().settle(
                    AgentRequestId::new(201),
                    Settle::Reply(json!("must not replay"))
                ))
                .await,
                Err(SettleError::Ended(expected_end))
            );
            let before_delivery = root.status().seq;
            let delivery = within(resumed.channel("inbox").unwrap().deliver(Inbound::message(
                "after-release-resume",
                "backend",
                json!("new"),
            )))
            .await
            .unwrap()
            .delivery();
            assert!(
                delivery.message().unwrap().get() > 201,
                "released identities stay reserved"
            );
            within(root.next_stop(before_delivery)).await;
            let second = saved_checkpoint(&resumed).await;
            let second_package = storage
                .read(&format!("{}-{}", second.session, second.sequence))
                .await
                .unwrap()
                .unwrap();
            let position = second_package.manifest().obligations["positions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == "requests")
                .unwrap();
            assert_eq!(
                position["released_results"], disposition,
                "next checkpoint retains the disposition"
            );
            within(resumed.shutdown(DEFAULT_DRAIN)).await;
        }
    }
    #[tokio::test]
    async fn advancing_a_legacy_consumed_prefix_keeps_its_original_receipt() {
        let mut descriptors = vec![json!({"name":"inbox","kind":"plain",
            "consumed":item("prior",1),"unread":[item("new",2)]})];
        let facts = ["new", "prior", "new", "prior"].map(|name| {
            crate::harness::ReconciliationFact::new(
                "owner",
                crate::harness::ReconciledFact::MessageConsumed {
                    channel: "inbox".into(),
                    item_id: name.into(),
                },
            )
        });
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        assert_eq!(descriptors[0]["consumed"]["item"], "new");
        assert_eq!(descriptors[0]["consumed"]["delivery"]["id"], 2);
        assert!(
            descriptors[0]["reconciled"].as_array().unwrap().is_empty(),
            "no invented identity for a known receipt"
        );
        assert_eq!(
            descriptors[0]["unacknowledged"],
            json!([item("prior", 1), item("new", 2)])
        );
        let once = descriptors.clone();
        Channels::reconcile_positions(&mut descriptors, &facts).unwrap();
        assert_eq!(descriptors, once);
        let (interpreter, channels) = fixture().await;
        channels.restore(&descriptors).unwrap();
        let channel = channels.handle("inbox").unwrap();
        let repeated =
            within(channel.deliver(Inbound::message("prior", "backend", json!("not queued"))))
                .await
                .unwrap();
        assert_eq!(
            repeated,
            Delivered::Repeat {
                delivery: DeliveryId::Message(MessageId::new(1)),
                position: Position::Consumed
            }
        );
        assert_eq!(channels.snapshot()[0].unacknowledged.len(), 2);
        interpreter.stop_live();
    }

    #[test]
    fn reconciliation_cannot_hide_an_inconsistent_legacy_prefix_identity() {
        let mut descriptors = vec![json!({"name":"inbox","kind":"plain",
            "consumed":item("prior",1),"acknowledged_items":[item("prior",9)],
            "unread":[item("new",2)]})];
        let original = descriptors.clone();
        let facts = [crate::harness::ReconciliationFact::new(
            "owner",
            crate::harness::ReconciledFact::MessageConsumed {
                channel: "inbox".into(),
                item_id: "new".into(),
            },
        )];
        assert!(
            Channels::reconcile_positions(&mut descriptors, &facts)
                .unwrap_err()
                .contains("prefix receipt identity")
        );
        assert_eq!(descriptors, original);
    }
    /// A real Python terminal can be delayed after its work leaves _open. Release must
    /// flush that terminal before detachment, not let the host synthesize Released.
    #[tokio::test]
    async fn restored_result_lifecycle_release_flushes_accepted_terminal_before_detach() {
        use std::sync::atomic::Ordering;
        for boundary in ["removed", "published"] {
            let interpreter = start_on_host_rpyc(Events::off(), None).await;
            let lifecycle = Lifecycle::starting(Events::off());
            let backend = Arc::new(LifecycleWithdrawal::default());
            let channels = Channels::new(
                vec![(
                    ChannelDefinition::new("requests")
                        .kind(ChannelKind::Request(Direction::Outbound)),
                    backend.clone(),
                )],
                &interpreter,
                &lifecycle,
                None,
            );
            channels.restore(&[lifecycle_outgoing_seed()]).unwrap();
            within(channels.declare(&interpreter, Duration::from_secs(10)))
                .await
                .unwrap();
            // No primary: the trusted publisher survives the holder kernel's loop ending.
            // Its gates are module-owned, accessible from the replacement kernel.
            let application = tempfile::tempdir().unwrap();
            std::fs::write(
                application.path().join("terminal_release_gate.py"),
                r#"
import __main__ as engine
import threading

entered = threading.Event()
resume = threading.Event()
finished = threading.Event()
errors = []
worker = work = None

def arm(endpoint, boundary):
    global worker, work
    work = endpoint._restored_handles['201']._work
    base = engine._RequestChannel if boundary == 'removed' else engine._Outbound
    original = base.settled
    def paused(channel, ending):
        original(channel, ending)
        if ending is work:
            assert work.id not in endpoint._open
            assert work.reason is None and work.notice['outcome'] == 'accepted'
            if boundary == 'published':
                assert str(work.id) in work.sender.runtime.continuation.restored
                assert work.id in endpoint._question_unread
            entered.set()
            assert resume.wait(20), 'host never released the terminal publication gate'
    base.settled = paused
    def publish():
        try:
            assert work.end(None, value={'answer': 'accepted'})
        except BaseException as error:
            errors.append(repr(error))
        finally:
            base.settled = original
            finished.set()
    worker = threading.Thread(target=publish, name='accepted-terminal-publisher', daemon=True)
    worker.start()


def finish():
    resume.set()
    assert finished.wait(10), 'publisher did not finish after release'
    worker.join(10)
    assert not worker.is_alive()
    assert not errors, errors
    assert work.reason is None and work.value == {'answer': 'accepted'}
    assert work.id not in engine._works
    # A repeated old-holder observation is harmless even after its terminal was flushed.
    engine._notify({'t': 'channel.observed', 'channel': 'requests',
                    'agent': work.sender.agent, 'request': work.id})
"#,
            )
            .unwrap();
            within(interpreter.provision(
                &[application.path().to_str().unwrap().to_string()],
                &["terminal_release_gate".into()],
                Duration::from_secs(10),
                |_| {},
            ))
            .await
            .unwrap();
            within(interpreter.open("holder")).await.unwrap();
            let holder = interpreter.for_agent("holder");
            assert_eq!(
                run(
                    &holder,
                    &format!(
                        r#"
import terminal_release_gate as gate
gate.arm(runtime.channels['requests'], {boundary:?})
assert gate.entered.wait(10), 'publisher did not reach the terminal boundary'
print('publisher gated')
"#
                    )
                )
                .await,
                ok("publisher gated\n")
            );
            channels.0.with(|state| {
                let chan = state.find("requests").unwrap();
                assert!(chan.outgoing.contains_key(&201));
                assert!(!chan.finished.contains_key(&201));
            });
            // This invokes real Kernel.end -> endpoint._drop -> unclaim -> detached
            // on the reader thread, while the accepted publisher remains gated.
            assert!(within(interpreter.end("holder", Duration::from_secs(10))).await);
            let mut state = channels.0.state.subscribe();
            within(state.wait_for(|state| state.find("requests").unwrap().holder.is_none()))
                .await
                .unwrap();
            let expected = json!([{
                "request":201, "item":104, "agent":"holder", "outcome":"accepted",
                "reference":"ticket-201", "disposition":"released_unobserved"
            }]);
            let assert_retired = || {
                channels.0.with(|state| {
                    let chan = state.find("requests").unwrap();
                    assert_eq!(chan.finished[&201].end, RequestEnd::Accepted, "{boundary}");
                    assert!(chan.outgoing.is_empty());
                    assert_eq!(chan.withdrawing, 0, "accepted work must not be withdrawn");
                    assert_eq!(chan.question_changes["holder"].0, 1, "one terminal arrival");
                    assert!(
                        chan.question_changes
                            .values()
                            .all(|(_, unread)| unread.is_empty())
                    );
                });
                assert_eq!(
                    channels.restore_descriptors()[0]["released_results"],
                    expected
                );
                assert!(channels.cut_blockers().is_empty());
                assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
            };
            assert_retired();
            within(interpreter.open("replacement")).await.unwrap();
            let replacement = interpreter.for_agent("replacement");
            assert_eq!(
                run(
                    &replacement,
                    r#"
import terminal_release_gate as gate
channel = runtime.channels['requests']
assert not channel._restored_handles and not channel._open
assert not channel._question_unread
assert '201' not in runtime.continuation.restored
gate.finish()
assert not channel._restored_handles and not channel._question_unread
print('late publisher finished')
"#
                )
                .await,
                ok("late publisher finished\n")
            );
            // The execution result follows the worker's terminal and stale observation on
            // the real interpreter wire, so both have passed the Rust reader by this point.
            assert_retired();
            within(channels.drained()).await;
            interpreter.stop_live();
        }
    }
    struct ReferenceBackend {
        initial: Option<String>,
        ticket: Option<String>,
        gated: bool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        queries: std::sync::atomic::AtomicUsize,
        withdrawals: std::sync::Mutex<Vec<Option<String>>>,
    }

    impl ChannelBackend for ReferenceBackend {
        fn send(&self, _: Outbound) -> BackendFuture<'_, SendAnswer> {
            panic!("recovery never resends")
        }
        fn consumed(&self, _: Consumed) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn settled(&self, _: Settled) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn withdrawn(
            &self,
            withdrawal: Withdrawal,
        ) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
            assert_eq!(withdrawal.request, AgentRequestId::new(201));
            self.withdrawals.lock().unwrap().push(withdrawal.reference);
            Box::pin(async { Ok(WithdrawAnswer::Withdrawn) })
        }
        fn resolve_send(&self, query: Query) -> BackendFuture<'_, SendAnswer> {
            assert_eq!(query.request, Some(AgentRequestId::new(201)));
            assert_eq!(query.reference, self.initial);
            self.queries
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entered.notify_one();
            Box::pin(async move {
                if self.gated {
                    self.release.notified().await;
                }
                SendAnswer::Accepted {
                    reference: self.ticket.clone(),
                }
            })
        }
        fn resolve_withdrawal(&self, _: Query) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
            panic!("not resolving withdrawal")
        }
        fn positions(&self, _: Positions) -> BackendFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn uncertain_reference_package(reference: Option<&str>) -> crate::harness::Package {
        let mut package = serde_json::to_value(lifecycle_owner_package()).unwrap();
        let request = &mut package["manifest"]["obligations"]["positions"][0]["outstanding"][0];
        request["state"] = json!("uncertain_send");
        request["reference"] = json!(reference);
        serde_json::from_value(package).unwrap()
    }

    fn released_reference(package: &crate::harness::Package) -> Value {
        package.manifest().obligations["positions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|position| position["name"] == "requests")
            .unwrap()["released_results"][0]
            .clone()
    }

    #[tokio::test]
    async fn restored_result_reference_survives_waiting_and_accepted_release_checkpoints() {
        use crate::harness::{ApplicationSpec, DEFAULT_DRAIN, Reconciliation, Storage};
        for initial in [None, Some("obsolete-ticket")] {
            for accepted_unread in [false, true] {
                let workspace = tempfile::tempdir().unwrap();
                let app = tempfile::tempdir().unwrap();
                std::fs::write(app.path().join("lifecycle_holder.py"),
                    "import outrig\nclass Holder(outrig.Agent):\n    \"Hold channels without reading restored replies.\"\n    def __init__(self, facilities=None):\n        super().__init__(facilities=facilities)\n").unwrap();
                let application =
                    ApplicationSpec::directory(app.path()).imports(["lifecycle_holder"]);
                let (addr, _requests) =
                    crate::agent::mock_http::start(vec![crate::agent::mock_http::text_reply(
                        "Ready.",
                    )])
                    .await;
                let backend = Arc::new(ReferenceBackend {
                    initial: initial.map(str::to_owned),
                    ticket: Some("resolved-ticket".into()),
                    gated: false,
                    entered: Default::default(),
                    release: Default::default(),
                    queries: Default::default(),
                    withdrawals: Default::default(),
                });
                let storage = Arc::new(CountedStorage::default());
                let build = |id: &str| {
                    session_builder_with_backend(
                        addr,
                        id,
                        workspace.path(),
                        storage.clone(),
                        backend.clone(),
                    )
                    .no_primary()
                    .application(application.clone())
                };
                let session = within(
                    build("reference-a")
                        .resume(
                            uncertain_reference_package(initial),
                            Reconciliation::default(),
                        )
                        .start_on_host(),
                )
                .await
                .unwrap();
                let root = within(session.construct(lifecycle_root_spec()))
                    .await
                    .unwrap();
                within(root.ready()).await.unwrap();
                let mut execution=session.interpreter().for_agent(root.agent().unwrap()).submit(
                    "resolution = await runtime.channels['requests'].resolve(201)\nassert resolution.outcome == 'accepted'\nassert resolution.reference == 'resolved-ticket'").unwrap();
                assert_eq!(within(execution.outcome()).await, ok(""));
                assert_eq!(
                    channel_snapshot(&session, "requests").outstanding[0]
                        .reference
                        .as_deref(),
                    Some("resolved-ticket")
                );
                if accepted_unread {
                    within(session.channel("requests").unwrap().settle(
                        AgentRequestId::new(201),
                        Settle::Reply(json!("unread answer")),
                    ))
                    .await
                    .unwrap();
                    assert!(
                        channel_snapshot(&session, "requests")
                            .outstanding
                            .is_empty(),
                        "terminal removal must not lose the reference"
                    );
                }
                within(root.release()).await;
                let channel = session.channel("requests").unwrap();
                within(Channels(Arc::clone(&channel.table)).drained()).await;
                assert_eq!(
                    *backend.withdrawals.lock().unwrap(),
                    if accepted_unread {
                        vec![]
                    } else {
                        vec![Some("resolved-ticket".into())]
                    }
                );
                let replacement = within(session.construct(lifecycle_root_spec()))
                    .await
                    .unwrap();
                within(replacement.ready()).await.unwrap();
                let checkpoint = saved_checkpoint(&session).await;
                let package = storage
                    .read(&format!("{}-{}", checkpoint.session, checkpoint.sequence))
                    .await
                    .unwrap()
                    .unwrap();
                let disposition = released_reference(&package);
                assert_eq!(disposition["reference"], "resolved-ticket");
                assert_eq!(
                    disposition["outcome"],
                    if accepted_unread {
                        "accepted"
                    } else {
                        "released"
                    }
                );
                within(session.shutdown(DEFAULT_DRAIN)).await;

                let resumed = within(
                    build("reference-b")
                        .resume(checkpoint, Reconciliation::default())
                        .start_on_host(),
                )
                .await
                .unwrap();
                let notice = resumed.resumed().unwrap().notice;
                assert!(notice.contains("resolved-ticket"), "{notice}");
                assert!(!notice.contains("obsolete-ticket"), "{notice}");
                let root = within(resumed.construct(lifecycle_root_spec()))
                    .await
                    .unwrap();
                within(root.ready()).await.unwrap();
                let next = saved_checkpoint(&resumed).await;
                let next_package = storage
                    .read(&format!("{}-{}", next.session, next.sequence))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(released_reference(&next_package), disposition);
                assert_eq!(
                    backend.queries.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "resume does not resolve or resend again"
                );
                within(resumed.shutdown(DEFAULT_DRAIN)).await;
            }
        }
    }

    #[tokio::test]
    async fn restored_result_reference_resolution_after_release_is_retained_before_cut() {
        use crate::python::testing::until;
        for accepted_before_release in [false, true] {
            let interpreter = start_on_host_rpyc(Events::off(), None).await;
            let lifecycle = Lifecycle::starting(Events::off());
            let backend = Arc::new(ReferenceBackend {
                initial: Some("obsolete-ticket".into()),
                ticket: Some("late-ticket".into()),
                gated: true,
                entered: Default::default(),
                release: Default::default(),
                queries: Default::default(),
                withdrawals: Default::default(),
            });
            let channels = Channels::new(
                vec![(
                    ChannelDefinition::new("requests")
                        .kind(ChannelKind::Request(Direction::Outbound)),
                    backend.clone(),
                )],
                &interpreter,
                &lifecycle,
                None,
            );
            let mut seed = lifecycle_outgoing_seed();
            seed["outstanding"][0]["state"] = json!("uncertain_send");
            seed["outstanding"][0]["reference"] = json!("obsolete-ticket");
            channels.restore(&[seed]).unwrap();
            within(channels.declare(&interpreter, Duration::from_secs(2)))
                .await
                .unwrap();
            within(interpreter.open(PRIMARY)).await.unwrap();
            let started = run(
                &interpreter,
                "resolution_task = asyncio.create_task(runtime.channels['requests'].resolve(201))",
            )
            .await;
            assert_eq!(started, ok(""));
            within(backend.entered.notified()).await;
            if accepted_before_release {
                within(
                    channels
                        .handle("requests")
                        .unwrap()
                        .settle(AgentRequestId::new(201), Settle::Reply(json!("unread"))),
                )
                .await
                .unwrap();
            }
            assert!(within(interpreter.end(PRIMARY, Duration::from_secs(2))).await);
            until("released result disposition", || {
                channels.restore_descriptors()[0]["released_results"]
                    .as_array()
                    .is_some_and(|v| !v.is_empty())
            })
            .await;
            assert_eq!(
                channels.restore_descriptors()[0]["released_results"][0]["reference"],
                "obsolete-ticket"
            );
            assert!(
                !channels.cut_blockers().is_empty(),
                "resolution remains an outstanding cut debt"
            );
            backend.release.notify_one();
            within(channels.drained()).await;
            assert!(channels.cut_blockers().is_empty());
            let descriptors = channels.restore_descriptors();
            assert_eq!(
                descriptors[0]["released_results"][0]["reference"],
                "late-ticket"
            );
            assert_eq!(
                descriptors[0]["released_results"][0]["outcome"],
                if accepted_before_release {
                    "accepted"
                } else {
                    "released"
                }
            );
            assert!(descriptors[0]["outstanding"].as_array().unwrap().is_empty());
            assert_eq!(
                *backend.withdrawals.lock().unwrap(),
                if accepted_before_release {
                    vec![]
                } else {
                    vec![Some("obsolete-ticket".into())]
                },
                "withdrawal used what was known then; later recovery metadata must still advance"
            );
            let saved: Vec<Value> =
                serde_json::from_slice(&serde_json::to_vec(&descriptors).unwrap()).unwrap();
            let (next, restored) = fixture().await;
            restored.restore(&saved).unwrap();
            let again = restored.restore_descriptors();
            let requests = again.iter().find(|v| v["name"] == "requests").unwrap();
            assert_eq!(
                requests["released_results"],
                descriptors[0]["released_results"]
            );
            interpreter.stop_live();
            next.stop_live();
        }
    }

    #[tokio::test]
    async fn restored_result_reference_can_be_cleared_without_reviving_the_saved_ticket() {
        let (interpreter, channels) = fixture().await;
        let mut seed = lifecycle_outgoing_seed();
        seed["outstanding"][0]["state"] = json!("uncertain_send");
        channels.restore(&[seed]).unwrap();
        channels.0.attached("holder", "requests");
        channels.0.with(|state| {
            let channel = state.find_mut("requests").unwrap();
            channel.settle_by(
                &Query {
                    channel: "requests".into(),
                    item: MessageId::new(104),
                    request: Some(AgentRequestId::new(201)),
                    reference: Some("ticket-201".into()),
                },
                &Resolution::Accepted { reference: None },
            );
        });
        channels
            .0
            .outbound_ended("holder", "requests", 201, &json!({"outcome":"accepted"}));
        channels.0.detached("holder", "requests");
        let descriptor = channels
            .restore_descriptors()
            .into_iter()
            .find(|v| v["name"] == "requests")
            .unwrap();
        assert!(descriptor["released_results"][0]["reference"].is_null());
        interpreter.stop_live();
    }
    #[tokio::test]
    async fn restored_result_reference_updates_do_not_reopen_intervening_request_states() {
        for state in [Out::Waiting, Out::Withdrawing, Out::Doubtful, Out::Ending] {
            let (interpreter, channels) = fixture().await;
            channels.restore(&[lifecycle_outgoing_seed()]).unwrap();
            channels.0.attached("holder", "requests");
            channels.0.with(|table| {
                let channel = table.find_mut("requests").unwrap();
                channel.outgoing.get_mut(&201).unwrap().state = state;
                let told = channel.settle_by(
                    &Query {
                        channel: "requests".into(),
                        item: MessageId::new(104),
                        request: Some(AgentRequestId::new(201)),
                        reference: Some("ticket-201".into()),
                    },
                    &Resolution::Accepted {
                        reference: Some("updated-ticket".into()),
                    },
                );
                assert!(
                    told.is_none(),
                    "metadata update must not move {state:?} back to waiting"
                );
                assert_eq!(channel.outgoing[&201].state, state);
                assert_eq!(
                    channel.outgoing[&201].reference.as_deref(),
                    Some("updated-ticket")
                );
                assert_eq!(
                    channel.restored_results[&201].reference.as_deref(),
                    Some("updated-ticket")
                );
            });
            channels
                .0
                .outbound_ended("holder", "requests", 201, &json!({"outcome":"accepted"}));
            channels.0.detached("holder", "requests");
            let descriptor = channels
                .restore_descriptors()
                .into_iter()
                .find(|v| v["name"] == "requests")
                .unwrap();
            assert_eq!(
                descriptor["released_results"][0]["reference"],
                "updated-ticket"
            );
            assert_eq!(descriptor["released_results"][0]["outcome"], "accepted");
            interpreter.stop_live();
        }
    }
}

#[cfg(test)]
#[path = "channels_cut_tests.rs"]
mod cut_tests;
