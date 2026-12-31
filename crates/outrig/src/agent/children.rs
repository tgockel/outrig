//! A session's child agents, as the host keeps them.
//!
//! A child is a kernel of the session's interpreter that an agent's code
//! launched with `runtime.spawn`, driven through rounds by a runner of its own
//! ([`super::runner`]) as the session drives the primary's. What its parent
//! gives it -- a submission, or a request on one of its channels -- moves
//! between the two kernels inside the interpreter, as objects. The host is told
//! each step as a notice, and keeps from them a record of every request made of
//! a child: what decides when a child gets a round, what the session's events
//! say of the request, and what its shutdown report lists.
//!
//! The host decides what the interpreter cannot: whether an agent may launch a
//! child at all -- the session's admission, `subagent-depth-max`,
//! `children-max` -- what model it runs on, when it gets a round, when a request
//! it holds ends without its answer -- cancelled once its rounds leave it as it
//! was after a warning, or a spent token budget -- when a round has nothing
//! left to do, and how a release ends a child and everything below it. A release does not drop the round in
//! flight: it ends the child's kernel, which returns the call the round waits
//! on, and the round stops before its next model call; only one still in a
//! model call after [`RELEASE_WAIT`] is dropped.
//!
//! A session a program on the host owns has one more parent: the program,
//! [`OWNER`], whose children -- its agent class instances' -- are root children
//! at depth 1. It asks what a kernel's code asks, over its connection
//! ([`Children::owner_line`]), and hears what a kernel would be told, and what
//! becomes of each request it made, through what [`Children::attach_owner`]
//! returns. Its requests' bodies and replies cross as JSON, and the program
//! decodes each reply itself: its verdict goes back to the child's kernel,
//! which ends the request as its lock orders the verdict, a cancel and the
//! close.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};

use super::channel::{Announcer, Injected};
use super::history::{History, Prepared, Window};
use super::ledger::{CallSlot, Ledger};
use super::orientation::{self, ChannelText, ChildBrief, Given, View};
use super::request_limit::{Change, LimitConfig, RequestLimit, count_of};
use super::resolve::{self, LlmResolveError};
use super::round::Quiet;
use super::selection::{Launched, Pin};
use super::window::Windows;
use super::{Agent, AgentError, runner};
use crate::config::{Config, Limits, Secrets};
use crate::events::Events;
use crate::harness::bindings::Brief;
use crate::harness::channels::{Channels, Rounds};
use crate::harness::event::{
    AgentInstanceId, AgentRequestId, ChannelBrief, ChildKind, ContributionBrief, FacilityBrief,
    FacilityKind, InputBrief, InstanceRelease, InvocationEnd, InvocationId, ParamsBy, Payload,
    RequestEnd, ServiceKind, Subject,
};
use crate::harness::history::{AgentRecord, Conversation, ImportError};
use crate::harness::lifecycle::Lifecycle;
use crate::harness::roster::{AgentKind, AgentRow, Outstanding, Parent, Roster, RosterState};
use crate::harness::services::ServiceBrief;
use crate::harness::skills::SkillBrief;
use crate::harness::stop::{AgentState, ModelRequests, RoundFacts, RoundSend, RoundStop, Snapshot};
use crate::harness::{ClosedBy, RequestOutcome};
use crate::python::host::Channels as Counted;
use crate::python::host::{
    ChildLines, Counts, ImportFailure, Interpreter, InterpreterError, OWNER,
};

/// How long a released child's kernel has to stop before it is taken for
/// wedged: its code never yields, and its thread runs on.
const WEDGE_WAIT: Duration = Duration::from_secs(2);

/// How long the interpreter has to give a work child its next submission. It
/// does so on its reader thread, so only an interpreter nothing can run in is
/// slower.
const ASSIGN_WAIT: Duration = Duration::from_secs(10);

/// How long a released child's round has to end on its own before its runner
/// is stopped. A round that ends in time is kept whole: its next model call is
/// not made, since the child is [quiet](Inner::quiet), and what it ran is
/// committed. One still in a model call when the wait is over is dropped, and
/// so is one when the session closes first.
pub(super) const RELEASE_WAIT: Duration = Duration::from_secs(2);

/// What a session hands its children's registry: what they are resolved
/// against, the limits they run under, and what their instructions say.
pub(crate) struct Settings {
    pub(crate) config: Arc<Config>,
    pub(crate) secrets: Arc<dyn Secrets>,
    /// The session's agent, whose `[agents.<name>]` limits apply.
    pub(crate) agent: Option<String>,
    pub(crate) limits: Limits,
    pub(crate) workspace: Option<PathBuf>,
    /// What the session has learned of its models' windows: the primary's
    /// build fills it, and a child on a model already asked about is not asked
    /// again.
    pub(crate) windows: Windows,
    pub(crate) bindings: Vec<Brief>,
    pub(crate) services: Vec<ServiceBrief>,
    /// The session's skills, which only a root its owner constructed in its
    /// kernel is told of: the application's primary.
    pub(crate) skills: Vec<SkillBrief>,
    pub(crate) container: String,
    /// The session's external channels: those a child holds are counted with
    /// its requests, and the sends its rounds make read from them.
    pub(crate) channels: Channels,
}

/// A session's child agents. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Children(Arc<Inner>);

pub(crate) struct Inner {
    /// The interpreter, addressing the primary; each child's handle is made
    /// from it.
    interpreter: Interpreter,
    ledger: Ledger,
    lifecycle: Arc<Lifecycle>,
    settings: Settings,
    state: Mutex<State>,
    /// Wakes the owner-driven primary when a request end is heard.
    primary_ended: Notify,
    /// Where what the program on the host that owns the session hears goes,
    /// while it listens.
    owner: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    /// The program's launches and releases still running, each of which
    /// answers it.
    owner_tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Held from reading a child's life to telling its parent, so the last
    /// told is the latest; never with the state's lock.
    telling: Mutex<()>,
    /// The live objects the program on the host injected, which a child
    /// made later is oriented with, and one made earlier is told of.
    injected: Injected,
}

/// What a release marked ([`State::mark_released`]): each child, whether it was still launching,
/// and its runner.
type Marked = Vec<(String, bool, Option<JoinHandle<()>>)>;

/// A host-opened round that must not advance a child's request-progress baseline.
pub(crate) struct HostRound {
    pub(crate) opening: String,
    pub(crate) review: Option<crate::harness::continuation::ReviewRound>,
    pub(crate) reply: oneshot::Sender<Result<HostReply, String>>,
}

pub(crate) struct HostReply {
    pub(crate) reply: String,
    pub(crate) stopped: Option<crate::harness::RoundStop>,
}

impl From<super::round::Finished> for HostReply {
    fn from(finished: super::round::Finished) -> Self {
        Self {
            reply: finished.reply,
            stopped: finished.stopped,
        }
    }
}

impl HostReply {
    /// A stopped round is not a completed review, even when it committed no turn at all.
    pub(crate) fn reviewed(self) -> Result<String, String> {
        match self.stopped {
            Some(reason) => Err(format!("preparation stopped: {reason}")),
            None => Ok(self.reply),
        }
    }
}

#[derive(Default)]
struct State {
    /// Every agent in the session's tree -- the primary, and each child -- by
    /// its agent id.
    agents: HashMap<String, Node>,
    /// Every request made of a child, by id.
    requests: BTreeMap<u64, Record>,
    /// Owner asks admitted but not yet ended, including those not announced by Python yet.
    pending_owner: BTreeMap<u64, String>,
    /// Host-opened rounds requested by the owner, independent of request baselines.
    host_rounds: HashMap<String, VecDeque<HostRound>>,
    /// Owner asks whose request announcement has arrived.
    owner_requests: BTreeMap<u64, u64>,
    /// Children whose irreversible release was initiated by a continuation cut.
    cut_released: BTreeSet<String>,
    /// Child-to-parent questions, retained for attribution and settlement notices.
    questions: BTreeMap<u64, ChildQuestion>,
    /// How many children have been launched: the next is `c` and one more.
    launched: u64,
    /// What closed the session's admission, once something has.
    closed: Option<ClosedBy>,
    /// Each request open when admission closed, and each heard of after it, which the
    /// interpreter made before it heard of the close and ends with the rest.
    at_close: Vec<u64>,
    /// Who waits for each answer to an `assign`, by its id.
    assigning: HashMap<u64, oneshot::Sender<Option<u64>>>,
    assigns: u64,
    /// Each root child, by id: whether its instance's start, and its release,
    /// have been recorded -- each once, whichever of the program and the
    /// close says the release first.
    owned: HashMap<String, Owned>,
    /// How many times a child's state has changed, which numbers each change
    /// ([`ChildNode::say`]).
    seq: u64,
    /// Each end the interpreter told of, once admission closed, for a request it had not yet
    /// told of: its close ends a request it has registered and not yet announced, and the two
    /// lines can arrive in either order. Kept, by the request's id, until the request is heard
    /// of ([`State::record`]); one never heard of stays, for as long as the session does.
    early: HashMap<u64, Value>,
}

struct ChildQuestion {
    sender: String,
    delegated: bool,
    ended: bool,
    observed: bool,
}

#[derive(Default)]
struct Owned {
    /// The instance's id, once its start was recorded.
    instance: Option<u64>,
    started: bool,
    released: bool,
}

struct Node {
    plans: super::plans::Plans,
    /// Latest accepted construction-time projection, before History exists.
    pending_plan_projection: Option<String>,
    parent: Option<String>,
    depth: u32,
    /// The model it runs on, as named, which a child it launches runs on
    /// unless the launch names another.
    model: String,
    slot: CallSlot,
    /// Its conversation, once it is built: what its owner exports.
    history: Option<History>,
    /// The children it launched, in order.
    children: Vec<String>,
    child: Option<ChildNode>,
    /// The skill ancestry inherited at launch. Persistent functions instead choose their
    /// context per submission, so their first caller does not own the resident's lifetime spend.
    invocations: Vec<InvocationId>,
}

/// What [`Children::exportable`] reads of an agent: its conversation, its
/// spend, and the record of it an export carries.
pub(crate) struct Exportable {
    pub(crate) history: History,
    pub(crate) slot: CallSlot,
    pub(crate) record: AgentRecord,
}

/// Why an agent's conversation is not exported now.
pub(crate) enum NotExportable {
    /// The session holds no such agent or no retained conversation for it.
    NoAgent(String),
    /// A round or an execution of its runs.
    Busy(String),
}

struct ChildNode {
    kind: ChildKind,
    /// The name its launch gave it.
    name: String,
    /// The class it is an agent class instance of, as `module.qualname`, when it is one.
    class: Option<String>,
    life: Life,
    /// Whether it counts against `children-max`: from its launch until its
    /// kernel is gone.
    resident: bool,
    /// Its runner, until a release takes it to wait for.
    runner: Option<JoinHandle<()>>,
    /// Stops its runner, kept for as long as the child is: a release takes
    /// `runner`, and a close that comes during its wait must still stop it.
    abort: Option<AbortHandle>,
    wake: Arc<Notify>,
    /// Every request ever delivered on each of its channels.
    delivered: BTreeMap<String, u64>,
    /// The round running now, if one is.
    round: Option<u32>,
    /// The submission this round opened on, never a later queued request or a question.
    round_submission: Option<u64>,
    /// A host-opened consultation/preparation does not count as a request attempt.
    advisory: bool,
    /// The agent class instance it serves, if it serves one: for a root
    /// child, the program's number for it, which what it is told names.
    instance: Option<u64>,
    /// What it is doing, as its owner reads it, and, for a root, its latest
    /// rounds' facts: changed only under the state's lock.
    status: watch::Sender<Snapshot>,
}

impl ChildNode {
    /// Move what the child's readers see to what `to` makes of its state, as
    /// the change after `seq`, which this counts. A final state is the last,
    /// and the state it is in already is no change.
    fn say(&self, seq: &mut u64, to: impl FnOnce(&AgentState) -> Option<AgentState>) {
        self.status.send_if_modified(|snapshot| {
            let now = &snapshot.state;
            let Some(next) = to(now).filter(|next| next != now && !now.is_final()) else {
                return false;
            };
            *seq += 1;
            snapshot.seq = *seq;
            if next.at_rest() {
                snapshot.last_stop = Some(next.clone());
            }
            snapshot.state = next;
            true
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Life {
    Launching,
    Running,
    Idle,
    /// At its model-request limit: no round opens until it is lifted.
    LimitReached,
    Wedged,
    Released,
}

impl Life {
    fn word(self) -> &'static str {
        match self {
            Life::Launching | Life::Idle => "idle",
            Life::Running => "running",
            Life::LimitReached => "limit-reached",
            Life::Wedged => "wedged",
            Life::Released => "released",
        }
    }
}

struct Record {
    child: String,
    /// The local origin, distinct from the destination (which may be the primary).
    sender: String,
    /// Durable external channels supply their own cut descriptors.
    external: bool,
    channel: Option<String>,
    state: Req,
    attempts: u32,
    /// The child's rounds that ran while it was open.
    rounds: Vec<u32>,
    /// What a submission's round opens with.
    submission: Option<Submission>,
    /// The caller's invocation ancestry plus its inherited skill context, captured at submission.
    invocations: Vec<InvocationId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Req {
    /// A submission waiting its turn.
    Queued,
    /// A request on a channel the child has not taken.
    Unread,
    /// Taken, at that moment, and not answered.
    Received(Instant),
    Ended(RequestEnd),
}

/// What a submission's round opens with: its inputs, and its result's type and schema -- empty
/// for a typed call's, whose instructions already hold the schema.
#[derive(Clone)]
pub(crate) struct Submission {
    pub(crate) inputs: Vec<InputBrief>,
    pub(crate) result_type: String,
    pub(crate) schema: String,
}

/// What a child holds open, as the rule for when it gets a round compares it:
/// the requests waiting unread and those it took and has not answered, by id.
/// For a work child, the submission it works on, or else the next one waiting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) unread: BTreeSet<u64>,
    pub(crate) taken: BTreeSet<u64>,
}

impl Summary {
    pub(crate) fn is_empty(&self) -> bool {
        self.unread.is_empty() && self.taken.is_empty()
    }

    /// Every request it holds, whether waiting or taken.
    pub(crate) fn held(&self) -> BTreeSet<u64> {
        self.unread.union(&self.taken).copied().collect()
    }
}

/// Why a launch was refused, as the spawn's answer names it: for a root
/// whose construction failed, with the failure.
struct Refused {
    kind: &'static str,
    message: String,
    failure: Option<ImportFailure>,
}

/// Why an agent's model-request count was not changed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NotChanged {
    /// The session's admission has closed.
    #[error("the session is closing -- {0} -- so no model-request count changes")]
    Closed(ClosedBy),
    /// The session holds no live agent of that id: none was launched under it, or it was
    /// released.
    #[error("the session holds no live agent {0:?}, so its model-request count is spent")]
    NoAgent(String),
}

impl NotChanged {
    /// How the engine names it to the program that asked: as a closing session, or a released
    /// agent.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Closed(_) => "closed",
            Self::NoAgent(_) => "released",
        }
    }
}

impl Refused {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            failure: None,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Children {
    /// The session's `requests-max`: how many requests may be open on one
    /// child at once.
    pub(crate) fn requests_max(&self) -> u32 {
        self.0.settings.limits.requests_max
    }

    /// The session's `model-request-limit` and `model-request-warnings`: what
    /// each agent counts its model requests against, unless its launch names
    /// its own.
    pub(crate) fn limit_config(&self) -> &LimitConfig {
        &self.0.settings.limits.model_requests
    }

    /// Resolve the metadata for a resumed owner root before its constructor/runner starts.
    pub(crate) fn resumed_root_metadata(
        &self,
        spec: &crate::harness::ConstructSpec,
        constructed_in_kernel: bool,
    ) -> Result<(String, Option<String>), AgentError> {
        let resolved = resolve::resolve_agent(
            &self.0.settings.config,
            self.0
                .settings
                .agent
                .as_deref()
                .filter(|_| !constructed_in_kernel),
            Some(spec.model.as_str()).filter(|model| !model.is_empty()),
            &*self.0.settings.secrets,
        )?;
        let saved = spec.history.as_ref().map(|history| &history.continuation);
        let mut count = saved
            .and_then(|saved| saved.model_requests.clone())
            .unwrap_or_else(|| RequestLimit::new(self.limit_config()).read());
        if let Some(limit) = spec.model_request_limit {
            count.limit = Some(limit.get());
        }
        if let Some(warnings) = &spec.model_request_warnings {
            count.warnings = warnings.iter().map(|n| n.get()).collect();
        }
        let mut text = format!(
            "At root construction: model requests {} spent of {}.",
            count.spent,
            count
                .limit
                .map(|n| n.to_string())
                .unwrap_or_else(|| "unlimited".into())
        );
        let mut fallback = None;
        if let Some(saved) = saved.and_then(|saved| saved.selection.as_ref()) {
            let pin = Pin::new(&resolved, Some(saved), None);
            let selected = pin.member().unwrap_or_else(|| resolved.model.clone());
            if selected != saved.member {
                fallback = Some(format!(
                    "saved member {:?}; selected head {:?}",
                    saved.member, selected
                ));
            }
            let short = |name: &str| {
                let prefix: String = name.chars().take(64).collect();
                if prefix.len() < name.len() {
                    format!("{prefix}...")
                } else {
                    prefix
                }
            };
            text.push_str(&format!(
                " Alias selection: saved {:?}; selected {:?}{}.",
                short(&saved.member),
                short(&selected),
                if fallback.is_some() {
                    " (fallback)"
                } else {
                    " (restored by name)"
                }
            ));
        }
        Ok((text, fallback))
    }

    /// What the session has learned of its models' windows.
    pub(crate) fn windows(&self) -> &Windows {
        &self.0.settings.windows
    }

    /// The registry of a session whose interpreter is `interpreter`, recording
    /// spend in `ledger`. It hears the interpreter's lines about children from
    /// now on, and the session's close once it comes.
    pub(crate) fn new(
        interpreter: Interpreter,
        ledger: Ledger,
        lifecycle: Arc<Lifecycle>,
        settings: Settings,
    ) -> Self {
        let inner = Arc::new(Inner {
            interpreter,
            ledger,
            lifecycle: Arc::clone(&lifecycle),
            settings,
            state: Mutex::default(),
            primary_ended: Notify::new(),
            owner: Mutex::default(),
            owner_tasks: Mutex::default(),
            telling: Mutex::default(),
            injected: Injected::default(),
        });
        let weak = Arc::downgrade(&inner);
        let lines: ChildLines = Arc::new(move |agent: &str, line: Value| {
            if let Some(inner) = weak.upgrade() {
                inner.line(agent, line);
            }
        });
        inner.interpreter.attach_children(lines);
        // The session's `requests-max`, before anything runs: an agent class instance's requests
        // count against it before its child exists to be told it.
        inner.interpreter.tell(json!({
            "t": "limits", "requests_max": inner.settings.limits.requests_max,
        }));
        let weak = Arc::downgrade(&inner);
        lifecycle.on_close(Arc::new(move |by: &ClosedBy| {
            if let Some(inner) = weak.upgrade() {
                inner.close(by);
            }
        }));
        Self(inner)
    }

