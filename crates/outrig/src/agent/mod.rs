//! The agent loop: resolve a model, build an agent whose only tool submits
//! Python to the session's interpreter, and drive rounds.
//!
//! The user reaches the agent through its `user` channel ([`UserChannel`]),
//! not through the prompt. A round opens by telling the model how many
//! messages wait there, and its code reads them.
//!
//! The conversation is kept whole in a store ([`History`]) the rounds commit
//! to, and mirrored into the interpreter for the agent's code to read. Each
//! model call is sent a view of it: the first rounds, the most recent, and
//! what the agent promoted.
//!
//! Each call retries a provider's transient failures ([`retry`]), and one that
//! still fails moves to the next model an alias names ([`failover`]). Each
//! model a call goes to is sent a view assembled for its own window, and one
//! whose window cannot hold the call's latest turn is passed over. Every
//! request any sends is an attempt the session's [`ledger`] records.
//!
//! A copy of `outrig-cli`'s loop rather than a move of it, so the 0.2.x line
//! keeps editing its own without conflict; `plan/phase/0003-python/` records
//! why. The public way in is [`crate::harness`], which owns an [`Agent`] and
//! the container and interpreter it runs over. rig stays a private dependency:
//! nothing rig-typed crosses that surface, and [`AgentError`] renders rig's
//! error to text at the point it is caught.

mod budget;
mod build;
mod channel;
pub(crate) mod children;
mod conversation;
mod failover;
mod history;
mod instructions;
pub(crate) mod ledger;
pub(crate) mod orientation;
mod plans;
mod primary;
pub(crate) mod request_limit;
mod resolve;
mod retained;
mod retry;
pub(crate) mod round;
mod runner;
mod selection;
mod tool;
pub(crate) mod window;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rig::completion::PromptError;
use rig::tool::tool_definition;

use crate::config::{Config, Secrets};
use crate::error::OutrigError;
use crate::harness::event::{self, Payload};
use crate::harness::lifecycle::Lifecycle;
use crate::harness::{Closed, RoundStop};
use crate::python::host::{Interpreter, InterpreterError, Tasks};

pub use self::channel::UserChannel;

use self::build::RigAgent;
use self::channel::Announcer;
use self::history::Window;
pub(crate) use self::history::{History, Prepared};
use self::ledger::CallSlot;
use self::resolve::LlmResolveError;
pub(crate) use self::resolve::{ResolvedAgent, find_agent};
use self::round::{Finished, Quiet};
pub(crate) use self::selection::Pin;
use self::tool::{Interrupts, SubmitPython};

/// How long the interpreter has to say which tasks a round left running. It
/// answers on the agent's loop, so only a loop something keeps from turning
/// takes this long, and then the answer is that it could not tell.
const TASKS_TIMEOUT: Duration = Duration::from_secs(2);

/// Resolve the agent and model `config` names, each key through `secrets`,
/// without starting anything.
pub(crate) fn resolve(
    config: &Config,
    agent: Option<&str>,
    model: Option<&str>,
    secrets: &dyn Secrets,
) -> Result<ResolvedAgent, AgentError> {
    resolve::resolve_agent(config, agent, model, secrets)
}

/// An agent that acts by writing Python, driven one round at a time.
///
/// Its only tool runs source in the session's persistent interpreter, in the
/// primary container, so names the agent binds survive from one round to the
/// next alongside the conversation. [`crate::harness::Session`] holds one.
pub(crate) struct Agent {
    pub(crate) agent: RigAgent,
    /// The whole conversation, which rounds commit to as they go.
    pub(crate) history: History,
    tool_call_max: usize,
    /// Shared with the tool and each round's hook; what
    /// [`Agent::interrupter`] presses.
    interrupts: Interrupts,
    /// The user's end of the agent's `user` channel; a child has none.
    user: Option<UserChannel>,
    /// What the model has been told of what waits there. Shared with the tool.
    announcer: Announcer,
    /// The interpreter itself, addressing this agent's kernel, for what is
    /// asked of it between rounds.
    pub(crate) interpreter: Interpreter,
    /// The session's state, which a round moves through.
    lifecycle: Arc<Lifecycle>,
    /// For a child, whether it has nothing left for a round to do, which
    /// ends the round before its next model call.
    quiet: Option<Quiet>,
    /// Liveness of inbound requests on an owner-driven primary.
    requests: Option<primary::Requests>,
    /// Host-written reset notice, accompanying the first new opening on resume.
    resume_notice: Arc<std::sync::Mutex<Option<String>>>,
    /// Serialize model rounds that share this conversation, including advisory ones.
    round_gate: Arc<tokio::sync::Mutex<()>>,
}