    /// A weak reference for the owner-driven primary's request policy.
    pub(crate) fn registry(&self) -> Registry {
        Arc::downgrade(&self.0)
    }

    /// What the session's channels are lent of this registry: how to wake an agent's runner, as
    /// an item arrives for it, and which round it has open, as it sends.
    pub(crate) fn rounds(&self) -> Rounds {
        let (wake, round) = (Arc::downgrade(&self.0), Arc::downgrade(&self.0));
        Rounds {
            wake: Box::new(move |agent: &str| {
                if let Some(inner) = wake.upgrade()
                    && let Some(child) = inner.state().child(agent)
                {
                    child.wake.notify_one();
                }
            }),
            round: Box::new(move |agent: &str| {
                let inner = round.upgrade()?;
                let state = inner.state();
                state.child(agent)?.round
            }),
        }
    }

    /// Queue a model consultation for a root's runner, without waking the model at a polling read.
    pub(crate) fn consult(
        &self,
        agent: &str,
    ) -> Option<oneshot::Receiver<Result<HostReply, String>>> {
        self.host_round(agent, crate::harness::assessment::CONSULT_OPENING.into())
    }

    pub(crate) fn host_round(
        &self,
        agent: &str,
        opening: String,
    ) -> Option<oneshot::Receiver<Result<HostReply, String>>> {
        self.queue_host_round(agent, opening, None)
    }

    pub(crate) fn prepare_round(
        &self,
        agent: &str,
        opening: String,
        review: crate::harness::continuation::ReviewRound,
    ) -> Option<oneshot::Receiver<Result<HostReply, String>>> {
        self.queue_host_round(agent, opening, Some(review))
    }

    fn queue_host_round(
        &self,
        agent: &str,
        opening: String,
        review: Option<crate::harness::continuation::ReviewRound>,
    ) -> Option<oneshot::Receiver<Result<HostReply, String>>> {
        let mut state = self.0.state();
        if state.closed.is_some() || state.released(agent) {
            return None;
        }
        let wake = Arc::clone(&state.child(agent)?.wake);
        let (reply, receiver) = oneshot::channel();
        state
            .host_rounds
            .entry(agent.to_string())
            .or_default()
            .push_back(HostRound {
                opening,
                review,
                reply,
            });
        wake.notify_one();
        Some(receiver)
    }

    /// The ids and positions of non-ended requests, under the registry's lock.
    #[cfg(test)]
    pub(crate) fn pending_owner_requests(&self) -> Vec<String> {
        self.0
            .state()
            .pending_owner
            .iter()
            .map(|(ask, child)| {
                format!("owner request {ask} to child {child} remains open or unannounced")
            })
            .collect()
    }

    pub(crate) fn request_positions(&self) -> Vec<crate::harness::ChildRequest> {
        self.0
            .state()
            .requests
            .iter()
            .filter_map(|(id, record)| {
                let position = match record.state {
                    Req::Queued => "queued",
                    Req::Unread => "unread",
                    Req::Received(_) => "taken",
                    Req::Ended(_) => return None,
                };
                Some(crate::harness::ChildRequest {
                    agent: record.child.clone(),
                    channel: record.channel.clone(),
                    id: *id,
                    position,
                })
            })
            .collect()
    }

    /// The session's agents as they are now, read in one hold of the state's lock: see
    /// [`Roster`].
    pub(crate) fn roster(&self) -> Roster {
        self.0.state().roster()
    }

    /// Unsupported local work, read without changing any child or request.
    /// Root requests have host-visible identities and receive their own cut disposition.
    pub(crate) fn cut_blockers(&self) -> Vec<String> {
        self.0.state().cut_blockers(false)
    }

    /// Records are captured before release removes children from the live roster.
    /// Their stores remain records only: local request bodies cannot reconstruct a tree.
    pub(crate) fn cut_records(&self, sleep: bool) -> Vec<Value> {
        self.0.state().cut_records(sleep)
    }

    /// Suspend root obligations before closing admission, leaving already ended requests alone.
    /// The caller must not hold cut admission: settlement notices acquire it themselves.
    pub(crate) async fn suspend_roots_for_cut(&self) -> Result<Vec<Value>, String> {
        let requests = {
            let state = self.0.state();
            state
                .requests
                .iter()
                .filter(|(_, record)| {
                    state.is_owner_request(record)
                        && !record.external
                        && !matches!(record.state, Req::Ended(_))
                })
                .map(|(id, record)| (*id, record.child.clone()))
                .collect::<Vec<_>>()
        };
        let mut records = Vec::new();
        for (id, agent) in requests {
            // An external channel may already have settled this request at the cut.
            if self
                .0
                .state()
                .requests
                .get(&id)
                .is_none_or(|record| matches!(record.state, Req::Ended(_)))
            {
                continue;
            }
            self.0
                .interpreter
                .suspend_channel_request(&agent, id, "suspended", Value::Null)
                .await
                .map_err(|error| format!("suspend root {agent} request {id}: {error}"))?;
            let state = self.0.state();
            match state.requests.get(&id).map(|record| record.state) {
                Some(Req::Ended(RequestEnd::Suspended)) => records.push(json!({
                    "id": id, "kind": "request", "agent": agent,
                    "disposition": "suspended", "reattach": false,
                    "reason": "local root request handles are not restored",
                })),
                Some(Req::Ended(_)) => {}
                _ => {
                    return Err(format!(
                        "root {agent} request {id} did not settle at the cut"
                    ));
                }
            }
        }
        Ok(records)
    }

    /// Revalidate and mark the whole local tree in one lock hold, or change none of it.
    /// Accepted results must be captured first, and kernel loops must not yet be frozen.
    pub(crate) async fn release_for_cut(&self) -> Result<(), String> {
        let inner = Arc::clone(&self.0);
        // Once a subtree is marked, this owned task must end every kernel even if the
        // cut's deadline drops its waiter partway through the deepest-first teardown.
        tokio::spawn(async move {
            let (ids, subtree) = inner.state().mark_cut_released()?;
            if !ids.is_empty() {
                inner.end_released(OWNER, &ids, subtree).await;
                inner.owned_said(&ids, "agent.instance.released", "released");
            }
            Ok(())
        })
        .await
        .map_err(|error| format!("cut release task failed: {error}"))?
    }

    /// Actual irreversible effects, also available when a deadline dropped their waiter.
    pub(crate) fn cut_effects(&self) -> Vec<Value> {
        let state = self.0.state();
        let mut effects: Vec<_> = state
            .requests
            .iter()
            .filter(|(_, request)| {
                !request.external && request.state == Req::Ended(RequestEnd::Suspended)
            })
            .map(|(id, request)| {
                json!({"kind":"request", "id":id,
            "agent":request.child,"disposition":"suspended", "reattach":false})
            })
            .collect();
        effects.extend(state.cut_released.iter().map(|id| {
            let resident = state.agents.get(id).and_then(|node| node.child.as_ref())
                .is_some_and(|child| child.resident);
            json!({"kind":"child","id":id,"disposition":if resident {"release_started"} else {"released"},
                "reason":"child history is a record; live child is not restored"})
        }));
        effects
    }

    /// Every agent with lists, including released agents, from one hold of the tree lock.
    pub(crate) fn plans(&self) -> Vec<crate::harness::PlanSnapshot> {
        let state = self.0.state();
        let mut snapshots: Vec<_> = state
            .agents
            .iter()
            .filter(|(_, node)| !node.plans.lists.is_empty())
            .map(|(id, node)| plan_snapshot(id, node))
            .collect();
        snapshots.sort_by(|a, b| a.agent.cmp(&b.agent));
        snapshots
    }

    /// One agent's record, retained after release; an unknown id has none.
    pub(crate) fn plan(&self, agent: &str) -> Option<crate::harness::PlanSnapshot> {
        let state = self.0.state();
        state
            .agents
            .get(agent)
            .filter(|_| agent != OWNER)
            .map(|node| plan_snapshot(agent, node))
    }

    pub(crate) fn plan_summary(&self) -> Vec<crate::harness::AgentPlanSummary> {
        let state = self.0.state();
        let mut summaries: Vec<_> = state
            .agents
            .iter()
            .filter(|(_, node)| !node.plans.lists.is_empty())
            .map(|(id, node)| crate::harness::AgentPlanSummary {
                agent: id.clone(),
                lists: node.plans.summary(),
            })
            .collect();
        summaries.sort_by(|a, b| a.agent.cmp(&b.agent));
        summaries
    }

    /// How many children count against `children-max` now.
    #[cfg(test)]
    pub(crate) fn resident(&self) -> usize {
        self.0.state().resident()
    }

    /// What child `child` is doing, as its owner reads it, from now on;
    /// `None` for an agent that is no child.
    pub(crate) fn status_of(&self, child: &str) -> Option<watch::Receiver<Snapshot>> {
        Some(self.0.state().child(child)?.status.subscribe())
    }

    /// The program on the host injected the live object `brief` describes:
    /// a child made from now on is oriented with it, and each made before is
    /// told of it in its next result.
    /// Live bindings supplied after session start, including those a late root will see.
    pub(crate) fn injected_briefs(&self) -> Vec<Brief> {
        self.0.injected.briefs()
    }

    pub(crate) fn inject(&self, brief: Brief) {
        self.0.injected.push(brief);
    }

    #[cfg(test)]
    pub(super) fn plan_record(&self, agent: &str) -> Value {
        let state = self.0.state.lock().expect("state lock");
        let plans = &state.agents[agent].plans;
        json!({"revision": plans.revision, "lists": plans.lists.values().collect::<Vec<_>>()})
    }

    /// `agent` is a root of the tree, at `depth`, running on `model` as named,
    /// spending through `slot` and holding its conversation in `history`: the
    /// primary agent, at 1.
    pub(crate) fn root(
        &self,
        agent: &str,
        depth: u32,
        model: &str,
        slot: CallSlot,
        history: Option<History>,
    ) {
        lock(&self.0.state).agents.insert(
            agent.to_string(),
            Node {
                plans: crate::agent::plans::Plans::default(),
                pending_plan_projection: None,
                parent: None,
                depth,
                model: model.to_string(),
                slot,
                history,
                children: Vec::new(),
                child: None,
                invocations: Vec::new(),
            },
        );
    }

    /// The program on the host that owns the session is a root of the tree,
    /// at depth 0, its children on `default-model` unless a launch names
    /// another: what it is told, and what becomes of each request it makes,
    /// comes out of what this returns, in order, until
    /// [`Children::detach_owner`].
    pub(crate) fn attach_owner(&self) -> mpsc::UnboundedReceiver<Value> {
        let (lines, told) = mpsc::unbounded_channel();
        *lock(&self.0.owner) = Some(lines);
        let model = self.0.settings.config.default_model.clone();
        self.root(
            OWNER,
            0,
            &model.unwrap_or_default(),
            CallSlot::default(),
            None,
        );
        // The interpreter's exit ends what the program still waits on, however admission closed:
        // after an earlier close, nothing else would.
        let (inner, gone) = (Arc::clone(&self.0), self.0.interpreter.gone());
        tokio::spawn(async move {
            gone.await;
            inner.to_owner(json!({"t": "agent.closed", "terminated": true}));
        });
        told
    }

    /// Agent `agent`'s conversation, its spend and its record, for its owner to
    /// export, once nothing of it runs: no round of its is open, and no
    /// execution of its holds its kernel. `Err` says which, or that the
    /// session holds no such agent.
    /// Store handles for cancellation diagnostics, not a quiescent export or restore point.
    pub(crate) fn effect_histories(&self) -> Vec<(String, History)> {
        self.0
            .state()
            .agents
            .iter()
            .filter_map(|(id, node)| node.history.clone().map(|history| (id.clone(), history)))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn exportable(&self, agent: &str) -> Result<Exportable, NotExportable> {
        self.exportable_at_cut(agent, false)
    }

    /// A held sleep may record history while an execution is explicitly disposed unknown.
    pub(crate) fn exportable_at_cut(
        &self,
        agent: &str,
        held_sleep: bool,
    ) -> Result<Exportable, NotExportable> {
        let absent = || NotExportable::NoAgent(format!("the session holds no agent {agent:?}"));
        let exportable = {
            let state = self.0.state();
            let node = state
                .agents
                .get(agent)
                .filter(|_| agent != OWNER)
                .ok_or_else(absent)?;
            let child = node.child.as_ref();
            match child.map(|child| (child.life, child.round)) {
                Some((Life::Released | Life::Wedged, _))
                    if child.is_some_and(|child| child.resident) =>
                {
                    return Err(NotExportable::Busy(format!(
                        "agent {agent:?}'s release is still ending its kernel"
                    )));
                }
                Some((Life::Launching, _)) => {
                    return Err(NotExportable::Busy(format!(
                        "agent {agent:?} is still launching"
                    )));
                }
                Some((_, Some(round))) => {
                    return Err(NotExportable::Busy(format!(
                        "agent {agent:?} is in round {round}; export it between its rounds"
                    )));
                }
                _ => {}
            }
            Exportable {
                history: node.history.clone().ok_or_else(absent)?,
                slot: node.slot.clone(),
                record: AgentRecord {
                    id: agent.to_string(),
                    // As the roster names it: a launch that gave none, none.
                    name: child
                        .map(|child| child.name.clone())
                        .filter(|name| !name.is_empty()),
                    class: child.and_then(|child| child.class.clone()),
                    parent: node.parent.clone(),
                    depth: node.depth,
                    model: node.model.clone(),
                    other: serde_json::Map::new(),
                },
            }
        };
        // Not under the state's lock: the host takes its table's before it.
        if !held_sleep && let Some(execution) = self.0.interpreter.for_agent(agent).holding() {
            return Err(NotExportable::Busy(format!(
                "agent {agent:?}'s execution {execution} holds its interpreter"
            )));
        }
        Ok(exportable)
    }

    /// The count of `agent`'s model requests, its limit and its thresholds:
    /// the primary agent's, a root's, or any child's the session holds.
    pub(crate) fn model_requests(&self, agent: &str) -> Option<ModelRequests> {
        let limit = {
            let state = self.0.state();
            let node = state.agents.get(agent).filter(|_| agent != OWNER)?;
            node.slot.limit().clone()
        };
        Some(limit.read())
    }

    /// Change `agent`'s model-request count as `change` says, for the
    /// session's owner: see [`Inner::change_model_requests`].
    pub(crate) fn change_model_requests(
        &self,
        agent: &str,
        change: Change,
    ) -> Result<ModelRequests, NotChanged> {
        self.0.change_model_requests(agent, change)
    }

    /// The program has seen the last of the session, once every launch and
    /// release it asked for has answered it: it is told nothing more.
    pub(crate) async fn detach_owner(&self) {
        let tasks = std::mem::take(&mut *lock(&self.0.owner_tasks));
        for task in tasks {
            let _ = task.await;
        }
        lock(&self.0.owner).take();
    }

    /// Launch an owner-protocol root through the session's resume boundary, forwarding the
    /// ordinary answer to the already attached owner stream. Whether a child was launched.
    pub(crate) async fn owner_spawn(&self, line: Value) -> bool {
        Arc::clone(&self.0).spawn(OWNER.to_string(), line).await
    }

    /// Refuse a root before launch while keeping the owner's protocol request identity.
    pub(crate) fn refuse_owner_spawn(&self, line: &Value, kind: &str, message: String) {
        self.0.to_owner(json!({
            "t": "spawned", "agent": OWNER, "id": line["id"],
            "error": {"kind": kind, "message": message},
        }));
    }

    /// A line from the program on the host that owns the session: what it asks
    /// as a kernel's code would -- a spawn, a release, what became of an
    /// instance -- or a request it makes of a root child, numbered `ask`, a
    /// cancel of one, or its verdict on a reply, which go on to the
    /// interpreter. A request made once admission has closed ends at once.
    pub(crate) fn owner_line(&self, line: Value) {
        let inner = &self.0;
        let _admission = (line["t"] == "ask").then(|| inner.lifecycle.cut_admission());
        match line["t"].as_str().unwrap_or_default() {
            "ask" if inner.closed() => inner.to_owner(json!({
                "t": "agent.ended", "ask": line["ask"], "outcome": "closed",
                "error": "the session is closing, so the request was not sent",
            })),
            "ask" => {
                if let Some(ask) = line["ask"].as_u64() {
                    inner
                        .state()
                        .pending_owner
                        .insert(ask, text(&line["agent"]));
                }
                inner.interpreter.tell(line);
            }
            "withdraw" | "verdict" => inner.interpreter.tell(line),
            // Collected or released once admission has closed, the instance is the close's to
            // release: nothing further, as for a kernel's.
            "agent.release" if inner.closed() => inner.to_owner(json!({
                "t": "released", "agent": OWNER, "id": line["id"], "error": null,
            })),
            "agent.spawn" | "agent.release" | "agent.instance.handle.collected" => {
                inner.line(OWNER, line);
            }
            // The owner's alone, so only the owner's connection carries it: a line from the
            // interpreter can claim any agent, and an agent's code never lifts a limit
            // (`plan/phase/0003-python/work.md`, "Limits belong outside generated code").
            "agent.model_requests" => {
                let task = tokio::spawn({
                    let inner = Arc::clone(inner);
                    async move { inner.model_requests_asked(&line) }
                });
                let mut tasks = lock(&inner.owner_tasks);
                tasks.retain(|task| !task.is_finished());
                tasks.push(task);
            }
            kind => tracing::warn!("ignored a {kind} line from the program"),
        }
    }

    /// Each request open when admission closed -- or heard of after it, made before the
    /// interpreter heard of the close -- and how it ended: what the close or an answer ended it
    /// with, or `terminated` for one nothing ended -- the interpreter died first. A request
    /// suspended at the cut is also listed, even though it ended before admission closed.
    pub(crate) fn report(&self) -> Vec<RequestOutcome> {
        let state = lock(&self.0.state);
        state
            .requests
            .iter()
            .filter(|(id, record)| {
                state.at_close.contains(id) || record.state == Req::Ended(RequestEnd::Suspended)
            })
            .map(|(id, record)| RequestOutcome {
                request: AgentRequestId::new(*id),
                child: record.child.clone(),
                channel: record.channel.clone(),
                outcome: match record.state {
                    Req::Ended(outcome) => outcome,
                    _ => RequestEnd::Terminated,
                },
            })
            .collect()
    }

    /// Stop every child's runner: the session is ending, and no child makes
    /// another model call.
    pub(crate) fn stop(&self) {
        let runners = lock(&self.0.state).runners();
        for runner in runners {
            runner.abort();
        }
    }
}

impl State {
    fn is_root(&self, id: &str) -> bool {
        id != OWNER
            && self
                .agents
                .get(id)
                .is_some_and(|node| node.parent.as_deref().is_none_or(|parent| parent == OWNER))
    }

    /// Only requests actually sent by the host owner get a root cut disposition.
    fn is_owner_request(&self, record: &Record) -> bool {
        record.sender == OWNER && self.is_root(&record.child)
    }

    fn cut_blockers(&self, releasing: bool) -> Vec<String> {
        let mut blockers = Vec::new();
        for (ask, child) in &self.pending_owner {
            if !self.owner_requests.contains_key(ask) {
                blockers.push(format!(
                    "owner request {ask} to child {child} remains unannounced"
                ));
            }
        }
        for (id, node) in &self.agents {
            let Some(child) = &node.child else { continue };
            if matches!(child.life, Life::Released | Life::Wedged) {
                continue;
            }
            let root = self.is_root(id);
            let at_rest = matches!(child.life, Life::Idle | Life::LimitReached)
                || (root && child.life != Life::Launching && child.status.borrow().state.at_rest());
            if !at_rest || child.round.is_some() {
                blockers.push(format!("child {id} is busy ({})", child.life.word()));
            }
            if self
                .host_rounds
                .get(id)
                .is_some_and(|rounds| !rounds.is_empty())
            {
                blockers.push(format!("child {id} has a queued host round"));
            }
        }
        // Requests can target nodes without a ChildNode: in particular, a child's
        // question to the primary. Neither an idle sender nor a root destination
        // makes that local obligation an owner request that a cut can preserve.
        // Durable external root requests instead receive their backend-owned cut
        // disposition; both classes must be settled before local release.
        for (request, record) in &self.requests {
            if matches!(record.state, Req::Ended(_))
                || (!releasing
                    && (self.is_owner_request(record)
                        || (record.external && self.is_root(&record.child))))
            {
                continue;
            }
            let position = match record.state {
                Req::Queued => "queued",
                Req::Unread => "unread",
                Req::Received(_) => "taken",
                Req::Ended(_) => unreachable!("only open requests"),
            };
            let question = if self.questions.contains_key(request) {
                " question"
            } else {
                ""
            };
            blockers.push(format!(
                "child {} request {request}{question} from child {} ({position})",
                record.child, record.sender
            ));
        }
        blockers.sort();
        blockers
    }

    fn mark_cut_released(&mut self) -> Result<(Vec<String>, Marked), String> {
        if let Some(by) = &self.closed {
            return Err(format!("the session is closing -- {by}"));
        }
        let blockers = self.cut_blockers(true);
        if !blockers.is_empty() {
            return Err(blockers.join("; "));
        }
        let mut ids: Vec<_> = self
            .agents
            .iter()
            .filter(|(_, node)| {
                node.child
                    .as_ref()
                    .is_some_and(|child| !matches!(child.life, Life::Released | Life::Wedged))
            })
            .map(|(id, _)| id.clone())
            .collect();
        // mark_released walks parents before descendants; seed only the top of each subtree.
        let live: HashSet<_> = ids.iter().cloned().collect();
        ids.retain(|id| {
            self.agents[id]
                .parent
                .as_ref()
                .is_none_or(|parent| !live.contains(parent))
        });
        ids.sort();
        let marked = self.mark_released(&ids);
        self.cut_released
            .extend(marked.iter().map(|(id, ..)| id.clone()));
        Ok((ids, marked))
    }

    fn cut_records(&self, sleep: bool) -> Vec<Value> {
        let mut children: Vec<_> = self
            .agents
            .iter()
            .filter(|(_, node)| {
                node.child
                    .as_ref()
                    .is_some_and(|child| !matches!(child.life, Life::Released | Life::Wedged))
            })
            .collect();
        children.sort_by_key(|(id, _)| *id);
        let mut records: Vec<_> = children.into_iter().map(|(id, node)| {
            let limit_requests: Vec<_> = self.requests.iter().filter(|(_, record)| {
                record.child == *id && record.state == Req::Ended(RequestEnd::Limit)
            }).map(|(id, _)| *id).collect();
            json!({
                "id": id, "kind": "child",
                "disposition": if sleep { "released" } else { "resident" },
                "state": node.child.as_ref().expect("child").life.word(),
                "reason": if self.is_root(id) {
                    "root runtime ends; its selected history resumes in a fresh instance, without local request handles"
                } else {
                    "root-only histories: child history is a record; local request bodies are unavailable"
                },
                "model_requests": node.slot.limit().read(), "limit_requests": limit_requests,
            })
        }).collect();
        if !sleep {
            records.extend(self.requests.iter().filter(|(_, record)| {
                self.is_owner_request(record)
                        && !record.external
                        && !matches!(record.state, Req::Ended(_))
            }).map(|(id, record)| json!({
                "id": id, "kind": "request", "agent": record.child, "channel": record.channel,
                "position": match record.state { Req::Queued => "queued", Req::Unread => "unread", _ => "taken" },
                "disposition": "resident", "reattach": false,
                "reason": "local root request handles are not restored",
            })));
        }
        records
    }

    fn resident(&self) -> usize {
        self.agents
            .values()
            .filter(|node| node.child.as_ref().is_some_and(|child| child.resident))
            .count()
    }

    fn child(&self, id: &str) -> Option<&ChildNode> {
        self.agents.get(id)?.child.as_ref()
    }

    fn child_mut(&mut self, id: &str) -> Option<&mut ChildNode> {
        self.agents.get_mut(id)?.child.as_mut()
    }

    /// Every child's runner, as what stops it: a released child's too, which
    /// its release is waiting on.
    fn runners(&self) -> Vec<AbortHandle> {
        self.agents
            .values()
            .filter_map(|node| node.child.as_ref()?.abort.clone())
            .collect()
    }

    /// Round `round` of `child`'s opens, unless the child was released, which
    /// is decided here, under the lock a release marks it under: a runner that
    /// found it live a moment ago must not make it live again. Whether it
    /// opened.
    fn open_round(&mut self, child: &str, round: u32) -> bool {
        self.open_round_with(child, round, false)
    }

    fn open_round_with(&mut self, child: &str, round: u32, advisory: bool) -> bool {
        let Some(node) = self.child_mut(child) else {
            return false;
        };
        if matches!(node.life, Life::Released | Life::Wedged) {
            return false;
        }
        node.round = Some(round);
        node.advisory = advisory;
        node.life = Life::Running;
        self.say(child, |_| Some(AgentState::Running { round }));
        if !advisory {
            for record in self
                .requests
                .values_mut()
                .filter(|record| record.child == child && !matches!(record.state, Req::Ended(_)))
            {
                // A round that committed nothing leaves its number to the next.
                if record.rounds.last() != Some(&round) {
                    record.rounds.push(round);
                }
            }
        }
        true
    }

    /// Record request `id`, just made: a round its child is running now is one it spans, and
    /// the child is woken to it. One made before the interpreter heard of the close, and heard
    /// of here after it, is the close's to end, as every request open at it is, and the report's
    /// to list; the end, if the interpreter told of it first, is returned, to be heard now.
    fn record(&mut self, id: u64, mut record: Record) -> Option<Value> {
        if let Some(node) = self.child_mut(&record.child) {
            record.rounds.extend(node.round.filter(|_| !node.advisory));
            if let Some(channel) = &record.channel {
                *node.delivered.entry(channel.clone()).or_default() += 1;
            }
            node.wake.notify_one();
        }
        if self.closed.is_some() {
            self.at_close.push(id);
        }
        self.requests.insert(id, record);
        self.early.remove(&id)
    }

    /// The interpreter told of request `id`'s end, `line`, before the request: once admission
    /// has closed, whose close ends what the interpreter has not yet told of, it is kept to be
    /// heard when the request is ([`State::record`]). Before, there is no such end to keep.
    fn ended_early(&mut self, id: u64, line: &Value) {
        if self.closed.is_some() {
            self.early.insert(id, line.clone());
        }
    }

    /// Move what `child`'s readers see: see [`ChildNode::say`].
    fn say(&mut self, child: &str, to: impl FnOnce(&AgentState) -> Option<AgentState>) {
        if let Some(node) = self.agents.get(child).and_then(|node| node.child.as_ref()) {
            node.say(&mut self.seq, to);
        }
    }

    /// Whether `child` was released: its release has begun, or it is wedged.
    fn released(&self, child: &str) -> bool {
        self.child(child)
            .is_some_and(|node| matches!(node.life, Life::Released | Life::Wedged))
    }

    /// Mark each of `ids` released, and everything below each: every child after its parent,
    /// with whether it was still launching and its runner. One released already is passed over,
    /// and what is below it was marked with it.
    fn mark_released(&mut self, ids: &[String]) -> Marked {
        let mut subtree = Vec::new();
        let mut next: Vec<String> = ids.to_vec();
        while let Some(id) = next.pop() {
            let Some(node) = self.agents.get_mut(&id) else {
                continue;
            };
            let Some(child) = node.child.as_mut() else {
                continue;
            };
            if matches!(child.life, Life::Released | Life::Wedged) {
                continue;
            }
            let launching = child.life == Life::Launching;
            child.life = Life::Released;
            // Cancelled when no round of it had opened yet.
            child.say(&mut self.seq, |now| {
                Some(match now {
                    AgentState::Launching => AgentState::Cancelled,
                    _ => AgentState::Released,
                })
            });
            // Woken to see it, and not stopped: a round in flight is given until its next model
            // call to end (`Inner::end_released`).
            child.wake.notify_one();
            let runner = child.runner.take();
            next.extend(node.children.iter().cloned());
            self.host_rounds.remove(&id);
            subtree.push((id, launching, runner));
        }
        subtree
    }

    /// What `child` holds open: see [`Inner::summary`].
    fn summary(&self, child: &str, kind: ChildKind) -> Summary {
        let mut summary = Summary::default();
        let asking = self.questions.iter().any(|(id, q)| {
            !q.ended
                && (q.sender == child
                    || (q.delegated && self.requests.get(id).is_some_and(|r| r.child == child)))
        });
        for (id, record) in self.requests.iter().filter(|(_, r)| r.child == child) {
            if self.questions.get(id).is_some_and(|q| q.delegated)
                || (asking && !self.questions.contains_key(id))
            {
                continue;
            }
            match record.state {
                Req::Unread => {
                    summary.unread.insert(*id);
                }
                Req::Received(_) => {
                    summary.taken.insert(*id);
                }
                Req::Queued if kind == ChildKind::Work => {
                    summary.unread.insert(*id);
                }
                Req::Queued | Req::Ended(_) => {}
            }
        }
        // A work child answers its children before being nudged for its submission.
        if summary
            .unread
            .iter()
            .chain(&summary.taken)
            .any(|id| self.questions.contains_key(id))
        {
            summary.unread.retain(|id| self.questions.contains_key(id));
            summary.taken.retain(|id| self.questions.contains_key(id));
            return summary;
        }
        if kind == ChildKind::Work {
            if summary.taken.is_empty() {
                summary.unread = summary.unread.iter().take(1).copied().collect();
            } else {
                summary.unread.clear();
            }
        }
        summary
    }