impl Agent {
    /// Hold this agent's conversation against a round starting while it is exported.
    /// A detached consultation holds the same lock through its model call.
    pub(crate) fn export_guard(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.round_gate.try_lock().ok()
    }

    /// A handle on the same conversation for a consultation that can outlive its owner's wait.
    pub(crate) fn consultation(&self) -> Self {
        Self {
            agent: self.agent.clone(),
            history: self.history.clone(),
            tool_call_max: self.tool_call_max,
            interrupts: self.interrupts.clone(),
            user: None,
            announcer: self.announcer.clone(),
            interpreter: self.interpreter.clone(),
            lifecycle: Arc::clone(&self.lifecycle),
            quiet: None,
            requests: None,
            resume_notice: Arc::clone(&self.resume_notice),
            round_gate: Arc::clone(&self.round_gate),
        }
    }

    /// One host-opened advisory round, which does not consume an announcement or prepare work.
    pub(crate) async fn consult(&self, primary: bool) -> Result<Finished, AgentError> {
        self.host_round(primary, crate::harness::assessment::CONSULT_OPENING)
            .await
    }

    /// A host-opened round unrelated to request progress. The caller supplies its notice.
    pub(crate) async fn host_round(
        &self,
        primary: bool,
        opening: &str,
    ) -> Result<Finished, AgentError> {
        self.host_round_scoped(primary, opening, None).await
    }

    pub(crate) async fn prepare_round(
        &self,
        primary: bool,
        opening: &str,
        review: crate::harness::continuation::ReviewRound,
    ) -> Result<Finished, AgentError> {
        self.host_round_scoped(primary, opening, Some(review)).await
    }

    async fn host_round_scoped(
        &self,
        primary: bool,
        opening: &str,
        review: Option<crate::harness::continuation::ReviewRound>,
    ) -> Result<Finished, AgentError> {
        let _guard = self.round_gate.lock().await;
        let _running = if primary {
            Some(self.lifecycle.open_round(crate::python::host::PRIMARY)?)
        } else {
            None
        };
        let review = review.map(|review| review.start(self.interpreter.execution_watermark()));
        let result = self
            .run_round(
                |omitted, notices| {
                    orientation::told(orientation::opening(opening, omitted), notices)
                },
                None,
                if primary { None } else { Some(&[]) },
            )
            .await;
        if let Some(review) = review {
            review.finish(
                result
                    .as_ref()
                    .is_ok_and(|finished| finished.stopped.is_none()),
            );
        }
        result
    }

    /// Apply request liveness to this owner-driven primary.
    pub(crate) fn watch_requests(&mut self, registry: children::Registry) {
        self.requests = Some(primary::Requests::new(registry));
    }

    /// The session's model calls and attempts.
    #[cfg(test)]
    pub(crate) fn ledger(&self) -> &ledger::Ledger {
        self.agent.model.slot().ledger()
    }

    /// The `[models.<name>]` row the next model call is tried against first:
    /// an alias's head, or the member a sticky alias's calls stay on.
    pub(crate) fn model(&self) -> &str {
        self.agent.model.start_name()
    }

    /// What stops the Python the current round waits on: see
    /// [`crate::harness::Session::interrupter`].
    pub(crate) fn interrupter(&self) -> impl Fn() -> Option<String> + Send + Sync + 'static {
        let interrupts = self.interrupts.clone();
        move || interrupts.press()
    }

    /// See [`crate::harness::Session::stop_held`].
    pub(crate) fn stop_held(&self) -> Option<String> {
        self.interrupts.stop_held(&self.interpreter)
    }

    pub(crate) fn user_channel(&self) -> Option<UserChannel> {
        self.user.clone()
    }

    /// Where this agent's calls are named, and what it spends is recorded.
    pub(crate) fn slot(&self) -> &CallSlot {
        self.agent.model.slot()
    }

    /// The announcer, which says what arrives while one of its rounds runs.
    pub(crate) fn announcer(&self) -> &Announcer {
        &self.announcer
    }

    /// Acquire the session boundary before consuming work or changing the runner baseline.
    pub(crate) fn try_child_round(
        &self,
    ) -> Result<crate::harness::lifecycle::RoundGuard, AgentError> {
        self.lifecycle.open_round(self.interpreter.agent_name())
    }

    /// Wait for release, then let the runner re-read what changed while held.
    pub(crate) async fn child_ready(&self) {
        let _ = self
            .lifecycle
            .wait_round(self.interpreter.agent_name())
            .await;
    }

    /// Run the child round whose boundary permit its runner already holds.
    pub(crate) async fn opened(
        &self,
        opening: impl Fn(usize, &[String]) -> String,
        requests: &[u64],
    ) -> Result<Finished, AgentError> {
        let _guard = self.round_gate.lock().await;
        self.run_round(opening, self.quiet.as_ref(), Some(requests))
            .await
    }

    /// Open a round on what `opening` makes of how many earlier turns its
    /// calls are not sent and of what the model is to be told of its model
    /// requests, and run it, ending early once `quiet` says so. What the
    /// opening told of the model requests is said once the round keeps its
    /// opening: it ended, or failed after its code ran. One that failed before
    /// keeps nothing of it, and the next opening tells it again.
    async fn run_round(
        &self,
        opening: impl Fn(usize, &[String]) -> String,
        quiet: Option<&Quiet>,
        requests: Option<&[u64]>,
    ) -> Result<Finished, AgentError> {
        let limit = self.slot().limit();
        let notices = limit.for_opening();
        let resume_notice = self
            .resume_notice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if resume_notice.is_some() {
            // As in History::open_round, cost the longest history-window diagnostic.
            // Refuse explicitly rather than silently clipping an operation's duties.
            for omitted in [0, self.history.len()] {
                orientation::check_resume_duties(&opening(omitted, &notices))?;
            }
        }
        let render = |omitted| {
            let duties = opening(omitted, &notices);
            match &resume_notice {
                Some(notice) => orientation::resume_opening(notice, duties),
                None => duties,
            }
        };
        let budget = self.agent.model.start_budget();
        let opening = if resume_notice.is_some() {
            self.history.open_round_protected(&budget, render)
        } else {
            self.history.open_round(&budget, render)
        };
        self.history.events().emit(Payload::RoundStarted {
            round: self.history.round(),
            requests: requests.map(|ids| {
                ids.iter()
                    .copied()
                    .map(event::AgentRequestId::new)
                    .collect()
            }),
        });
        let (mut ended, opening_read) = round::round(
            &self.agent,
            opening,
            &self.history,
            self.tool_call_max,
            &self.interrupts,
            quiet,
        )
        .await;
        if resume_notice.is_some()
            && !opening_read
            && let Ok(Finished {
                stopped: Some(RoundStop::NoRoom { reason }),
                ..
            }) = &ended
        {
            // A deliberate stop normally counts as a finished round. No model turn accepted
            // this opening, though: retain its reset and let caller announcement/review guards
            // take their failure path instead of acknowledging unseen duties.
            ended = Err(AgentError::PromptTerminal(format!(
                "resume opening did not fit before an accepted model turn: {reason}"
            )));
        }
        if ended.as_ref().err().is_none_or(AgentError::ran_python) {
            limit.opening_read();
            self.resume_notice
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
        ended
    }

    /// Drive one round for new messages or open inbound requests; `None`,
    /// without calling the model, when nothing needs a round. See
    /// [`crate::harness::Session::round`]. With it, the tasks the agent's code
    /// left running when it ended, or `None`
    /// when the interpreter could not say.
    ///
    /// At the agent's model-request limit no round opens: the limit's stop is
    /// the outcome, nothing is sent, and what waits is announced again once
    /// the limit is lifted.
    pub(crate) async fn round(&mut self) -> Result<Option<(Finished, Option<Tasks>)>, AgentError> {
        let _guard = self.round_gate.lock().await;
        // The resume itself earns a first round, even when no message is waiting.
        // Fresh requests/messages still belong in that opening; only acknowledge what
        // was actually announced after the round succeeds.
        let resuming = self
            .resume_notice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let (announcement, request_opening) = match &mut self.requests {
            Some(requests) => (None, requests.opening(&self.announcer).await?),
            None => (self.announcer.opening().await?, None),
        };
        if announcement.is_none() && request_opening.is_none() && !resuming {
            return Ok(None);
        }
        // Before the session moves to a round running, since none opens.
        let latest = Some(self.history.round()).filter(|round| *round > 0);
        if let Some(reached) = self.slot().reached(latest, &[]) {
            let stopped = Finished {
                reply: String::new(),
                stopped: Some(RoundStop::ModelRequestLimit {
                    spent: reached.spent,
                    limit: reached.limit,
                }),
                reasoning: None,
            };
            return Ok(Some((stopped, self.tasks().await)));
        }
        // Refused here, with nothing opened, once the session has closed.
        let running = self.lifecycle.open_round(crate::python::host::PRIMARY)?;
        let finished = self
            .run_round(
                |omitted, notices| match &request_opening {
                    Some(opening) => {
                        orientation::child_opening(&opening.lead, &opening.detail, omitted, notices)
                    }
                    None => orientation::told(
                        orientation::opening(
                            announcement.as_deref().unwrap_or(
                                "Continue from the restored history; do not replay earlier work",
                            ),
                            omitted,
                        ),
                        notices,
                    ),
                },
                None,
                None,
            )
            .await?;
        if matches!(finished.stopped, Some(RoundStop::ModelRequestLimit { .. })) {
            self.slot().reached(Some(self.history.round()), &[]);
        }
        // Only now: a round that failed or was dropped may have left the
        // model unaware of what it announced, and the next one says it again.
        self.announcer.keep();
        if let (Some(requests), Some(opening)) = (&mut self.requests, request_opening) {
            requests.ended(opening);
        }
        // The model has yielded; what its code left running has not.
        drop(running);
        Ok(Some((finished, self.tasks().await)))
    }

    /// The tasks the agent's code left running, or `None` when the
    /// interpreter could not say.
    async fn tasks(&self) -> Option<Tasks> {
        tokio::time::timeout(TASKS_TIMEOUT, self.interpreter.tasks())
            .await
            .ok()
            .and_then(Result::ok)
    }

    /// An agent over `interpreter`, in the container named `container_name`
    /// whose workspace is `workspace`, told of the bindings and skills in
    /// `holdings`, naming its calls and counting its model requests in `slot`,
    /// and moving `lifecycle` through each round. Its system prompt ends with the repository's
    /// instructions, read through `interpreter`, when `resolved` asks for them
    /// and `workspace` holds them.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn build(
        resolved: &ResolvedAgent,
        interpreter: Interpreter,
        container_name: &str,
        workspace: Option<&Path>,
        holdings: orientation::Holdings<'_>,
        slot: CallSlot,
        lifecycle: Arc<Lifecycle>,
        resume_notice: Option<String>,
    ) -> Result<Self, AgentError> {
        let window = Window::DEFAULT;
        let instructions =
            instructions::load(&interpreter, workspace, resolved.repo_instructions).await;
        let catalog = holdings.catalog.cloned();
        let preamble = orientation::preamble(
            workspace,
            holdings,
            resolved.preamble.as_deref(),
            instructions.as_ref(),
            window,
        );
        let user = UserChannel::new(interpreter.clone(), catalog);
        Self::assemble(
            resolved,
            interpreter.clone(),
            container_name,
            preamble,
            slot,
            Announcer::new(interpreter),
            Some(user),
            None,
            lifecycle,
            resume_notice,
        )
    }

    /// A child agent over `interpreter`, its own kernel's handle, with
    /// `preamble` as its system prompt, naming its calls in `slot`, and
    /// counting what waits on its channels through `announcer`. Its rounds end
    /// early once `quiet` says it has nothing left to do. Its rounds and tool
    /// calls move no session state: the session's is the primary's.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_child(
        resolved: &ResolvedAgent,
        interpreter: Interpreter,
        container_name: &str,
        preamble: String,
        slot: CallSlot,
        announcer: Announcer,
        quiet: Quiet,
        lifecycle: Arc<Lifecycle>,
        resume_notice: Option<String>,
    ) -> Result<Self, AgentError> {
        Self::assemble(
            resolved,
            interpreter,
            container_name,
            preamble,
            slot,
            announcer,
            None,
            Some(quiet),
            lifecycle,
            resume_notice,
        )
    }

    /// Seed this agent's conversation, before its first round, with `attached`:
    /// a conversation its owner attached, judged by the model its next call
    /// starts at for what of it that model cannot be sent. Where that call
    /// starts was settled from the conversation as the agent was built
    /// ([`Pin::new`]), and is said now, when the conversation saved it.
    pub(crate) fn attach(&self, attached: Prepared) {
        let restored = attached
            .selection()
            .map(|saved| self.slot().pin().restored(saved));
        self.history.seed(attached, self.agent.model.start_built());
        if let Some(restored) = restored {
            self.history.events().emit(restored);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        resolved: &ResolvedAgent,
        interpreter: Interpreter,
        container_name: &str,
        preamble: String,
        slot: CallSlot,
        announcer: Announcer,
        user: Option<UserChannel>,
        quiet: Option<Quiet>,
        lifecycle: Arc<Lifecycle>,
        resume_notice: Option<String>,
    ) -> Result<Self, AgentError> {
        let mut preamble = preamble;
        if resume_notice.is_some() {
            preamble.push_str(
                "\n\nThis session was resumed in a new interpreter; its first new round's \
                opening holds the reset and reconciliation notice, also kept in runtime.history. \
                runtime.continuation.manifest holds the full checkpoint manifest.",
            );
        }
        let history = History::new(interpreter.clone(), Window::DEFAULT);
        // A child's calls move nothing of the session's state, which is the
        // primary's: its own rounds say what it is doing.
        let tool = SubmitPython::new(
            interpreter.clone(),
            resolved.tool_result_max_bytes,
            announcer.clone(),
            user.is_some().then(|| Arc::clone(&lifecycle)),
            slot.limit().clone(),
        );
        let interrupts = tool.interrupts();
        let definition = tool_definition(&tool);
        let overhead = budget::overhead(
            &preamble,
            [
                definition.name.as_str(),
                definition.description.as_str(),
                &definition.parameters.to_string(),
            ],
        );
        // Each candidate's budget is settled in building: the reply's reserve
        // is the ceiling that reaches the wire, which building may fill in or
        // lower.
        let agent = build::build_agent(resolved, &preamble, tool, &history, slot, overhead)?;
        // The model its first call starts at: an alias's head, or the member
        // a sticky alias's pin was restored or inherited to.
        let budget = agent.model.start_built().clone();
        let events = history.events();
        events.emit(Payload::AgentStarted {
            model: budget.model.clone(),
            python: interpreter.version().to_string(),
            container: container_name.to_string(),
            tool_call_max: resolved.tool_call_max as u64,
            tool_result_max: resolved.tool_result_max_bytes as u64,
        });
        events.emit(Payload::ModelInstructions {
            model: budget.model.clone(),
            preamble: preamble.clone(),
            tools: vec![event::ToolDefinition {
                name: definition.name.to_string(),
                description: definition.description,
                parameters: definition.parameters,
            }],
            max_tokens: budget.max_tokens,
        });
        Ok(Self {
            agent,
            history,
            tool_call_max: resolved.tool_call_max,
            interrupts,
            user,
            announcer,
            interpreter,
            lifecycle,
            quiet,
            requests: None,
            resume_notice: Arc::new(std::sync::Mutex::new(resume_notice)),
            round_gate: Arc::new(tokio::sync::Mutex::new(())),
        })
    }
}