    /// Every agent of the tree, in its order, as [`Roster`] lists them. What each child holds is
    /// every request made of it that has not ended, not its [`summary`](State::summary), which
    /// keeps a work child's one submission.
    fn roster(&self) -> Roster {
        let mut outstanding: HashMap<&str, Outstanding> = HashMap::new();
        for record in self.requests.values() {
            if let Req::Ended(_) = record.state {
                continue;
            }
            let held = outstanding.entry(&record.child).or_default();
            match record.state {
                Req::Unread => held.unread += 1,
                Req::Queued => held.queued += 1,
                Req::Received(_) => held.taken += 1,
                Req::Ended(_) => {}
            }
        }
        // The tree's roots, and each child whose parent's node is gone -- a root whose
        // construction failed after it launched the child, which outlives it while its kernel
        // ends -- after them, in launch order: `c1`, `c2`, ... sort by length, then by text.
        let mut roots: Vec<&String> = self
            .agents
            .iter()
            .filter(|(_, node)| {
                node.parent
                    .as_ref()
                    .is_none_or(|parent| !self.agents.contains_key(parent))
            })
            .map(|(id, _)| id)
            .collect();
        roots.sort_unstable_by_key(|id| (self.agents[*id].parent.is_some(), id.len(), *id));
        let mut agents = Vec::with_capacity(self.agents.len());
        // Each agent before the agents it launched, and those in the order it launched them.
        let mut next: Vec<&String> = roots.into_iter().rev().collect();
        while let Some(id) = next.pop() {
            let Some(node) = self.agents.get(id) else {
                continue;
            };
            next.extend(node.children.iter().rev());
            agents.extend(row(id, node, &outstanding));
        }
        Roster {
            seq: self.seq,
            agents,
        }
    }
}

fn plan_snapshot(id: &str, node: &Node) -> crate::harness::PlanSnapshot {
    crate::harness::PlanSnapshot {
        agent: id.into(),
        name: node.child.as_ref().map(|child| child.name.clone()),
        lifecycle: node.child.as_ref().map(|child| child.life.word().into()),
        revision: node.plans.revision,
        lists: node.plans.lists.values().cloned().collect(),
    }
}

/// Agent `id`'s row of the roster, `outstanding` what each child holds: `None` for the program
/// that owns the session, which is no agent, and for a child whose kernel is gone.
fn row(id: &str, node: &Node, outstanding: &HashMap<&str, Outstanding>) -> Option<AgentRow> {
    let (kind, name, state, last_stop, held) = match &node.child {
        None if id == OWNER => return None,
        None => (AgentKind::Primary, None, None, None, None),
        Some(child) if !child.resident => return None,
        Some(child) => {
            let snapshot = child.status.borrow();
            let kind = match (node.parent.as_deref(), child.kind) {
                (Some(OWNER), _) => AgentKind::Root {
                    class: child.class.clone().unwrap_or_default(),
                },
                (_, ChildKind::Request) => AgentKind::Request {
                    class: child.class.clone(),
                },
                (_, ChildKind::Work) => AgentKind::Work,
            };
            // A release -- its parent's, its owner's, the close's -- has begun, and the kernel it
            // ends is still there: the stop read's `released` is said once the row is gone.
            let state = match (child.life, &snapshot.state) {
                (Life::Wedged, _) => RosterState::Wedged,
                (_, AgentState::Released | AgentState::Cancelled) => RosterState::Releasing,
                (_, state) => RosterState::Agent(state.clone()),
            };
            let held = outstanding.get(id).copied().unwrap_or_default();
            (
                kind,
                Some(child.name.clone()).filter(|name| !name.is_empty()),
                Some(state),
                snapshot.last_stop.clone(),
                Some(held),
            )
        }
    };
    Some(AgentRow {
        id: id.to_string(),
        kind,
        name,
        parent: node.parent.as_deref().map(|parent| match parent {
            OWNER => Parent::Owner,
            agent => Parent::Agent(agent.to_string()),
        }),
        depth: node.depth,
        state,
        last_stop,
        model: node.model.clone(),
        member: node.slot.pin().member(),
        outstanding: held,
    })
}

impl Inner {
    /// One exempt host-opened round queued for this runner. The owner may have
    /// stopped waiting: the round still runs, and its answer is simply discarded.
    pub(crate) fn take_host_round(&self, agent: &str) -> Option<HostRound> {
        self.state().host_rounds.get_mut(agent)?.pop_front()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Where `agent`'s events go.
    fn events_of(&self, agent: &str) -> Events {
        self.interpreter.events().for_agent(agent)
    }

    /// Tell the program on the host that owns the session `line`, while it
    /// listens.
    fn to_owner(&self, line: Value) {
        if let Some(owner) = &*lock(&self.owner) {
            let _ = owner.send(line);
        }
    }

    /// Hand `line` to `agent`'s code: a kernel's, or the program on the
    /// host's.
    fn answer(&self, agent: &str, line: Value) {
        match agent {
            OWNER => self.to_owner(line),
            _ => self.interpreter.tell(line),
        }
    }

    /// One line the interpreter sent about children, from `agent`'s kernel;
    /// or one the program on the host sent, from [`OWNER`].
    fn line(self: &Arc<Self>, agent: &str, line: Value) {
        // A step of a request the program made of a root child, which it hears.
        if !line["ask"].is_null() {
            self.to_owner(line.clone());
        }
        let kind = line["t"].as_str().unwrap_or_default().to_string();
        if matches!(kind.as_str(), "agent.ended" | "agent.refused") {
            let _admission = self.lifecycle.cut_admission();
            if line["external"].is_object() {
                self.settings.channels.request_line(&line);
            }
            if kind == "agent.ended" {
                self.ended_guarded(&line);
            } else {
                self.refused_guarded(&line);
            }
            return;
        }
        // A step of a request on an external channel, which its backend hears of too: whether or
        // not an agent held it, and so whether or not it is recorded here.
        if line["external"].is_object()
            && matches!(
                kind.as_str(),
                "agent.received" | "agent.ended" | "agent.refused"
            )
        {
            self.settings.channels.request_line(&line);
        }
        match kind.as_str() {
            "agent.spawn" | "agent.release" => {
                let (inner, parent) = (Arc::clone(self), agent.to_string());
                let spawning = kind == "agent.spawn";
                let task = tokio::spawn(async move {
                    match spawning {
                        true => {
                            inner.spawn(parent, line).await;
                        }
                        false => inner.release(parent, line).await,
                    }
                });
                // Each answers the program, which hears them all before it stops listening.
                if agent == OWNER {
                    let mut tasks = lock(&self.owner_tasks);
                    tasks.retain(|task| !task.is_finished());
                    tasks.push(task);
                }
            }
            "agent.plan" => {
                let result = {
                    let mut state = self.state();
                    if agent == OWNER || state.closed.is_some() || state.released(agent) {
                        Err("the agent is released or the session is closing".to_string())
                    } else {
                        state
                            .agents
                            .get_mut(agent)
                            .ok_or_else(|| "unknown agent".to_string())
                            .and_then(|node| {
                                let mut candidate = node.plans.clone();
                                let answer = candidate.write(&line)?;
                                let projection = candidate.projection();
                                if let Some(history) = &node.history {
                                    history.publish_plans(projection.as_deref())?;
                                } else {
                                    // An owning-kernel task may write during construction.
                                    // No model call can run until installation publishes it.
                                    node.pending_plan_projection = projection;
                                }
                                node.plans = candidate;
                                self.events_of(agent).emit_with(|| {
                                    let id = answer["list"]["id"].as_str().expect("list id");
                                    let list = node.plans.lists[id].clone();
                                    Payload::PlanChanged {
                                        list_id: id.into(),
                                        revision: list.revision,
                                        plan_revision: node.plans.revision,
                                        list,
                                    }
                                });
                                Ok(answer)
                            })
                    }
                };
                let mut answer = match result {
                    Ok(answer) => answer,
                    Err(error) => json!({"error": error}),
                };
                answer["t"] = json!("plan.written");
                answer["agent"] = json!(agent);
                answer["id"] = line["id"].clone();
                self.answer(agent, answer);
            }
            "agent.request" => self.requested(agent, &line),
            "agent.question.escalated" | "agent.question.forwarded" => {
                self.question_hop(agent, &kind, &line);
            }
            "agent.question.observed" => {
                if let Some(id) = line["request"].as_u64()
                    && let Some(q) = self.state().questions.get_mut(&id)
                {
                    q.observed = true;
                }
            }
            "agent.call" => self.called(agent, &line),
            "agent.call.ended" => self.call_ended(&line),
            "agent.instance.collected"
            | "agent.instance.released"
            | "agent.instance.handle.collected" => self.instance(agent, &kind, &line),
            "agent.invocation" => self.invoked(agent, &line),
            "agent.invocation.ended" => self.invocation_ended(agent, &line),
            "agent.received" => self.received(&line),
            "agent.answered" => self.answered(&line),
            "agent.ended" => self.ended(&line),
            "agent.refused" => self.refused(&line),
            "agent.assigned" => {
                if let Some(id) = line["id"].as_u64()
                    && let Some(waiter) = self.state().assigning.remove(&id)
                {
                    let _ = waiter.send(line["request"].as_u64());
                }
            }
            "agent.progress" => self.progress(agent, &line),
            "agent.gone" => self.gone(agent),
            // A reply to a request the program made, which the program judges.
            "agent.reply" => {}
            _ => tracing::warn!("ignored a {kind} line from agent {agent:?}"),
        }
    }

    // -------------------------------------------------------------- launching

    /// Answer a spawn `parent`'s code asked for: a child launched, or why not.
    async fn spawn(self: Arc<Self>, parent: String, line: Value) -> bool {
        let ask = line["id"].clone();
        let answer = match self.launch(&parent, &line).await {
            // A root constructed in its kernel says its channels, which only the kernel knew.
            Ok((child, instance, channels)) => json!({
                "t": "spawned", "agent": parent, "id": ask, "child": child, "instance": instance,
                "requests_max": self.settings.limits.requests_max, "channels": channels,
            }),
            Err(refused) => json!({
                "t": "spawned", "agent": parent, "id": ask,
                "error": {"kind": refused.kind, "message": refused.message,
                          "failure": refused.failure},
            }),
        };
        let launched = answer["child"].is_string();
        self.answer(&parent, answer);
        launched
    }

    /// Launch the child `line` asks for under `parent`, and return its id, a
    /// root child's instance id, which its kernel gave it, and the channels of
    /// a root constructed in its kernel. The session's admission, the depth
    /// and `children-max` decide before anything is made, and the place it
    /// takes is its own from then on; anything that fails after gives it back,
    /// and leaves no child.
    async fn launch(
        self: &Arc<Self>,
        parent: &str,
        line: &Value,
    ) -> Result<(String, Option<u64>, Option<Value>), Refused> {
        let _launch = self
            .lifecycle
            .launch(parent)
            .await
            .map_err(|error| Refused::new("closed", error.to_string()))?;
        let limits = &self.settings.limits;
        // Made now, so a change the owner makes while the child launches -- it is in the roster
        // from here on -- is to the count it runs with.
        let model_requests =
            LimitConfig::of_launch(&line["model_requests"], &limits.model_requests)
                .map(|config| RequestLimit::new(&config))
                .map_err(|why| Refused::new("other", why))?;
        // A conversation its owner attaches, checked before anything is made. Its count of model
        // requests goes on from the conversation's, unless the launch names a limit of its own.
        let prepared = match &line["history"] {
            Value::Null => None,
            _ if parent != OWNER => {
                return Err(Refused::new(
                    "other",
                    "only the session's owner attaches a conversation to an agent it launches",
                ));
            }
            history => {
                let attached = |why: ImportError| {
                    Refused::new(
                        "other",
                        format!("the conversation could not be attached: {why}"),
                    )
                };
                let conversation = Conversation::from_json(history.clone()).map_err(attached)?;
                let prepared = History::prepare(&conversation).map_err(attached)?;
                if let Some(saved) = prepared.model_requests() {
                    if line["model_requests"].is_null() {
                        model_requests.restore(saved);
                    } else if line["resume_notice"].is_string() {
                        // A resume changes policy, not work already spent. Keep ordinary
                        // ConstructSpec::history's explicit fresh-count behavior unchanged.
                        let configured = model_requests.read();
                        let mut restored = saved.clone();
                        if !line["model_requests"]["limit"].is_null() {
                            restored.limit = configured.limit;
                        }
                        if !line["model_requests"]["warnings"].is_null() {
                            restored.warnings = configured.warnings;
                        }
                        restored.warned.clear();
                        model_requests.restore(&restored);
                    }
                }
                Some(prepared)
            }
        };
        let kind = match line["kind"].as_str() {
            Some("request") => ChildKind::Request,
            _ => ChildKind::Work,
        };
        let name = line["name"].as_str().unwrap_or_default().to_string();
        let mut invocations: Vec<InvocationId> = line["invocations"]
            .as_array()
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_u64)
                    .map(InvocationId::new)
                    .collect()
            })
            .unwrap_or_default();
        // Read before the state's lock: reading it takes the host's table lock, which the host
        // holds as it hands this registry a line, which takes the state's.
        let closing = self.lifecycle.closed();
        let (id, model, depth, lineage, started) = {
            let mut state = self.state();
            if let Some(by) = state.closed.clone().or(closing) {
                return Err(Refused::new(
                    "closed",
                    format!("the session is closing -- {by} -- so no child is launched"),
                ));
            }
            let Some(node) = state.agents.get(parent) else {
                return Err(Refused::new(
                    "other",
                    format!("agent {parent:?} is not one that may launch a child"),
                ));
            };
            // Decided under the lock a release marks its subtree under: a
            // child launched after that would be missed by the release, and
            // outlive the agent that launched it.
            if node
                .child
                .as_ref()
                .is_some_and(|c| matches!(c.life, Life::Released | Life::Wedged))
            {
                return Err(Refused::new(
                    "released",
                    format!("agent {parent:?} was released, so it launches no child"),
                ));
            }
            if node.depth >= limits.depth_max {
                return Err(Refused::new(
                    "limit",
                    format!(
                        "subagent-depth-max is {}, and this agent is at depth {}, so it cannot \
                         launch a child",
                        limits.depth_max, node.depth
                    ),
                ));
            }
            if state.resident() >= limits.children_max as usize {
                return Err(Refused::new(
                    "limit",
                    format!(
                        "children-max ({}) children are resident in this session; release one \
                         before launching another",
                        limits.children_max
                    ),
                ));
            }
            let model = line["model"]
                .as_str()
                .map_or_else(|| node.model.clone(), str::to_string);
            // The round of the parent's it is launched in, whose tree what it
            // spends is added to.
            let lineage = (node.slot.clone(), node.slot.current_round());
            if line["call"]["persistent"].as_bool() == Some(true) {
                // A resident is owned by its successive submissions, not its first caller's skill.
                invocations.clear();
            } else {
                invocations.extend(node.slot.attribution().invocations);
                invocations.sort();
                invocations.dedup();
            }
            // Where the parent's calls start now, which the child starts from
            // on the same alias, however the parent's calls move while it is
            // made.
            let started = node.slot.pin().launched();
            let depth = node.depth + 1;
            state.launched += 1;
            state.seq += 1;
            let launched = Snapshot::launching(state.seq);
            let id = format!("c{}", state.launched);
            state.agents.insert(
                id.clone(),
                Node {
                    plans: crate::agent::plans::Plans::default(),
                    pending_plan_projection: None,
                    parent: Some(parent.to_string()),
                    depth,
                    model: model.clone(),
                    slot: CallSlot::default().limited(model_requests.clone()),
                    history: None,
                    children: Vec::new(),
                    child: Some(ChildNode {
                        kind,
                        name: name.clone(),
                        class: class_of(line),
                        life: Life::Launching,
                        resident: true,
                        runner: None,
                        abort: None,
                        wake: Arc::new(Notify::new()),
                        delivered: BTreeMap::new(),
                        round: None,
                        round_submission: None,
                        advisory: false,
                        instance: line["instance"]["id"].as_u64(),
                        status: watch::Sender::new(launched),
                    }),
                    invocations,
                },
            );
            if let Some(node) = state.agents.get_mut(parent) {
                node.children.push(id.clone());
            }
            (id, model, depth, lineage, started)
        };
        match self
            .make(
                &id,
                &name,
                kind,
                &model,
                depth,
                lineage,
                started.as_ref(),
                parent,
                line,
                &model_requests,
                prepared,
            )
            .await
        {
            Ok((instance, channels)) => Ok((id, instance, channels)),
            Err(refused) => {
                // What it launched before it failed -- a root's constructor runs in its kernel
                // and may launch agents -- is released with it, under the one lock: it is marked,
                // so a launch it asked for and that has not begun never does, and so is each it
                // launched and still holds, with everything below. One its code released already
                // is passed over.
                let (launched, subtree) = {
                    let mut state = self.state();
                    // No runner will ever take this root's queued host rounds. Retire them
                    // before removing the node, including requests queued during construction.
                    state.host_rounds.remove(&id);
                    if let Some(child) = state.child_mut(&id) {
                        child.life = Life::Released;
                    }
                    // Given up before its first round, as a release while launching is.
                    state.say(&id, |_| Some(AgentState::Cancelled));
                    let launched: Vec<String> = state
                        .agents
                        .get(&id)
                        .into_iter()
                        .flat_map(|node| &node.children)
                        .filter(|child| !state.released(child))
                        .cloned()
                        .collect();
                    let subtree = state.mark_released(&launched);
                    (launched, subtree)
                };
                if !subtree.is_empty() {
                    self.end_released(&id, &launched, subtree).await;
                }
                let mut state = self.state();
                state.agents.remove(&id);
                if let Some(node) = state.agents.get_mut(parent) {
                    node.children.retain(|child| *child != id);
                }
                Err(refused)
            }
        }
    }