/// Why starting an agent or a round failed.
///
/// Crate-private: the harness carries it inside an opaque
/// [`Failure`](crate::harness::Failure), so no variant is a commitment.
/// rig's errors are rendered to text on the way in rather than carried, so a
/// rig release cannot change what crosses the boundary.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentError {
    #[error(transparent)]
    Resolve(#[from] LlmResolveError),

    /// Boxed, as the largest of these: the harness hands this back in every
    /// `Err`, so its size is what each fallible call returns.
    #[error(transparent)]
    Outrig(Box<OutrigError>),

    #[error(transparent)]
    Interpreter(#[from] InterpreterError),

    #[error("the session is paused for a continuation cut")]
    Paused,

    /// The session was closed to new work before the round opened.
    #[error(transparent)]
    Closed(Closed),

    /// The interpreter did not say what waits on the agent's channels.
    #[error("the Python interpreter did not say what messages are waiting within {0:?}")]
    Unanswered(Duration),

    /// A model call failed before the round ran any Python. The messages the
    /// round announced are unread and still queued, and the next round
    /// announces them again.
    ///
    /// This text is read by the person at the session rather than by the
    /// model, so it speaks of the agent in the third person and of the
    /// messages as theirs.
    #[error(
        "a model call failed: {0}. Nothing ran and the agent has not read your messages, which \
         are still queued. Send any message to try again"
    )]
    Prompt(String),

    /// A model call failed after the round had run Python. What ran is kept
    /// in the conversation, and a message that repeated an earlier one would
    /// ask for it again.
    #[error(
        "a model call failed after the agent ran Python: {0}. What ran is kept in the \
         conversation, and the messages the agent had not read are still queued. Send a message \
         to continue, but not a copy of an earlier one: the agent would do that work again"
    )]
    PromptAfterWork(String),

    /// [`Prompt`](Self::Prompt) for a failure that does not clear on its own: a
    /// key every model refuses, a model that does not exist. The same call
    /// fails the same way until the configuration changes, which takes a new
    /// session.
    #[error(
        "a model call failed: {0}. Sending another message fails the same way until the cause \
         is fixed. Fix what the error names, then start a new session"
    )]
    PromptTerminal(String),

    /// [`PromptAfterWork`](Self::PromptAfterWork) for a failure that does not
    /// clear on its own.
    #[error(
        "a model call failed after the agent ran Python: {0}. What ran is kept in the \
         conversation, but sending another message fails the same way until the cause is fixed. \
         Fix what the error names, then start a new session"
    )]
    PromptAfterWorkTerminal(String),

    /// [`Prompt`](Self::Prompt) or [`PromptAfterWork`](Self::PromptAfterWork),
    /// the one it holds, for a call the provider would not answer for what
    /// it carried: a reply it ended with `content_filter` or `refusal`, or a
    /// `400` naming its content policy, sent
    /// once more without the turn's results and refused again. Worded as the
    /// one it holds; a child's runner does not send the round again.
    #[error(transparent)]
    Refused(Box<AgentError>),
}

impl AgentError {
    /// Whether the round had already run Python when it failed.
    pub(crate) fn ran_python(&self) -> bool {
        match self {
            AgentError::PromptAfterWork(_) | AgentError::PromptAfterWorkTerminal(_) => true,
            AgentError::Refused(failed) => failed.ran_python(),
            _ => false,
        }
    }
}

impl From<OutrigError> for AgentError {
    fn from(e: OutrigError) -> Self {
        AgentError::Outrig(Box::new(e))
    }
}

/// Rendered rather than carried: a `PromptError` holds rig's types and, on some
/// paths, the whole conversation.
impl From<PromptError> for AgentError {
    fn from(e: PromptError) -> Self {
        AgentError::Prompt(retry::prompt_failure_text(&e))
    }
}

#[cfg(test)]
pub(crate) mod mock_http;

#[cfg(test)]
#[path = "agent_tests.rs"]
mod agent_tests;

#[cfg(test)]
#[path = "children_tests.rs"]
mod children_tests;

#[cfg(test)]
#[path = "attach_tests.rs"]
mod attach_tests;

#[cfg(test)]
#[path = "typed_tests.rs"]
mod typed_tests;

#[cfg(test)]
#[path = "invoke_tests.rs"]
mod invoke_tests;

#[cfg(test)]
#[path = "instance_tests.rs"]
mod instance_tests;

#[cfg(test)]
#[path = "owned_tests.rs"]
mod owned_tests;

#[cfg(test)]
#[path = "facilities_tests.rs"]
mod facilities_tests;

#[cfg(test)]
#[path = "self_tests.rs"]
mod self_tests;

#[cfg(test)]
#[path = "contributions_tests.rs"]
mod contributions_tests;

#[cfg(test)]
#[path = "root_tests.rs"]
mod root_tests;

#[cfg(test)]
#[path = "external_tests.rs"]
mod external_tests;

#[cfg(test)]
#[path = "external_request_tests.rs"]
mod external_request_tests;
#[cfg(test)]
mod question_tests;

#[cfg(test)]
#[path = "external_positions_tests.rs"]
mod external_positions_tests;

#[cfg(test)]
#[path = "stop_tests.rs"]
mod stop_tests;

#[cfg(test)]
#[path = "roster_tests.rs"]
mod roster_tests;

#[cfg(test)]
#[path = "limit_tests.rs"]
mod limit_tests;

#[cfg(test)]
#[path = "selection_tests.rs"]
mod selection_tests;

#[cfg(test)]
mod plans_tests;

#[cfg(test)]
mod resume_tests;

#[cfg(test)]
mod resume_acceptance_tests;