    /// Make child `id`: resolve its model, open its kernel, build it, and
    /// start its runner. A root the owner asked to have constructed in its
    /// kernel is constructed there first, and made of what the kernel answers.
    #[allow(clippy::too_many_arguments)]
    async fn make(
        self: &Arc<Self>,
        id: &str,
        name: &str,
        kind: ChildKind,
        model: &str,
        depth: u32,
        lineage: (CallSlot, Option<u32>),
        launched: Option<&Launched>,
        parent: &str,
        line: &Value,
        model_requests: &RequestLimit,
        prepared: Option<Prepared>,
    ) -> Result<(Option<u64>, Option<Value>), Refused> {
        let settings = &self.settings;
        let construct = line
            .get("construct")
            .filter(|construct| construct.is_object());
        // A root child with no model named, in a configuration with no
        // `default-model`, has none, which resolving says. A root the owner
        // constructs runs on the model it named, which no `[agents.<name>]`
        // profile changes.
        let mut resolved = resolve::resolve_agent(
            &settings.config,
            settings.agent.as_deref().filter(|_| construct.is_none()),
            Some(model).filter(|model| !model.is_empty()),
            &*settings.secrets,
        )
        .map_err(|e| match e {
            AgentError::Resolve(LlmResolveError::UnknownModel { .. }) => {
                Refused::new("model", e.to_string())
            }
            // A root child's, whose program named none.
            AgentError::Resolve(LlmResolveError::MissingModel) => Refused::new(
                "model",
                "no model was named with model=, and the configuration sets no default-model",
            ),
            e => Refused::new("other", e.to_string()),
        })?;
        settings.windows.fill(&mut resolved.candidates).await;
        // The tool limits come with the session's agent; its preamble does not
        // (0003-30's fork 1): what a child needs, its parent's prompt says.
        resolved.preamble = None;
        let handle = self.interpreter.for_agent(id);
        // A root constructed in its kernel is made of what the kernel says of it, as a spawn's
        // line says it of any other instance.
        let constructed = match construct {
            Some(construct) => {
                let mut line = line.clone();
                if let Value::Object(declared) =
                    self.construct(id, name, model, &handle, construct).await?
                {
                    for (key, value) in declared {
                        line[key] = value;
                    }
                }
                Some(line)
            }
            None => None,
        };
        let line = constructed.as_ref().unwrap_or(line);
        let inputs = briefs(&line["manifest"]);
        // The facilities it was given, and of each what its instructions say; none for a child
        // whose view is the session's.
        let mut given = given(&line["facilities"]);
        let facilities: Option<Vec<FacilityBrief>> = given
            .as_ref()
            .map(|given| given.iter().map(|given| given.brief.clone()).collect());
        // A channel it holds is told of in its channels' manifest, and not again among them.
        if let Some(given) = &mut given {
            given.retain(|given| given.brief.kind != FacilityKind::Channel);
        }
        let channels = channel_texts(&line["channels"]);
        // The sections its class contributed to its instructions, each a title and a text.
        let sections: Vec<(&str, &str)> = line["contributions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|section| {
                (
                    section["title"].as_str().unwrap_or_default(),
                    section["text"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        let minted = match constructed {
            // Opened already, and its instance's id said with the rest.
            Some(_) => line["instance"]["id"].as_u64(),
            None => handle
                .open_child(
                    id,
                    json!({
                        "kind": if kind == ChildKind::Request { "request" } else { "work" },
                        "spawn": line["id"],
                        "requests_max": settings.limits.requests_max,
                        // A root child's, which the program described.
                        "root": line["root"],
                    }),
                )
                .await
                .map_err(|e| self.not_opened(e))?,
        };
        let events = handle.events().clone();
        let briefed: Vec<ChannelBrief> = channels
            .iter()
            .map(|channel| ChannelBrief {
                name: channel.name.clone(),
                request: channel.request_type.clone(),
                reply: channel.reply_type.clone(),
            })
            .collect();
        events.emit(Payload::AgentSpawned {
            name: name.to_string(),
            parent: Subject::agent(parent).to_string(),
            kind,
            model: model.to_string(),
            depth,
            inputs: inputs.clone(),
            facilities: facilities.clone(),
            channels: briefed.clone(),
        });
        // An agent class instance's child, which has a round of its own as it launches: a root
        // child's instance has the id its kernel gave it, which no other has.
        let instance = minted.or(line["instance"]["id"].as_u64());
        // Whether its kernel has the instance as `self`, as an instance an agent's code
        // constructed says; one a host program constructed stays in the program.
        let has_self = line["instance"]["self"].as_bool().unwrap_or(false);
        let aliases: Vec<&str> = line["instance"]["aliases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        // A root's parent is the session's owner, and no agent's code made it.
        let rooted = parent == OWNER;
        let call = &line["call"];
        let brief = match kind {
            ChildKind::Work if call.is_object() => ChildBrief::Call {
                persistent: call["persistent"].as_bool().unwrap_or(false),
                signature: call["signature"].as_str().unwrap_or_default(),
                result_type: call["result"]["type"].as_str().unwrap_or_default(),
                schema: call["result"]["schema"].as_str().unwrap_or_default(),
            },
            ChildKind::Request if instance.is_some() => ChildBrief::Instance {
                channels: &channels,
                own: has_self.then(|| {
                    let qualname = line["instance"]["qualname"].as_str().unwrap_or_default();
                    (qualname, &aliases[..])
                }),
                sections: &sections,
                root: rooted,
                // The skills are the owner-constructed root's alone: the application's primary,
                // constructed in its own kernel.
                skills: if constructed.is_some() {
                    &settings.skills
                } else {
                    &[]
                },
            },
            ChildKind::Request => ChildBrief::Request(&channels),
            _ => ChildBrief::Work,
        };
        // Made first, so an object injected meanwhile is announced, if also in the orientation.
        // A child given facilities is told of none: what is injected later is not among them.
        let announcer = Announcer::of_requests(
            {
                let weak = Arc::downgrade(self);
                let child = id.to_string();
                Arc::new(move || {
                    weak.upgrade()
                        .map(|inner| inner.counts(&child))
                        .unwrap_or_default()
                })
            },
            if given.is_some() {
                Injected::default()
            } else {
                self.injected.clone()
            },
        );
        let bindings = [settings.bindings.clone(), self.injected.briefs()].concat();
        for facility in given.iter_mut().flatten() {
            let target = facility.brief.target.as_ref();
            facility.serialize = target
                .is_some_and(|target| bindings.iter().any(|b| &b.name == target && b.serialize));
            facility.mcp = facility.brief.kind == FacilityKind::Service
                && target.is_some_and(|target| {
                    settings
                        .services
                        .iter()
                        .any(|s| &s.name == target && s.kind == ServiceKind::Mcp)
                });
        }
        let view = given.as_deref().map_or(
            View::Session {
                bindings: &bindings,
                services: &settings.services,
            },
            View::Given,
        );
        let preamble = orientation::child_preamble(
            settings.workspace.as_deref(),
            view,
            Window::DEFAULT,
            line["prompt"].as_str().unwrap_or_default(),
            &inputs,
            &brief,
            &settings.channels.manifest_of(id),
        );
        // Where its calls start: where the conversation it is attached to says,
        // or, on its parent's alias, where its parent's started as it launched.
        let pin = Pin::new(
            &resolved,
            prepared.as_ref().and_then(Prepared::selection),
            launched,
        );
        let slot = CallSlot::new(self.ledger.clone(), events, Some(lineage))
            .limited(model_requests.clone())
            .pinned(pin);
        let weak = Arc::downgrade(self);
        let child = id.to_string();
        let quiet: Quiet =
            Arc::new(move || weak.upgrade().and_then(|inner| inner.quiet(&child, kind)));
        let agent = match Agent::build_child(
            &resolved,
            handle,
            &settings.container,
            preamble,
            slot.clone(),
            announcer,
            quiet,
            Arc::clone(&self.lifecycle),
            line["resume_notice"].as_str().map(str::to_string),
        ) {
            Ok(agent) => agent,
            Err(e) => {
                let _ = self.interpreter.end(id, WEDGE_WAIT).await;
                return Err(Refused::new("other", e.to_string()));
            }
        };
        if let Some(attached) = prepared {
            agent.attach(attached);
        }
        let refused = {
            let mut state = self.state();
            let state = &mut *state;
            let Some(node) = state.agents.get_mut(id) else {
                return Err(Refused::new("other", "the child was ended as it launched"));
            };
            agent
                .history
                .publish_plans(node.pending_plan_projection.as_deref())
                .map_err(|error| Refused::new("other", error))?;
            node.pending_plan_projection = None;
            slot.attribute(None, node.invocations.clone());
            node.slot = slot;
            node.history = Some(agent.history.clone());
            let Some(child) = node.child.as_mut() else {
                return Err(Refused::new("other", "the child was ended as it launched"));
            };
            // A root child's instance the close has said is released never starts, nor one the
            // close came to first.
            let owned = (parent == OWNER).then(|| state.owned.entry(id.to_string()).or_default());
            // Its parent may have been released while this launched it,
            // leaving it to this to end.
            if child.life == Life::Released {
                Some(Refused::new(
                    "released",
                    "the agent launching it was released",
                ))
            } else if owned
                .as_ref()
                .is_some_and(|owned| owned.released || state.closed.is_some())
            {
                Some(Refused::new(
                    "closed",
                    "the session closed as the child launched",
                ))
            } else {
                if let Some(owned) = owned {
                    owned.started = true;
                    owned.instance = instance;
                }
                // A root constructed in its kernel is the class the kernel declared.
                if constructed.is_some() {
                    child.class = class_of(line).or(child.class.take());
                }
                if let Some(instance) = instance {
                    // Once nothing can refuse the launch, and before the runner can say the
                    // child is ready.
                    self.events_of(id).emit(Payload::AgentInstanceStarted {
                        instance: AgentInstanceId::new(instance),
                        parent: Subject::agent(parent).to_string(),
                        module: text(&line["instance"]["module"]),
                        qualname: text(&line["instance"]["qualname"]),
                        digest: line["instance"]["digest"].as_str().map(str::to_string),
                        inputs,
                        facilities,
                        channels: briefed,
                        contributions: sections
                            .iter()
                            .map(|(title, text)| ContributionBrief {
                                title: title.to_string(),
                                length: text.len(),
                            })
                            .collect(),
                        has_self,
                    });
                }
                child.life = Life::Idle;
                let runner = tokio::spawn(runner::run(
                    Arc::downgrade(self),
                    id.to_string(),
                    kind,
                    agent,
                    Arc::clone(&child.wake),
                    instance,
                    // A root begins the task its class's contributions carry in its first round.
                    rooted && !sections.is_empty(),
                ));
                child.abort = Some(runner.abort_handle());
                child.runner = Some(runner);
                None
            }
        };
        if let Some(refused) = refused {
            self.interpreter.end(id, WEDGE_WAIT).await;
            return Err(refused);
        }
        Ok((
            minted,
            constructed.is_some().then(|| line["channels"].clone()),
        ))
    }

    /// Why a child's kernel did not open: a root child's opens only while the
    /// session does.
    fn not_opened(&self, e: InterpreterError) -> Refused {
        Refused::new(
            if self.closed() { "closed" } else { "other" },
            e.to_string(),
        )
    }

    /// Construct, in a kernel opened for root `id`, the instance `construct`
    /// asks for -- `class`, `module:qualname`; `args`; `aliases` -- on
    /// `model`, and return what the kernel says the child is made of. One
    /// that fails, or that the session's close comes to first, ends the
    /// kernel and is recorded, and no model is called.
    async fn construct(
        &self,
        id: &str,
        name: &str,
        model: &str,
        handle: &Interpreter,
        construct: &Value,
    ) -> Result<Value, Refused> {
        handle
            .open_child(
                id,
                json!({
                    "kind": "request", "construct": name, "model": model,
                    "requests_max": self.settings.limits.requests_max,
                }),
            )
            .await
            .map_err(|e| self.not_opened(e))?;
        // The interpreter's close answers a construction it comes to, `closing`; one the
        // interpreter's exit comes to is answered here the same way.
        let failure = match handle.construct(construct).await {
            Ok(Ok(declared)) => return Ok(declared),
            Ok(Err(failure)) => failure,
            Err(e) => ImportFailure {
                code: "closing".to_string(),
                message: format!("the session ended before it was constructed: {e}"),
                traceback: String::new(),
            },
        };
        self.interpreter.end(id, WEDGE_WAIT).await;
        let class = text(&construct["class"]);
        let (module, qualname) = class.split_once(':').unwrap_or((&class, ""));
        self.interpreter
            .events()
            .emit(Payload::AgentConstructFailed {
                class: class.clone(),
                module: module.to_string(),
                qualname: qualname.to_string(),
                code: failure.code.clone(),
                reason: failure.reason(),
            });
        Err(Refused {
            kind: if failure.code == "closing" {
                "closed"
            } else {
                "construct"
            },
            message: failure.message.clone(),
            failure: Some(failure),
        })
    }

    // -------------------------------------------------------------- requests

    fn requested(&self, sender: &str, line: &Value) {
        let _admission = self.lifecycle.cut_admission();
        let Some(id) = line["request"].as_u64() else {
            return;
        };
        if let Some(ask) = line["ask"].as_u64() {
            self.state().owner_requests.insert(ask, id);
        }
        let child = text(&line["child"]);
        let channel = line["channel"].as_str().map(str::to_string);
        let submission = channel.is_none().then(|| Submission {
            inputs: briefs(&line["manifest"]),
            result_type: text(&line["result"]["type"]),
            schema: text(&line["result"]["schema"]),
        });
        if line["question"].as_bool() == Some(true) {
            let chain: Vec<String> =
                serde_json::from_value(line["chain"].clone()).unwrap_or_default();
            self.state().questions.insert(
                id,
                ChildQuestion {
                    sender: sender.to_string(),
                    delegated: false,
                    ended: false,
                    observed: false,
                },
            );
            self.events_of(sender).emit(Payload::QuestionAsked {
                request: AgentRequestId::new(id),
                question: self
                    .settings
                    .channels
                    .name_question(id, line["question_name"].as_str()),
                body: line["body"].as_str().unwrap_or_default().to_string(),
                chain,
            });
        }
        let mut invocations = self
            .state()
            .agents
            .get(sender)
            .map(|node| node.slot.attribution().invocations)
            .unwrap_or_default();
        invocations.extend(
            line["invocations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64)
                .map(InvocationId::new),
        );
        invocations.sort();
        invocations.dedup();
        let early = self.state().record(
            id,
            Record {
                child: child.clone(),
                sender: sender.to_string(),
                external: line["external"].is_object(),
                channel: channel.clone(),
                state: if submission.is_some() {
                    Req::Queued
                } else {
                    Req::Unread
                },
                attempts: 0,
                rounds: Vec::new(),
                submission,
                invocations,
            },
        );
        // An external channel's request names its sender as the backend gave it.
        let sender = match line["external"].is_object() {
            true => text(&line["sender"]),
            false => Subject::agent(sender).to_string(),
        };
        self.events_of(&child).emit(Payload::AgentRequestSent {
            request: AgentRequestId::new(id),
            channel,
            sender,
            body: line["body"].as_str().unwrap_or_default().to_string(),
            attempts_max: line["attempts"].as_u64().unwrap_or_default() as u32,
        });
        // Its end came first: heard now, after the request it ends.
        if let Some(ended) = early {
            self.ended_guarded(&ended);
        }
    }

    fn question_hop(&self, agent: &str, kind: &str, line: &Value) {
        let (Some(id), Some(hop)) = (line["request"].as_u64(), line["hop"].as_u64()) else {
            return;
        };
        if let Some(q) = self.state().questions.get_mut(&id) {
            q.delegated = true;
        }
        let hop_request = AgentRequestId::new(hop);
        let (question, hop) = (
            self.settings.channels.question_id(id),
            self.settings
                .channels
                .name_question(hop, line["question_name"].as_str()),
        );
        let target = text(&line["target"]);
        let chain = serde_json::from_value(line["chain"].clone()).unwrap_or_default();
        self.events_of(agent).emit(if kind.ends_with("escalated") {
            Payload::QuestionEscalated {
                question,
                hop,
                hop_request,
                target,
                chain,
            }
        } else {
            Payload::QuestionForwarded {
                question,
                hop,
                hop_request,
                target,
                chain,
            }
        });
    }

    /// A typed call `caller`'s code made -- `@outrig.agent`'s -- whose child
    /// the line names: recorded under the child, with the declaration's name
    /// and digest, ahead of its submission's events.
    fn called(&self, caller: &str, line: &Value) {
        let Some(id) = line["request"].as_u64() else {
            return;
        };
        self.events_of(&text(&line["child"]))
            .emit(Payload::AgentCallStarted {
                request: AgentRequestId::new(id),
                parent: Subject::agent(caller).to_string(),
                module: text(&line["module"]),
                qualname: text(&line["qualname"]),
                digest: line["digest"].as_str().map(str::to_string),
                invocation: line["invocation"].as_u64().map(InvocationId::new),
            });
    }

    /// The call ended: its outcome, its own submission's model spend (not earlier calls on a
    /// resident child), and what it was accepted with.
    fn call_ended(&self, line: &Value) {
        let Some(id) = line["request"].as_u64() else {
            return;
        };
        let child = text(&line["child"]);
        let events = self.events_of(&child);
        let outcome = RequestEnd::named(line["outcome"].as_str().unwrap_or_default());
        let invocation = line["invocation"].as_u64().map(InvocationId::new);
        let value = line["value"].as_str().map(str::to_string);
        self.ledger
            .when_settled(self.ledger.for_submission(id), move |usage| {
                events.emit(Payload::AgentCallEnded {
                    request: AgentRequestId::new(id),
                    outcome,
                    usage,
                    invocation,
                    value,
                });
            });
    }

    /// What an agent class's instance says of itself, `kind`: it was collected,
    /// one of its handles was, or it released its child -- which settled what
    /// the release or the close ended on it, and spent what every model
    /// request the child made used. Recorded under the child.
    fn instance(&self, agent: &str, kind: &str, line: &Value) {
        let Some(id) = line["instance"].as_u64() else {
            return;
        };
        let (instance, child) = (AgentInstanceId::new(id), text(&line["child"]));
        // A root child's release, which the program and the close may each say: recorded once,
        // and not for an instance that never started, which the close kept from starting.
        if agent == OWNER && kind == "agent.instance.released" {
            let mut state = self.state();
            let owned = state.owned.entry(child.clone()).or_default();
            if std::mem::replace(&mut owned.released, true) || !owned.started {
                return;
            }
        }
        let payload = match kind {
            "agent.instance.collected" => Payload::AgentInstanceCollected { instance },
            "agent.instance.handle.collected" => Payload::AgentInstanceHandleCollected {
                instance,
                request: AgentRequestId::new(line["request"].as_u64().unwrap_or_default()),
            },
            _ => {
                let (requests, attempts) = {
                    let state = self.state();
                    let requests = state
                        .requests
                        .iter()
                        .filter(|(_, record)| {
                            record.child == child
                                && matches!(
                                    record.state,
                                    Req::Ended(RequestEnd::Released | RequestEnd::Closed)
                                )
                        })
                        .map(|(id, _)| AgentRequestId::new(*id))
                        .collect();
                    let attempts = state
                        .agents
                        .get(&child)
                        .map(|node| node.slot.attempts())
                        .unwrap_or_default();
                    (requests, attempts)
                };
                Payload::AgentInstanceReleased {
                    instance,
                    how: match line["how"].as_str() {
                        Some("async_with") => InstanceRelease::AsyncWith,
                        Some("collected") => InstanceRelease::Collected,
                        Some("closing") => InstanceRelease::Closing,
                        _ => InstanceRelease::Explicit,
                    },
                    requests,
                    usage: self.ledger.total(&attempts),
                }
            }
        };
        self.events_of(&child).emit(payload);
    }

    /// `agent`'s code is calling a skill's entry through
    /// `outrig.skills.invoke`.
    fn invoked(&self, agent: &str, line: &Value) {
        let Some(id) = line["invocation"].as_u64() else {
            return;
        };
        let call = line["call"].as_u64().map(AgentRequestId::new);
        let bindings = line["bindings"]
            .as_array()
            .map(|names| names.iter().map(text).collect())
            .unwrap_or_default();
        self.events_of(agent).emit(Payload::SkillInvocationStarted {
            invocation: InvocationId::new(id),
            skill: text(&line["skill"]),
            source: text(&line["source"]),
            digest: text(&line["digest"]),
            params: line["params"].as_str().map(str::to_string),
            by: if call.is_some() {
                ParamsBy::Parser
            } else {
                ParamsBy::Caller
            },
            call,
            bindings,
        });
    }

    /// The entry an invocation of `agent`'s called has ended: how, and what
    /// the children made inside the invocation spent.
    fn invocation_ended(&self, agent: &str, line: &Value) {
        let Some(id) = line["invocation"].as_u64() else {
            return;
        };
        let invocation = InvocationId::new(id);
        let outcome = match line["outcome"].as_str() {
            Some("returned") => InvocationEnd::Returned,
            Some("raised") => InvocationEnd::Raised,
            _ => InvocationEnd::Cancelled,
        };
        let duration = line["duration"]
            .as_f64()
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or_default();
        let events = self.events_of(agent);
        let result = line["result"].as_str().map(str::to_string);
        let exception = line["exception"].as_str().map(str::to_string);
        self.ledger
            .when_settled(self.ledger.for_invocation(invocation), move |usage| {
                events.emit(Payload::SkillInvocationFinished {
                    invocation,
                    outcome,
                    duration,
                    result,
                    exception,
                    usage,
                });
            });
    }

    fn received(&self, line: &Value) {
        let Some(id) = line["request"].as_u64() else {
            return;
        };
        let mut state = self.state();
        let Some(record) = state.requests.get_mut(&id) else {
            return;
        };
        let starts = matches!(record.state, Req::Queued) && record.submission.is_some();
        if matches!(record.state, Req::Queued | Req::Unread) {
            record.state = Req::Received(Instant::now());
        }
        let child = record.child.clone();
        let invocations = record.invocations.clone();
        if starts && let Some(node) = state.agents.get(&child) {
            let mut invocations = invocations;
            invocations.extend(node.invocations.iter().copied());
            invocations.sort();
            invocations.dedup();
            node.slot.attribute(Some(id), invocations);
        }
        let round = state.child(&child).and_then(|node| node.round);
        if let Some(node) = state.child(&child) {
            node.wake.notify_one();
        }
        drop(state);
        self.events_of(&child).emit(Payload::AgentRequestReceived {
            request: AgentRequestId::new(id),
            round,
        });
    }

    fn answered(&self, line: &Value) {
        let (Some(id), Some(attempt)) = (line["request"].as_u64(), line["attempt"].as_u64()) else {
            return;
        };
        let child = {
            let mut state = self.state();
            let Some(record) = state.requests.get_mut(&id) else {
                return;
            };
            record.attempts = attempt as u32;
            record.child.clone()
        };
        let events = self.events_of(&child);
        let request = AgentRequestId::new(id);
        events.emit(Payload::AgentRequestReplied {
            request,
            attempt: attempt as u32,
            value: line["value"].as_str().unwrap_or_default().to_string(),
        });
        let problems: Vec<String> = line["problems"]
            .as_array()
            .into_iter()
            .flatten()
            .map(text)
            .collect();
        if !problems.is_empty() {
            events.emit(Payload::AgentRequestInvalid {
                request,
                attempt: attempt as u32,
                problems,
            });
        }
    }

    fn ended(&self, line: &Value) {
        let _admission = self.lifecycle.cut_admission();
        self.ended_guarded(line);
    }

    fn ended_guarded(&self, line: &Value) {
        if let Some(ask) = line["ask"].as_u64() {
            self.state().pending_owner.remove(&ask);
        }
        let Some(id) = line["request"].as_u64() else {
            return;
        };
        let outcome = RequestEnd::named(line["outcome"].as_str().unwrap_or_default());
        let (child, attempts, rounds, asker) = {
            let mut state = self.state();
            let Some(record) = state.requests.get_mut(&id) else {
                state.ended_early(id, line);
                return;
            };
            // Told again, for a settle sent again: it ended once.
            if matches!(record.state, Req::Ended(_)) {
                return;
            }
            record.state = Req::Ended(outcome);
            let ended = (record.child.clone(), record.attempts, record.rounds.clone());
            if let Some(node) = state.agents.get(&ended.0)
                && node.slot.attribution().submission == Some(id)
            {
                // Attempts already sent keep their origin even if their response arrives later.
                node.slot.attribute(None, node.invocations.clone());
            }
            let asker = state.questions.get_mut(&id).map(|q| {
                q.ended = true;
                q.sender.clone()
            });
            // Publish every part of the scheduling predicate before either runner wakes.
            for agent in std::iter::once(ended.0.as_str()).chain(asker.as_deref()) {
                if let Some(node) = state.child(agent) {
                    node.wake.notify_one();
                }
            }
            (ended.0, ended.1, ended.2, asker)
        };
        if let Some(asker) = asker {
            let question = self.settings.channels.question_id(id);
            let event = match outcome {
                RequestEnd::Accepted => Payload::QuestionAnswered {
                    question,
                    answer: line.get("answer").filter(|v| !v.is_null()).cloned(),
                },
                RequestEnd::Failed | RequestEnd::Rejected => Payload::QuestionDeclined {
                    question,
                    reason: line["message"].as_str().unwrap_or_default().to_string(),
                },
                _ => Payload::QuestionCancelled {
                    question,
                    reason: line["outcome"].as_str().unwrap_or_default().to_string(),
                },
            };
            self.events_of(&asker).emit(event);
        }
        let events = self.events_of(&child);
        let request = AgentRequestId::new(id);
        match outcome {
            // Only the host's own cancel, and a channel's close, says why.
            RequestEnd::Cancelled => {
                let reason = line["message"].as_str().map(str::to_string);
                let by = match line["by"].as_str() {
                    Some(by) => by,
                    None if reason.is_none() => "sender",
                    None => "host",
                };
                events.emit(Payload::AgentRequestCancelled {
                    request,
                    received: line["received"].as_bool().unwrap_or_default(),
                    by: by.to_string(),
                    reason,
                })
            }
            RequestEnd::Failed => events.emit(Payload::AgentRequestFailed {
                request,
                message: line["message"].as_str().unwrap_or_default().to_string(),
            }),
            _ => {}
        }
        events.emit(Payload::AgentRequestEnded {
            request,
            outcome,
            attempts,
            rounds,
            cause: line["cause"].as_str().map(str::to_string),
        });
        if outcome == RequestEnd::Suspended && !line["external"].is_object() {
            events.emit(Payload::ContinuationDisposition {
                kind: "request".into(),
                id: id.to_string(),
                disposition: "suspended".into(),
            });
        }
        if child == crate::python::host::PRIMARY {
            self.primary_ended.notify_one();
        }
    }

    /// Wait for a request end, with the runner's retry bound supplied by its caller.
    pub(crate) async fn primary_ended(&self) {
        self.primary_ended.notified().await;
    }

    fn refused(&self, line: &Value) {
        let _admission = self.lifecycle.cut_admission();
        self.refused_guarded(line);
    }

    fn refused_guarded(&self, line: &Value) {
        if let Some(ask) = line["ask"].as_u64() {
            self.state().pending_owner.remove(&ask);
        }
        let Some(id) = line["request"].as_u64() else {
            return;
        };
        let Some(child) = self.state().requests.get(&id).map(|r| r.child.clone()) else {
            return;
        };
        self.events_of(&child).emit(Payload::AgentRequestRefused {
            request: AgentRequestId::new(id),
            ended: RequestEnd::named(line["ended"].as_str().unwrap_or_default()),
        });
    }

    /// Progress a work child sent on the submission it works on, which its
    /// sender reads.
    fn progress(&self, child: &str, line: &Value) {
        let Some(id) = line["request"].as_u64() else {
            return;
        };
        self.events_of(child)
            .emit_with(|| Payload::AgentRequestProgress {
                request: AgentRequestId::new(id),
                body: line["body"].as_str().unwrap_or_default().to_string(),
            });
    }

    // -------------------------------------------------------------- what the runner asks

    /// What `child` holds open, as the rule for its rounds compares it. A
    /// work child holds one submission at a time: the one it took, or else
    /// the next waiting.
    pub(crate) fn summary(&self, child: &str, kind: ChildKind) -> Summary {
        self.state().summary(child, kind)
    }

    /// End the accepted submission's round before assigning another, even with queued work.
    /// Questions and advisory rounds have no submission; an earlier acceptance cannot end them.
    fn quiet(&self, child: &str, kind: ChildKind) -> Option<RoundStop> {
        let state = self.state();
        if kind == ChildKind::Work
            && let Some(id) = state.child(child).and_then(|node| node.round_submission)
            && state
                .requests
                .get(&id)
                .is_some_and(|record| record.state == Req::Ended(RequestEnd::Accepted))
        {
            return Some(RoundStop::Accepted { submission: id });
        }
        state.released(child).then_some(RoundStop::Released)
    }

    pub(crate) fn round_submission(&self, child: &str, submission: Option<u64>) {
        if let Some(node) = self.state().child_mut(child) {
            node.round_submission = submission;
        }
    }

    /// Whether `child` was released: its runner has no round to open.
    pub(crate) fn released(&self, child: &str) -> bool {
        self.state().released(child)
    }

    /// The requests waiting unread on each of `child`'s channels, and every
    /// one ever delivered there -- and the same of the external channels it
    /// holds whose arrivals are announced: what its announcer counts.
    pub(crate) fn counts(&self, child: &str) -> Counted {
        let mut channels = self.request_counts(child);
        channels.extend(self.settings.channels.counts_of(child));
        channels
    }

    /// [`Inner::counts`] of `child`'s request channels alone.
    fn request_counts(&self, child: &str) -> Counted {
        let state = self.state();
        let mut channels: Counted = state
            .child(child)
            .map(|node| {
                node.delivered
                    .iter()
                    .map(|(channel, delivered)| {
                        (
                            channel.clone(),
                            Counts {
                                pending: 0,
                                delivered: *delivered,
                                requests: true,
                                restored: Vec::new(),
                                restored_omitted: 0,
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_else(|| {
                // A harness-built primary has no ChildNode to count deliveries in.
                // Its external requests have the same records, retained after their ends.
                let mut channels = Counted::new();
                for record in state
                    .requests
                    .values()
                    .filter(|record| record.child == child)
                {
                    if let Some(channel) = &record.channel {
                        let counts = channels.entry(channel.clone()).or_insert(Counts {
                            pending: 0,
                            delivered: 0,
                            requests: true,
                            restored: Vec::new(),
                            restored_omitted: 0,
                        });
                        counts.delivered += 1;
                    }
                }
                channels
            });
        // A work child has no declared request channels, but can owe its own children answers.
        let delivered = state
            .requests
            .values()
            .filter(|r| r.child == child && r.channel.as_deref() == Some("__child_questions"))
            .count() as u64;
        if delivered > 0 {
            channels.insert(
                "__child_questions".to_string(),
                Counts {
                    pending: 0,
                    delivered,
                    requests: true,
                    restored: Vec::new(),
                    restored_omitted: 0,
                },
            );
        }
        for record in state
            .requests
            .values()
            .filter(|record| record.child == child && record.state == Req::Unread)
        {
            if let Some(channel) = &record.channel
                && let Some(counts) = channels.get_mut(channel)
            {
                counts.pending += 1;
            }
        }
        let ended = state
            .questions
            .values()
            .filter(|q| q.sender == child && q.ended)
            .count() as u64;
        let unread = state
            .questions
            .values()
            .filter(|q| q.sender == child && q.ended && !q.observed)
            .count();
        if ended > 0 {
            channels.insert(
                crate::harness::QUESTION_CHANNEL.to_string(),
                Counts {
                    pending: unread,
                    delivered: ended,
                    requests: false,
                    restored: Vec::new(),
                    restored_omitted: 0,
                },
            );
        }
        channels
    }

    /// Each request `child` took and has not answered: its id, its channel,
    /// and how long ago it was taken.
    pub(crate) fn taken(&self, child: &str) -> Vec<(u64, String, Duration)> {
        let state = self.state();
        let live = state.summary(child, ChildKind::Request);
        state
            .requests
            .iter()
            .filter(|(id, record)| record.child == child && live.taken.contains(id))
            .filter_map(|(id, record)| match (record.state, &record.channel) {
                (Req::Received(at), Some(channel)) => Some((*id, channel.clone(), at.elapsed())),
                _ => None,
            })
            .collect()
    }

    /// The deliberate sends `child`'s round `round` made on the external
    /// channels it holds.
    pub(crate) fn sends_in(&self, child: &str, round: u32) -> Vec<RoundSend> {
        self.settings.channels.sends_in(child, round)
    }

    /// Each of `child`'s channels with a request waiting unread.
    pub(crate) fn unread_on(&self, child: &str) -> Vec<String> {
        self.request_counts(child)
            .into_iter()
            .filter(|(_, counts)| counts.pending > 0)
            .map(|(channel, _)| channel)
            .collect()
    }

    /// One lock-consistent view of runnable work, question obligations, and resumptions.
    pub(crate) fn scheduling(&self, child: &str, kind: ChildKind) -> (Summary, bool, usize) {
        let state = self.state();
        let live = state.summary(child, kind);
        let answering = live
            .held()
            .iter()
            .any(|id| state.questions.contains_key(id));
        let resumed = state
            .questions
            .iter()
            .filter(|(id, q)| {
                q.ended
                    && (q.sender == child
                        || state.requests.get(id).is_some_and(|r| r.child == child))
            })
            .count();
        (live, answering, resumed)
    }

    /// The submission request `id` is.
    pub(crate) fn submission(&self, id: u64) -> Option<Submission> {
        self.state().requests.get(&id)?.submission.clone()
    }

    /// Every request open on `child`.
    pub(crate) fn open(&self, child: &str) -> Vec<u64> {
        self.state()
            .requests
            .iter()
            .filter(|(_, record)| record.child == child && !matches!(record.state, Req::Ended(_)))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Give work child `child` the next submission waiting for it; which it
    /// was, or `None` when none was.
    pub(crate) async fn assign(&self, child: &str) -> Option<u64> {
        let (waiter, answer) = oneshot::channel();
        let id = {
            let mut state = self.state();
            state.assigns += 1;
            let id = state.assigns;
            state.assigning.insert(id, waiter);
            id
        };
        self.interpreter
            .tell(json!({"t": "assign", "agent": child, "id": id}));
        let assigned = tokio::time::timeout(ASSIGN_WAIT, answer).await;
        self.state().assigning.remove(&id);
        assigned.ok().and_then(Result::ok).flatten()
    }

    /// Round `round` of `child`'s opens: every request open on it now spans
    /// it, and so does one made while it runs. Whether it did: a released
    /// child's does not, and its runner is over.
    pub(crate) fn round_opened(&self, child: &str, round: u32) -> bool {
        let opened = self.state().open_round(child, round);
        if opened {
            self.tell_life(child);
        }
        opened
    }

    /// Advisory rounds have no requests attributed to them, whether their model answers or not.
    pub(crate) fn advisory_opened(&self, child: &str, round: u32) -> bool {
        let opened = self.state().open_round_with(child, round, true);
        if opened {
            self.tell_life(child);
        }
        opened
    }

    /// `child`'s round has ended, with `facts` when it ended with a reply,
    /// which a root keeps for its owner to read; no other child's are read.
    /// Whether it is idle is said only once its runner waits, so a round that
    /// follows at once is never seen apart from the one before.
    pub(crate) fn round_ended(&self, child: &str, facts: Option<RoundFacts>) {
        let mut state = self.state();
        let Some(node) = state.agents.get_mut(child) else {
            return;
        };
        let rooted = node.parent.as_deref() == Some(OWNER);
        let Some(child) = node.child.as_mut() else {
            return;
        };
        child.round = None;
        child.round_submission = None;
        child.advisory = false;
        if let Some(facts) = facts.filter(|_| rooted) {
            child.status.send_modify(|snapshot| snapshot.keep(facts));
        }
    }

    /// `child`'s runner found its model-request count at its `limit`, `spent`,
    /// the latest round it opened `round`: say so to its readers and to its
    /// parent, before what it holds is ended for it, so a request ended
    /// `limit` reads the child `limit-reached`.
    pub(crate) fn limit_reached(&self, child: &str, spent: u32, limit: u32, round: Option<u32>) {
        {
            let mut state = self.state();
            let Some(node) = state.child_mut(child) else {
                return;
            };
            if matches!(node.life, Life::Released | Life::Wedged) {
                return;
            }
            node.life = Life::LimitReached;
            state.say(child, |_| {
                Some(AgentState::LimitReached {
                    spent,
                    limit,
                    round,
                })
            });
        }
        self.tell_life(child);
    }

    /// Change `agent`'s model-request count as `change` says, for the session's owner, the one
    /// who may: never on a line from the interpreter, whose agent any agent's code can claim.
    /// Refused, changing nothing, once admission has closed and for an agent the session does not
    /// hold or has released. A child at its limit is woken, and goes on from what it holds. The
    /// count and limit after.
    pub(crate) fn change_model_requests(
        &self,
        agent: &str,
        change: Change,
    ) -> Result<ModelRequests, NotChanged> {
        let _admission = self.lifecycle.cut_admission();
        let closing = self.lifecycle.closed();
        let (limit, wake) = {
            let state = self.state();
            if let Some(by) = state.closed.clone().or(closing) {
                return Err(NotChanged::Closed(by));
            }
            let node = state
                .agents
                .get(agent)
                .filter(|_| agent != OWNER && !state.released(agent))
                .ok_or_else(|| NotChanged::NoAgent(agent.to_string()))?;
            let wake = node.child.as_ref().map(|c| Arc::clone(&c.wake));
            (node.slot.limit().clone(), wake)
        };
        let (changed, after) = limit.change(change);
        self.events_of(agent).emit(changed);
        if let Some(wake) = wake {
            wake.notify_one();
        }
        Ok(after)
    }

    /// The program that owns the session asked to reset a child's model-request count or raise
    /// its limit: answered with why not, when it was refused.
    fn model_requests_asked(&self, line: &Value) {
        let child = line["child"].as_str().unwrap_or_default();
        let change = match (line["reset"].as_bool(), count_of(&line["limit"])) {
            (Some(true), limit) => Some(Change::Reset(limit)),
            (_, Some(limit)) => Some(Change::Raise(limit)),
            _ => None,
        };
        let error = match change.map(|change| self.change_model_requests(child, change)) {
            Some(Ok(_)) => Value::Null,
            Some(Err(refused)) => json!({"kind": refused.kind(), "message": refused.to_string()}),
            None => json!({"kind": "other", "message": "a raise names a limit of at least 1"}),
        };
        self.to_owner(
            json!({"t": "model_requests", "agent": OWNER, "id": line["id"], "error": error}),
        );
    }

    /// `child`'s runner put it in `state`: a round failed, or the provider
    /// refused it, or its model can answer nothing more.
    pub(crate) fn stopped(&self, child: &str, state: AgentState) {
        self.state().say(child, |_| Some(state));
    }

    /// `child`'s runner found no runnable obligations and waits for a change.
    /// Suspended submissions can remain open. Recheck under the registry lock: an arrival
    /// or resumption since the runner looked keeps it running and has already woken it.
    pub(crate) fn idle(&self, child: &str) {
        let mut state = self.state();
        let Some(kind) = state.child(child).map(|node| node.kind) else {
            return;
        };
        if !state.summary(child, kind).is_empty() {
            return;
        }
        let Some(node) = state.child_mut(child) else {
            return;
        };
        if !matches!(node.life, Life::Running | Life::LimitReached) {
            return;
        }
        node.life = Life::Idle;
        // From a round, a failure the runner was to try again, or a limit
        // lifted: a refusal and a model that can answer nothing more stay what
        // the child is at rest on, since nothing has changed either. A limit
        // lifted from a child that never opened a round leaves it as it was
        // before the limit stopped it, launching.
        state.say(child, |now| match *now {
            AgentState::Running { round }
            | AgentState::Unavailable { round, .. }
            | AgentState::LimitReached {
                round: Some(round), ..
            } => Some(AgentState::Idle { round }),
            AgentState::LimitReached { round: None, .. } => Some(AgentState::Launching),
            _ => None,
        });
        drop(state);
        self.tell_life(child);
    }

    /// Tell `child`'s parent what it is doing now, so its handles' status
    /// says so without asking.
    fn tell_life(&self, child: &str) {
        let _telling = lock(&self.telling);
        let line = {
            let state = self.state();
            let Some(node) = state.agents.get(child) else {
                return;
            };
            let (Some(parent), Some(life)) = (&node.parent, node.child.as_ref().map(|c| c.life))
            else {
                return;
            };
            let parent_held = state
                .agents
                .get(parent)
                .is_some_and(|node| node.child.as_ref().is_none_or(|c| c.resident));
            if parent == OWNER {
                let instance = node.child.as_ref().and_then(|c| c.instance);
                self.to_owner(json!({"t": "child", "instance": instance, "state": life.word()}));
                return;
            }
            if !parent_held {
                return;
            }
            json!({"t": "child", "agent": parent, "id": 0, "child": child, "state": life.word()})
        };
        // Not under the state's lock: the host hands this registry lines with its table's lock
        // held, which telling takes.
        self.interpreter.tell(line);
    }

    /// End request `id`, open on `child`, `outcome` -- `cancelled`, `budget`
    /// or `failed` -- for `message`. `cause`, when there is one, is how a
    /// model call of the child's failed and ended a round: the parent's
    /// exception carries it as its `__cause__`, and the event the end is
    /// recorded in. The end is the interpreter's to make, so the child holds
    /// the request until [`Inner::ended`] hears of it.
    pub(crate) fn settle(
        &self,
        child: &str,
        id: u64,
        outcome: &str,
        message: &str,
        cause: Option<&str>,
    ) {
        self.interpreter.tell(json!({
            "t": "settle", "agent": child, "id": id, "outcome": outcome, "message": message,
            "cause": cause,
        }));
    }

    /// The orienting round of `child`, agent class instance `instance`'s,
    /// has ended; or, with `error`, it cannot be had -- `budget` or `failed`,
    /// and why. The child's kernel hears that it may now wait for requests before the
    /// instance's `ready()` hears so from its parent's kernel or its owner on the host.
    pub(crate) fn oriented(&self, child: &str, instance: u64, error: Option<(&str, &str)>) {
        let state = self.state();
        let node = state.agents.get(child);
        let parent = node.and_then(|node| node.parent.clone());
        // A root child's instance at the session's close never becomes ready: under the lock
        // the close is told under, so the program hears one of the two.
        if parent.as_deref() == Some(OWNER) && state.closed.is_some() {
            return;
        }
        self.events_of(child).emit(Payload::AgentInstanceReady {
            instance: AgentInstanceId::new(instance),
            error: error.map(|(_, why)| why.to_string()),
        });
        let error = error.map(|(kind, message)| json!({"kind": kind, "message": message}));
        // Tell the child before its owner can send a request in response to ready(): from
        // now on an empty receive may wait, rather than holding the orienting round open.
        self.interpreter
            .tell(json!({"t": "oriented", "agent": child, "id": instance, "self": true}));
        match parent.as_deref() {
            Some(OWNER) => {
                // Named by the program's number for the instance.
                let key = node.and_then(|node| node.child.as_ref()?.instance);
                self.to_owner(json!({"t": "oriented", "instance": key, "error": error}));
            }
            Some(parent) => {
                let line =
                    json!({"t": "oriented", "agent": parent, "id": instance, "error": error});
                drop(state);
                self.interpreter.tell(line);
            }
            None => {}
        }
    }

    pub(crate) fn closed(&self) -> bool {
        self.state().closed.is_some() || self.lifecycle.closed().is_some()
    }

    /// The session's token budget, once it is spent.
    pub(crate) fn spent_budget(&self) -> Option<u64> {
        self.ledger.budget().filter(|_| self.ledger.budget_spent())
    }

    // -------------------------------------------------------------- releasing

    /// Answer a release `releaser`'s code asked for: every child it names
    /// released, with everything below each, or none of them and why.
    async fn release(self: Arc<Self>, releaser: String, line: Value) {
        let ask = line["id"].clone();
        let ids: Vec<String> = line["children"]
            .as_array()
            .into_iter()
            .flatten()
            .map(text)
            .collect();
        // The program's instances' releases are recorded here, as they are made: a collection
        // first, and once released, `how`.
        let how = (releaser == OWNER).then(|| text(&line["how"]));
        if how.as_deref() == Some("collected") {
            self.owned_said(&ids, "agent.instance.collected", "collected");
        }
        let error = self.release_all(&releaser, &ids).await.err();
        if let Some(how) = how.filter(|_| error.is_none()) {
            self.owned_said(&ids, "agent.instance.released", &how);
        }
        self.answer(
            &releaser,
            json!({"t": "released", "agent": releaser, "id": ask, "error": error}),
        );
    }

    /// Record `kind` -- a collection, or a release `how` -- of each of root children `ids`'
    /// instances, as [`Inner::instance`] records what a kernel says of one.
    fn owned_said(&self, ids: &[String], kind: &str, how: &str) {
        for child in ids {
            let instance = self
                .state()
                .owned
                .get(child)
                .and_then(|owned| owned.instance);
            let line = json!({"instance": instance, "child": child, "how": how});
            self.instance(OWNER, kind, &line);
        }
    }

    async fn release_all(self: &Arc<Self>, releaser: &str, ids: &[String]) -> Result<(), String> {
        let subtree = {
            let mut state = self.state();
            let mut named = HashSet::new();
            for id in ids {
                if !named.insert(id) {
                    return Err(format!(
                        "child {id:?} was named more than once in this release"
                    ));
                }
                let held = state.agents.get(id).is_some_and(|node| {
                    node.parent.as_deref() == Some(releaser)
                        && node
                            .child
                            .as_ref()
                            .is_some_and(|c| !matches!(c.life, Life::Released | Life::Wedged))
                });
                if !held {
                    let live: Vec<&str> = state
                        .agents
                        .iter()
                        .filter(|(_, node)| {
                            node.parent.as_deref() == Some(releaser)
                                && node.child.as_ref().is_some_and(|c| {
                                    !matches!(c.life, Life::Released | Life::Wedged)
                                })
                        })
                        .map(|(id, _)| id.as_str())
                        .collect();
                    return Err(format!(
                        "{id:?} is not a child this agent launched and still holds; it holds {}; \
                         nothing was released",
                        if live.is_empty() {
                            "none".to_string()
                        } else {
                            live.join(", ")
                        }
                    ));
                }
            }
            state.mark_released(ids)
        };
        self.end_released(releaser, ids, subtree).await;
        Ok(())
    }

    /// End what `releaser`'s release of `ids` marked ([`State::mark_released`]): each kernel,
    /// the deepest first, and what each child held, and say so.
    async fn end_released(self: &Arc<Self>, releaser: &str, ids: &[String], subtree: Marked) {
        // The deepest first, so each child's kernel ends after those below it.
        // One still launching may have no kernel yet: its launch ends it.
        let ended: Vec<String> = subtree.iter().map(|(id, ..)| id.clone()).collect();
        for (id, launching, runner) in subtree.into_iter().rev() {
            if launching {
                continue;
            }
            // Ending the kernel returns the call its round waits on, so the
            // round stops before its next model call and its runner returns.
            let (stopped, ()) =
                tokio::join!(self.interpreter.end(&id, WEDGE_WAIT), wind_down(runner));
            if stopped {
                self.gone(&id);
            } else {
                let mut state = self.state();
                if let Some(child) = state.child_mut(&id) {
                    child.life = Life::Wedged;
                }
                drop(state);
                self.events_of(&id).emit(Payload::AgentWedged {});
            }
        }
        let requests: Vec<AgentRequestId> = {
            let state = self.state();
            state
                .requests
                .iter()
                .filter(|(_, record)| {
                    ended.contains(&record.child)
                        && record.state == Req::Ended(RequestEnd::Released)
                })
                .map(|(id, _)| AgentRequestId::new(*id))
                .collect()
        };
        for id in &ended {
            self.tell_life(id);
        }
        self.events_of(releaser).emit(Payload::AgentReleased {
            released: ids.to_vec(),
            ended,
            requests,
        });
    }

    /// `child`'s kernel is gone: it no longer counts against `children-max`.
    fn gone(&self, child: &str) {
        let mut state = self.state();
        let Some(node) = state.child_mut(child) else {
            return;
        };
        if !node.resident {
            return;
        }
        node.resident = false;
        if node.life == Life::Wedged {
            node.life = Life::Released;
        }
        drop(state);
        self.events_of(child).emit(Payload::AgentStopped {});
    }

    // -------------------------------------------------------------- closing

    /// Admission has closed: no child makes another model call, and each
    /// request open now is what the report accounts for. The interpreter ends
    /// every one of them with the closing error, as it hears of the close;
    /// one that died ends none, so the program on the host ends its own.
    fn close(&self, by: &ClosedBy) {
        let runners = {
            let mut state = self.state();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(by.clone());
            state.host_rounds.clear();
            let terminated = matches!(by, ClosedBy::InterpreterExited { .. });
            self.to_owner(json!({"t": "agent.closed", "terminated": terminated}));
            // Every child the close comes to is released by it, or, when the interpreter died,
            // ended under it.
            let ended = match terminated {
                true => AgentState::Terminated,
                false => AgentState::Released,
            };
            let State { agents, seq, .. } = &mut *state;
            for child in agents.values().filter_map(|node| node.child.as_ref()) {
                child.say(seq, |_| Some(ended.clone()));
            }
            state.at_close = state
                .requests
                .iter()
                .filter(|(_, record)| !matches!(record.state, Req::Ended(_)))
                .map(|(id, _)| *id)
                .collect();
            state.runners()
        };
        for runner in runners {
            runner.abort();
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Keep the release's runner deadline from starting until a test has inspected
    /// the independently terminated kernel. Scoped to the current-thread test runtime.
    pub(super) static RELEASE_HOLD: std::cell::RefCell<Option<Arc<Notify>>> =
        const { std::cell::RefCell::new(None) };
}

/// Give a released child's runner [`RELEASE_WAIT`] to end its round and
/// return, and stop it if it has not. The round it was in is dropped then,
/// which is the one thing left to end a model call in flight; the stop is
/// awaited, so the drop's record precedes the release's.
async fn wind_down(runner: Option<JoinHandle<()>>) {
    let Some(mut runner) = runner else {
        return;
    };
    #[cfg(test)]
    let hold = RELEASE_HOLD.with(|hold| hold.borrow_mut().take());
    #[cfg(test)]
    if let Some(hold) = hold {
        hold.notified().await;
    }
    if tokio::time::timeout(RELEASE_WAIT, &mut runner)
        .await
        .is_err()
    {
        runner.abort();
        let _ = runner.await;
    }
}

/// The request channels a spawn line, or a root's kernel, declares: each one as a child's
/// instructions describe it.
pub(crate) fn channel_texts(channels: &Value) -> Vec<ChannelText> {
    channels
        .as_array()
        .into_iter()
        .flatten()
        .map(|channel| ChannelText {
            name: text(&channel["name"]),
            doc: channel["doc"].as_str().map(str::to_string),
            request_type: text(&channel["request_type"]),
            reply_type: text(&channel["reply_type"]),
            request: text(&channel["request"]),
            reply: text(&channel["reply"]),
        })
        .collect()
}

/// A manifest the interpreter sent: each input's name, type and preview.
fn briefs(manifest: &Value) -> Vec<InputBrief> {
    manifest
        .as_array()
        .into_iter()
        .flatten()
        .map(|input| InputBrief {
            name: text(&input["name"]),
            type_name: text(&input["type"]),
            preview: text(&input["preview"]),
        })
        .collect()
}

/// The facilities a spawn said its child was given, each with the description
/// its instructions carry, and none yet serialized; `None` when its view is the
/// session's.
fn given(facilities: &Value) -> Option<Vec<Given>> {
    let facilities = facilities.as_array()?;
    Some(
        facilities
            .iter()
            .map(|facility| {
                let brief = FacilityBrief {
                    name: text(&facility["name"]),
                    kind: match facility["kind"].as_str() {
                        Some("binding") => FacilityKind::Binding,
                        Some("service") => FacilityKind::Service,
                        Some("channel") => FacilityKind::Channel,
                        _ => FacilityKind::Object,
                    },
                    target: facility["target"].as_str().map(str::to_string),
                    type_name: text(&facility["type"]),
                };
                Given {
                    brief,
                    description: text(&facility["description"]),
                    serialize: false,
                    mcp: false,
                }
            })
            .collect(),
    )
}

/// The class the child a spawn line launches is an instance of, as `module.qualname`: its
/// instance's, as its kernel declared it, or, for a root its owner constructs and its kernel has
/// not yet declared, the class the construction names. `None` for a child no instance's.
fn class_of(line: &Value) -> Option<String> {
    let instance = &line["instance"];
    match (instance["module"].as_str(), instance["qualname"].as_str()) {
        (Some(module), Some(qualname)) => Some(format!("{module}.{qualname}")),
        _ => line["construct"]["class"]
            .as_str()
            .map(|class| class.replacen(':', ".", 1)),
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// The registry a runner holds: dropped with the session, which ends it.
pub(crate) type Registry = Weak<Inner>;

#[cfg(test)]
mod tests {
    use super::*;

    /// The caller owns only the wait: cancelling it cannot abandon the rest of a marked tree.
    /// A runner wrapper holds the first teardown deterministically, without a production hook.
    #[tokio::test]
    async fn cancelling_a_cut_release_waiter_still_ends_every_marked_kernel() {
        use crate::agent::children_tests::{Watch, kind};
        use crate::agent::mock_http::{scripted, text_reply};
        use crate::agent::root_tests::{agent_of, owned_watched, reviewer};
        use crate::python::testing::within;

        let (tree, _app) = owned_watched(
            "OUTRIG_TEST_CANCEL_CUT_RELEASE_WAITER",
            "",
            vec![(
                "ROLE reviewer",
                scripted(vec![text_reply("ready one"), text_reply("ready two")]),
            )],
            Watch::Gathered,
            |builder| builder,
        )
        .await;
        let first = within(tree.session.construct(reviewer())).await.unwrap();
        within(first.ready()).await.unwrap();
        let second = within(tree.session.construct(reviewer())).await.unwrap();
        within(second.ready()).await.unwrap();
        let (first_id, second_id) = (agent_of(&first), agent_of(&second));
        assert!(
            first_id < second_id,
            "the first teardown is the first sorted root"
        );
        let children = tree.session.children();
        assert_eq!(children.resident(), 2);
        assert!(children.cut_effects().is_empty());
        assert_eq!(children.cut_records(true).len(), 2);
        assert!(
            children.cut_effects().is_empty(),
            "a planned release is not an effect"
        );

        let (entered, entering) = oneshot::channel();
        let (unhold, held) = oneshot::channel();
        {
            let mut state = children.0.state();
            let child = state.child_mut(&first_id).unwrap();
            let runner = child.runner.take().expect("a real root runner");
            let held_runner = tokio::spawn(async move {
                runner.await.expect("the original runner ends on release");
                entered.send(()).expect("the test is waiting for teardown");
                held.await.expect("the test releases the teardown gate");
            });
            child.abort = Some(held_runner.abort_handle());
            child.runner = Some(held_runner);
        }
        let releasing = children.clone();
        let caller = tokio::spawn(async move { releasing.release_for_cut().await });
        within(entering)
            .await
            .expect("the first teardown reached its gate");
        {
            let state = children.0.state();
            for id in [&first_id, &second_id] {
                assert_eq!(state.child(id).unwrap().life, Life::Released);
            }
            assert!(
                state.child(&second_id).unwrap().resident,
                "the second kernel cannot end while the first teardown is held"
            );
        }
        let effects = children.cut_effects();
        assert_eq!(effects.len(), 2);
        assert!(
            effects
                .iter()
                .any(|effect| effect["id"] == second_id
                    && effect["disposition"] == "release_started")
        );
        caller.abort();
        assert!(within(caller).await.unwrap_err().is_cancelled());
        assert!(children.0.state().child(&second_id).unwrap().resident);
        unhold
            .send(())
            .expect("the owned teardown still holds the gate after caller cancellation");

        tree.seen("agent.released", 1).await;
        assert_eq!(
            children.resident(),
            0,
            "both real kernels ended without the caller"
        );
        assert!(children.roster().agents.is_empty());
        let effects = children.cut_effects();
        assert_eq!(effects.len(), 2);
        assert!(
            effects
                .iter()
                .all(|effect| effect["disposition"] == "released")
        );
        let (_, events, _) = tree.end().await;
        let released = kind(&events, "agent.released", None);
        assert_eq!(released.len(), 1);
        let Payload::AgentReleased { ended, .. } = &released[0].payload else {
            unreachable!()
        };
        assert_eq!(
            ended.iter().cloned().collect::<BTreeSet<_>>(),
            [first_id, second_id].into()
        );
        assert_eq!(kind(&events, "agent.stopped", None).len(), 2);
        assert!(kind(&events, "agent.wedged", None).is_empty());
    }

    /// Describing a future cut, dropping an unpolled call, or refusing a busy child must not
    /// claim the irreversible effect that only a successfully marked release actually starts.
    #[tokio::test]
    async fn cut_effects_do_not_report_planned_unpolled_or_refused_releases() {
        use crate::harness::SessionBuilder;
        use crate::python::testing::within;

        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .start_on_host(),
        )
        .await
        .unwrap();
        let children = session.children();
        {
            let mut state = children.0.state();
            place(
                &mut state,
                "c1",
                Some("primary"),
                2,
                Some(child(ChildKind::Request, "held", None)),
            );
            ask(&mut state, 91, "c1", Req::Received(Instant::now()));
        }
        let planned = children.cut_records(true);
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0]["disposition"], "released");
        assert!(children.cut_effects().is_empty());
        drop(children.release_for_cut());
        assert!(
            children.cut_effects().is_empty(),
            "unpolled async call starts nothing"
        );
        let error = within(children.release_for_cut()).await.unwrap_err();
        assert!(error.contains("c1") && error.contains("91"), "{error}");
        assert!(
            children.cut_effects().is_empty(),
            "failed revalidation marked nothing"
        );
        {
            let state = children.0.state();
            assert!(state.cut_released.is_empty());
            assert_eq!(state.child("c1").unwrap().life, Life::Idle);
        }
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }

    /// A registry holding one child `c1` of the primary's, in `life`, with one request open on
    /// it.
    fn state_of(life: Life) -> State {
        let mut state = State::default();
        place(&mut state, "primary", None, 1, None);
        let c1 = ChildNode {
            life,
            ..child(ChildKind::Request, "c", None)
        };
        place(&mut state, "c1", Some("primary"), 2, Some(c1));
        ask(&mut state, 1, "c1", Req::Unread);
        state
    }

    #[tokio::test]
    async fn a_cut_release_keeps_history_exportable_after_roster_removal() {
        use crate::harness::SessionBuilder;
        use crate::python::testing::within;

        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .start_on_host(),
        )
        .await
        .unwrap();
        let children = session.children();
        let history = History::new(children.0.interpreter.for_agent("c1"), Window::default());
        {
            let mut state = children.0.state();
            place(
                &mut state,
                "c1",
                Some(OWNER),
                1,
                Some(child(ChildKind::Request, "record", None)),
            );
            state.agents.get_mut("c1").unwrap().history = Some(history);
            state.mark_cut_released().unwrap();
        }
        assert!(matches!(
            children.exportable("c1"),
            Err(NotExportable::Busy(_))
        ));
        children.0.gone("c1");
        assert!(
            children
                .roster()
                .agents
                .iter()
                .all(|agent| agent.id != "c1")
        );
        assert!(children.effect_histories().iter().any(|(id, _)| id == "c1"));
        assert!(children.exportable("c1").is_ok());
        for life in [Life::Released, Life::Wedged] {
            {
                let mut state = children.0.state();
                let child = state.child_mut("c1").unwrap();
                child.life = life;
                child.round = Some(7);
            }
            for held_sleep in [false, true] {
                assert!(matches!(children.exportable_at_cut("c1", held_sleep),
                    Err(NotExportable::Busy(why)) if why.contains("round 7")));
            }
            children.0.round_ended("c1", None);
            assert!(children.exportable("c1").is_ok());
        }
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }

    #[test]
    fn cut_refuses_all_open_local_positions_without_releasing_any_child() {
        for position in [Req::Unread, Req::Queued, Req::Received(Instant::now())] {
            let mut state = state_of(Life::Idle);
            state.requests.get_mut(&1).unwrap().state = position;
            place(
                &mut state,
                "c2",
                Some("primary"),
                2,
                Some(child(ChildKind::Work, "idle", None)),
            );
            let error = state
                .mark_cut_released()
                .expect_err("open child must refuse");
            assert!(error.contains("c1") && error.contains('1'), "{error}");
            assert_eq!(state.child("c1").unwrap().life, Life::Idle);
            assert_eq!(state.child("c2").unwrap().life, Life::Idle);
        }
    }

    #[test]
    fn local_requests_to_roots_have_no_owner_cut_exception() {
        for destination in ["primary", "c1"] {
            let mut state = state_of(Life::Idle);
            state.agents.get_mut("c1").unwrap().parent = Some(OWNER.into());
            let record = state.requests.get_mut(&1).unwrap();
            record.child = destination.into();
            record.sender = "c2".into();
            assert!(state.is_root(destination));
            assert!(!state.is_owner_request(&state.requests[&1]));
            for releasing in [false, true] {
                let blockers = state.cut_blockers(releasing);
                assert!(
                    blockers
                        .iter()
                        .any(|why| why.contains("request 1") && why.contains("child c2")),
                    "{blockers:?}"
                );
            }
            assert!(
                state
                    .cut_records(false)
                    .iter()
                    .all(|record| record["kind"] != "request")
            );
        }
    }

    #[test]
    fn cut_revalidates_busy_children_and_queued_rounds_atomically() {
        let mut state = state_of(Life::Idle);
        state.requests.get_mut(&1).unwrap().state = Req::Ended(RequestEnd::Accepted);
        assert!(state.cut_blockers(false).is_empty());
        assert!(state.open_round("c1", 2));
        assert!(state.mark_cut_released().err().unwrap().contains("c1"));
        assert_eq!(state.child("c1").unwrap().life, Life::Running);
        let node = state.child_mut("c1").unwrap();
        node.life = Life::Idle;
        node.round = None;
        let (reply, _) = oneshot::channel();
        state
            .host_rounds
            .entry("c1".into())
            .or_default()
            .push_back(HostRound {
                opening: "queued".into(),
                review: None,
                reply,
            });
        assert!(
            state
                .mark_cut_released()
                .err()
                .unwrap()
                .contains("queued host round")
        );
        assert_eq!(state.child("c1").unwrap().life, Life::Idle);
    }

    #[test]
    fn idle_and_limit_reached_children_have_records_but_are_not_restored() {
        for life in [Life::Idle, Life::LimitReached] {
            let mut state = state_of(life);
            state.requests.get_mut(&1).unwrap().state = Req::Ended(RequestEnd::Limit);
            let save = state.cut_records(false);
            assert_eq!(save.len(), 1);
            assert_eq!(save[0]["id"], "c1");
            assert_eq!(save[0]["kind"], "child");
            assert_eq!(save[0]["disposition"], "resident");
            assert_eq!(save[0]["model_requests"]["spent"], 0);
            assert_eq!(save[0]["limit_requests"], json!([1]));
            assert!(
                save[0]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("local request bodies")
            );
            assert_eq!(
                state.child("c1").unwrap().life,
                life,
                "save changes nothing"
            );
            assert_eq!(state.cut_records(true)[0]["disposition"], "released");
            let (ids, marked) = state.mark_cut_released().unwrap();
            assert_eq!(ids, ["c1"]);
            assert_eq!(marked.len(), 1);
            assert_eq!(state.child("c1").unwrap().life, Life::Released);
            assert_eq!(state.requests[&1].state, Req::Ended(RequestEnd::Limit));
            assert!(state.agents.contains_key("c1"), "store node is retained");
            assert!(state.cut_records(true).is_empty());
            assert!(state.mark_cut_released().unwrap().1.is_empty());
        }
    }

    #[test]
    fn cut_marks_nested_children_parent_first_without_duplicates() {
        let mut state = state_of(Life::Idle);
        state.requests.clear();
        place(
            &mut state,
            "c2",
            Some("c1"),
            3,
            Some(child(ChildKind::Work, "nested", None)),
        );
        let (ids, marked) = state.mark_cut_released().unwrap();
        assert_eq!(ids, ["c1"]);
        assert_eq!(
            marked
                .iter()
                .map(|(id, ..)| id.as_str())
                .collect::<Vec<_>>(),
            ["c1", "c2"]
        );
    }

    #[test]
    fn roots_keep_requests_at_save_but_must_suspend_before_release() {
        let mut state = state_of(Life::Idle);
        state.agents.get_mut("c1").unwrap().parent = Some(OWNER.into());
        state.requests.get_mut(&1).unwrap().sender = OWNER.into();
        state.pending_owner.insert(20, "c1".into());
        assert!(state.cut_blockers(false).iter().any(|b| b.contains("20")));
        state.owner_requests.insert(20, 1);
        assert!(state.cut_blockers(false).is_empty());
        let records = state.cut_records(false);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1]["id"], 1);
        assert_eq!(records[1]["position"], "unread");
        assert_eq!(records[1]["reattach"], false);
        assert!(state.mark_cut_released().is_err());
        state.requests.get_mut(&1).unwrap().external = true;
        assert_eq!(
            state.cut_records(false).len(),
            1,
            "backend owns external descriptors"
        );
        state.requests.get_mut(&1).unwrap().state = Req::Ended(RequestEnd::Suspended);
        assert!(state.mark_cut_released().is_ok());
    }

    /// A runner that read its child as live, and then lost the race to its
    /// release, does not make the child live again by opening a round: the
    /// child stays released, no round is recorded for it, and the request open
    /// on it does not span one. A live child's round opens as it always did.
    #[test]
    fn a_released_childs_round_does_not_open() {
        for life in [Life::Released, Life::Wedged] {
            let mut state = state_of(life);
            assert!(!state.open_round("c1", 3), "{life:?}");
            let child = state.child("c1").expect("the child");
            assert_eq!((child.life, child.round), (life, None));
            assert!(state.requests[&1].rounds.is_empty());
        }
        let mut state = state_of(Life::Idle);
        assert!(state.open_round("c1", 3));
        let child = state.child("c1").expect("the child");
        assert_eq!((child.life, child.round), (Life::Running, Some(3)));
        assert_eq!(state.requests[&1].rounds, [3]);
    }

    /// Agent `id` under `parent`, at `depth`, on `fast`, a child when `child` is one.
    fn place(
        state: &mut State,
        id: &str,
        parent: Option<&str>,
        depth: u32,
        child: Option<ChildNode>,
    ) {
        state.agents.insert(
            id.to_string(),
            Node {
                plans: crate::agent::plans::Plans::default(),
                pending_plan_projection: None,
                parent: parent.map(str::to_string),
                depth,
                model: "fast".to_string(),
                slot: CallSlot::default(),
                history: None,
                children: Vec::new(),
                child,
                invocations: Vec::new(),
            },
        );
        if let Some(node) = parent.and_then(|parent| state.agents.get_mut(parent)) {
            node.children.push(id.to_string());
        }
    }

    /// A child of `kind` named `name`, an instance of `class` when there is one, idle.
    fn child(kind: ChildKind, name: &str, class: Option<&str>) -> ChildNode {
        ChildNode {
            kind,
            name: name.to_string(),
            class: class.map(str::to_string),
            life: Life::Idle,
            resident: true,
            runner: None,
            abort: None,
            wake: Arc::new(Notify::new()),
            delivered: BTreeMap::new(),
            round: None,
            round_submission: None,
            advisory: false,
            instance: None,
            status: watch::Sender::new(Snapshot::launching(0)),
        }
    }

    /// Request `id` made of `child`, as `req` leaves it, recorded.
    fn ask(state: &mut State, id: u64, child: &str, req: Req) {
        state.record(id, asked(child, req));
    }

    /// A request made of `child`, as `req` leaves it.
    fn asked(child: &str, req: Req) -> Record {
        let channel = (req != Req::Queued).then(|| "ask".to_string());
        Record {
            child: child.to_string(),
            sender: "primary".to_string(),
            external: false,
            channel,
            state: req,
            attempts: 0,
            rounds: Vec::new(),
            submission: None,
            invocations: Vec::new(),
        }
    }

    fn row<'a>(roster: &'a Roster, id: &str) -> &'a AgentRow {
        roster
            .agents
            .iter()
            .find(|row| row.id == id)
            .unwrap_or_else(|| panic!("{id} is not listed: {roster:?}"))
    }

    /// The program that owns the session is no agent; its root, and what the root launched, are
    /// listed in the tree's order, each with what it holds: every request not ended, a work
    /// child's waiting submissions included, where its summary keeps the one it works on. A child
    /// whose kernel is gone is not listed, and a child it launched whose kernel is not gone is.
    #[test]
    fn the_roster_lists_the_tree_and_what_each_child_holds() {
        let mut state = State::default();
        place(&mut state, OWNER, None, 0, None);
        place(
            &mut state,
            "c1",
            Some(OWNER),
            1,
            Some(child(
                ChildKind::Request,
                "Reviewer",
                Some("app.agents.Reviewer"),
            )),
        );
        place(
            &mut state,
            "c2",
            Some("c1"),
            2,
            Some(child(ChildKind::Work, "w", None)),
        );
        place(
            &mut state,
            "c3",
            Some("c1"),
            2,
            Some(child(ChildKind::Request, "k", None)),
        );
        let mut gone = child(ChildKind::Request, "f", Some("app.agents.Fizzer"));
        gone.resident = false;
        place(&mut state, "c4", Some("c1"), 2, Some(gone));
        place(
            &mut state,
            "c5",
            Some("c4"),
            3,
            Some(child(ChildKind::Request, "i", Some("x.I"))),
        );
        for (id, req) in [
            (1, Req::Received(Instant::now())),
            (2, Req::Queued),
            (3, Req::Queued),
            (4, Req::Ended(RequestEnd::Accepted)),
        ] {
            ask(&mut state, id, "c2", req);
        }
        for (id, req) in [
            (5, Req::Unread),
            (6, Req::Received(Instant::now())),
            (7, Req::Ended(RequestEnd::Cancelled)),
        ] {
            ask(&mut state, id, "c3", req);
        }
        state.seq = 9;
        let roster = state.roster();
        assert_eq!(roster.seq, 9);
        let ids: Vec<&str> = roster.agents.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["c1", "c2", "c3", "c5"]);
        let root = row(&roster, "c1");
        assert_eq!(
            (&root.kind, &root.parent, root.depth, root.name.as_deref()),
            (
                &AgentKind::Root {
                    class: "app.agents.Reviewer".to_string()
                },
                &Some(Parent::Owner),
                1,
                Some("Reviewer")
            )
        );
        assert_eq!(root.outstanding, Some(Outstanding::default()));
        assert_eq!(root.state, Some(RosterState::Agent(AgentState::Launching)));
        assert_eq!((&root.last_stop, root.model.as_str()), (&None, "fast"));
        let work = row(&roster, "c2");
        assert_eq!(work.kind, AgentKind::Work);
        assert_eq!(work.parent, Some(Parent::Agent("c1".to_string())));
        let held = work.outstanding.expect("a child's");
        assert_eq!((held.unread, held.queued, held.taken), (0, 2, 1));
        assert_eq!(
            state.summary("c2", ChildKind::Work).held(),
            BTreeSet::from([1])
        );
        let request = row(&roster, "c3");
        assert_eq!(request.kind, AgentKind::Request { class: None });
        let held = request.outstanding.expect("a child's");
        assert_eq!((held.unread, held.queued, held.taken), (1, 0, 1));
        assert_eq!(
            row(&roster, "c5").kind,
            AgentKind::Request {
                class: Some("x.I".to_string())
            }
        );
    }

    /// The primary agent is listed with no state, no stop and nothing outstanding: its owner
    /// drives its rounds.
    #[test]
    fn the_primary_is_listed_with_no_state() {
        let mut state = State::default();
        place(&mut state, "primary", None, 1, None);
        place(
            &mut state,
            "c1",
            Some("primary"),
            2,
            Some(child(ChildKind::Work, "w", None)),
        );
        let roster = state.roster();
        let primary = &roster.agents[0];
        assert_eq!(
            (
                primary.id.as_str(),
                &primary.kind,
                &primary.parent,
                primary.depth
            ),
            ("primary", &AgentKind::Primary, &None, 1)
        );
        assert_eq!(
            (
                &primary.name,
                &primary.state,
                &primary.last_stop,
                &primary.outstanding
            ),
            (&None, &None, &None, &None)
        );
        assert_eq!(
            roster.agents[1].parent,
            Some(Parent::Agent("primary".to_string()))
        );
        assert!(State::default().roster().agents.is_empty());
    }

    /// A child's last stop is the latest state at rest it came to, kept while a round runs.
    #[test]
    fn a_childs_last_stop_outlasts_its_next_round() {
        let mut state = state_of(Life::Idle);
        state.say("c1", |_| Some(AgentState::Idle { round: 1 }));
        state.say("c1", |_| Some(AgentState::Running { round: 2 }));
        let roster = state.roster();
        let row = row(&roster, "c1");
        assert_eq!(
            row.state,
            Some(RosterState::Agent(AgentState::Running { round: 2 }))
        );
        assert_eq!(row.last_stop, Some(AgentState::Idle { round: 1 }));
        assert_eq!(roster.seq, 2);
    }

    /// A released child reads `releasing` while its kernel is there, `wedged` once its kernel
    /// did not end, and is dropped once the kernel is gone. The close's release reads the same;
    /// an interpreter that died leaves each child `terminated`.
    #[test]
    fn a_released_child_is_listed_until_its_kernel_is_gone() {
        let mut state = state_of(Life::Idle);
        state.say("c1", |_| Some(AgentState::Idle { round: 1 }));
        state.mark_released(&["c1".to_string()]);
        let releasing = state.roster();
        assert_eq!(row(&releasing, "c1").state, Some(RosterState::Releasing));
        assert_eq!(row(&releasing, "c1").last_stop, Some(AgentState::Released));
        state.child_mut("c1").expect("the child").life = Life::Wedged;
        assert_eq!(row(&state.roster(), "c1").state, Some(RosterState::Wedged));
        state.child_mut("c1").expect("the child").resident = false;
        assert!(state.roster().agents.iter().all(|row| row.id != "c1"));

        let mut closed = state_of(Life::Running);
        closed.say("c1", |_| Some(AgentState::Released));
        assert_eq!(
            row(&closed.roster(), "c1").state,
            Some(RosterState::Releasing)
        );
        let mut died = state_of(Life::Running);
        died.say("c1", |_| Some(AgentState::Terminated));
        assert_eq!(
            row(&died.roster(), "c1").state,
            Some(RosterState::Agent(AgentState::Terminated))
        );
    }

    /// A request heard of after the close was made before the interpreter heard of it, and is
    /// the close's to end: the report lists it, so a roster taken after the close lists nothing
    /// outstanding the report does not. One heard of before the close is listed by the close.
    #[test]
    fn a_request_heard_of_after_the_close_is_the_reports() {
        let mut state = state_of(Life::Running);
        state.closed = Some(ClosedBy::Owner);
        ask(&mut state, 2, "c1", Req::Unread);
        assert_eq!(state.at_close, [2]);
        let held = row(&state.roster(), "c1").outstanding.expect("a child's");
        assert_eq!(
            held.unread, 2,
            "request 1, which the close's own list holds, and 2"
        );
    }

    /// An end the interpreter told of before the request it ends, once admission closed, is
    /// kept, and handed back as the request is recorded, to be heard after it; one told before
    /// the close, when no such end can come, is not kept.
    #[test]
    fn an_end_told_before_its_request_is_heard_after_it() {
        let mut state = state_of(Life::Running);
        let end = json!({"t": "agent.ended", "request": 2, "outcome": "closed"});
        state.ended_early(2, &end);
        assert_eq!(state.record(2, asked("c1", Req::Unread)), None);
        state.closed = Some(ClosedBy::Owner);
        let end = json!({"t": "agent.ended", "request": 3, "outcome": "closed"});
        state.ended_early(3, &end);
        assert_eq!(state.record(3, asked("c1", Req::Unread)), Some(end));
        assert!(state.early.is_empty());
    }

    /// A child whose parent's node is gone -- a root whose construction failed after launching
    /// it, the child wedged as the failure released it -- still counts against `children-max`,
    /// and is listed after the tree, in launch order, with what it launched below it.
    #[test]
    fn a_child_whose_parent_is_gone_is_listed_after_the_tree() {
        let mut state = State::default();
        place(&mut state, OWNER, None, 0, None);
        place(
            &mut state,
            "c12",
            Some(OWNER),
            1,
            Some(child(ChildKind::Request, "R", None)),
        );
        for (id, parent) in [("c10", "c9"), ("c2", "c1")] {
            let wedged = ChildNode {
                life: Life::Wedged,
                ..child(ChildKind::Request, id, None)
            };
            place(&mut state, id, Some(parent), 2, Some(wedged));
        }
        place(
            &mut state,
            "c3",
            Some("c2"),
            3,
            Some(child(ChildKind::Work, "w", None)),
        );
        let roster = state.roster();
        assert_eq!(
            roster
                .agents
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["c12", "c2", "c3", "c10"]
        );
        assert_eq!(roster.agents.len(), state.resident());
        let orphan = row(&roster, "c2");
        assert_eq!(orphan.parent, Some(Parent::Agent("c1".to_string())));
        assert_eq!(orphan.state, Some(RosterState::Wedged));
    }
}

#[cfg(test)]
mod cut_fence_tests {
    use super::*;
    use crate::harness::{SessionBuilder, event::Received};
    use crate::python::testing::within;

    #[tokio::test]
    async fn suspended_before_close_is_reported_once_even_after_late_close_notice() {
        let session = within(
            SessionBuilder::new(Config::default(), None, None)
                .no_primary()
                .start_on_host(),
        )
        .await
        .unwrap();
        let children = session.children();
        children.0.requested(
            OWNER,
            &json!({"child":"root", "request":777,
            "channel":"work", "body":"1", "attempts":3}),
        );
        children
            .0
            .ended(&json!({"request":777, "outcome":"suspended"}));
        assert_eq!(children.report().len(), 1);
        assert_eq!(children.report()[0].outcome, RequestEnd::Suspended);
        children.0.close(&ClosedBy::Owner);
        children
            .0
            .ended(&json!({"request":777, "outcome":"closed"}));
        assert_eq!(children.report().len(), 1);
        assert_eq!(children.report()[0].outcome, RequestEnd::Suspended);
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }

    #[tokio::test]
    async fn new_request_publication_is_strictly_after_the_cut_fence_sequence() {
        let mut builder = SessionBuilder::new(Config::default(), None, None).no_primary();
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let children = session.children();
        let lifecycle = Arc::clone(&children.0.lifecycle);
        let sequence = {
            let fence = lifecycle.cut_admission();
            assert!(children.request_positions().is_empty());
            assert!(children.pending_owner_requests().is_empty());
            let attempts = lifecycle.cut_attempts();
            let requested = children.clone();
            let worker = std::thread::spawn(move || {
                requested.0.requested(OWNER,
                &json!({"child":"late-child", "request":777, "channel":"work", "body":"1", "attempts":3}))
            });
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while lifecycle.cut_attempts() == attempts {
                assert!(
                    std::time::Instant::now() < end,
                    "request did not reach the admission fence"
                );
                std::thread::yield_now();
            }
            // The request tried to cross after the check; its state and event must wait.
            assert!(children.request_positions().is_empty());
            let sequence = lifecycle.events().tally().last;
            drop(fence);
            worker.join().unwrap();
            sequence
        };
        let mut observed = false;
        while let Ok(Received::Event(event)) = events.try_recv() {
            if matches!(event.payload, Payload::AgentRequestSent { request, .. } if request.get() == 777)
            {
                observed = true;
                assert!(
                    event.id > sequence,
                    "an undisposed request crossed the chosen history sequence"
                );
            }
        }
        assert!(observed);
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }
}

#[cfg(test)]
mod terminal_cut_fence_tests {
    use super::*;
    use crate::harness::{SessionBuilder, event::Received};
    use crate::python::testing::within;
    #[tokio::test]
    async fn request_end_state_and_publication_share_the_cut_fence() {
        let mut builder = SessionBuilder::new(Config::default(), None, None).no_primary();
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let children = session.children();
        children.0.requested(
            OWNER,
            &json!({"child":"ending", "request":889, "channel":"work", "body":"1", "attempts":3}),
        );
        let lifecycle = children.0.lifecycle.clone();
        let sequence = {
            let fence = lifecycle.cut_admission();
            let attempts = lifecycle.cut_attempts();
            let ended = children.clone();
            let worker = std::thread::spawn(move || {
                ended.0.ended(&json!({"request":889, "outcome":"closed"}))
            });
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while lifecycle.cut_attempts() == attempts {
                assert!(std::time::Instant::now() < end);
                std::thread::yield_now();
            }
            assert!(
                children
                    .request_positions()
                    .iter()
                    .any(|request| request.id == 889)
            );
            let sequence = lifecycle.events().tally().last;
            drop(fence);
            worker.join().unwrap();
            sequence
        };
        assert!(children.request_positions().is_empty());
        let mut seen = false;
        while let Ok(Received::Event(event)) = events.try_recv() {
            if matches!(event.payload, Payload::AgentRequestEnded { request, .. } if request.get() == 889)
            {
                seen = true;
                assert!(event.id > sequence);
            }
        }
        assert!(seen);
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }
}

#[cfg(test)]
mod external_refusal_cut_tests {
    use super::*;
    use crate::agent::external_tests::Backend;
    use crate::harness::{
        ChannelDefinition, ChannelKind, Direction, SessionBuilder, event::Received,
    };
    use crate::python::testing::within;
    #[tokio::test]
    async fn external_refusal_forwarding_and_child_publication_share_one_fence() {
        let backend = Arc::new(Backend::default());
        let mut builder = SessionBuilder::new(Config::default(), None, None)
            .no_primary()
            .channel(
                ChannelDefinition::new("questions").kind(ChannelKind::Request(Direction::Inbound)),
                backend.clone(),
            );
        let mut events = builder.subscribe();
        let session = within(builder.start_on_host()).await.unwrap();
        let children = session.children();
        children.0.requested(
            OWNER,
            &json!({"child":"ending", "request":990, "channel":"questions", "body":"1"}),
        );
        children
            .0
            .ended(&json!({"request":990, "outcome":"closed"}));
        let lifecycle = children.0.lifecycle.clone();
        let sequence = {
            let fence = lifecycle.cut_admission();
            let attempts = lifecycle.cut_attempts();
            let refused = children.clone();
            let runtime = tokio::runtime::Handle::current();
            let worker = std::thread::spawn(move || {
                let _runtime = runtime.enter();
                refused.0.line(
                    OWNER,
                    json!({"t":"agent.refused", "agent":"ending", "request":990,
                "ended":"closed", "external":{"channel":"questions", "item":"refusal"}}),
                )
            });
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while lifecycle.cut_attempts() == attempts {
                assert!(std::time::Instant::now() < end);
                std::thread::yield_now();
            }
            assert!(
                children.0.settings.channels.cut_blockers().is_empty(),
                "the refusal notice crossed the fence before its child event"
            );
            let sequence = lifecycle.events().tally().last;
            drop(fence);
            worker.join().unwrap();
            sequence
        };
        within(async {
            while !children.0.settings.channels.cut_blockers().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let (mut child_event, mut acknowledgement) = (false, false);
        while let Ok(Received::Event(event)) = events.try_recv() {
            match event.payload {
                Payload::AgentRequestRefused { request, .. } if request.get() == 990 => {
                    child_event = true;
                    assert!(event.id > sequence);
                }
                Payload::ChannelSettled { request, .. } if request.get() == 990 => {
                    acknowledgement = true;
                    assert!(event.id > sequence);
                }
                _ => {}
            }
        }
        assert!(child_event && acknowledgement);
        within(session.shutdown(crate::harness::DEFAULT_DRAIN)).await;
    }
}
