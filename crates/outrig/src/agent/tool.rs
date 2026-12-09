//! `submit_python`: the model's one tool, which runs source in the session's
//! interpreter and hands back what happened.
//!
//! Every outcome the host can report comes back as text the model reads,
//! including the ones that are not successes. Code that raises is a result, not
//! a tool failure -- the traceback is what the model needs -- and an outcome the
//! host cannot vouch for says so in words that forbid running it again, since
//! nothing is ever rolled back. Only a submission that could not be made at all
//! is a tool error.
//!
//! The wait is `recovery`'s, so a call that the user interrupts, or whose
//! code the host finds spinning, still ends with the execution's own outcome
//! -- and says what was done to it.
//!
//! A message the user sent while the call ran is announced at the head of its
//! result, by channel and count: the model reads that it is waiting, and reads
//! the message itself only with code.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rig::tool::{Tool, ToolContext, ToolErrorKind, ToolExecutionError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};

use super::channel::Announcer;
use super::request_limit::RequestLimit;
use crate::harness::ClosedBy;
use crate::harness::event::{Payload, SessionState};
use crate::harness::lifecycle::Lifecycle;
use crate::python::host::{ExecId, Interpreter, InterpreterError, Late, Outcome, Report, Unknown};
use crate::python::recovery::{self, ATTEMPTS, GaveUp, Press, Presses, Verdict, Waited};

/// What the model calls the tool.
pub(crate) const NAME: &str = "submit_python";

/// What a run that showed nothing reads as, so a successful call is never an
/// empty string the model has to guess the meaning of.
const NO_OUTPUT: &str = "(no output)";

/// The schema advertises `additionalProperties: false` and the struct carries
/// `deny_unknown_fields` to match, so the decoder is never laxer than the
/// published contract. rig decodes the arguments: blank or `null` ones decode
/// as `{}`, which then fails for the missing `source` as invalid arguments
/// rather than as malformed JSON, and arguments that are no object never
/// reach the tool.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Args {
    pub(crate) source: String,
}

/// Why a submission could not be made at all: the one outcome that is the
/// tool's failure rather than the code's. Code that raises is a result.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SubmitError {
    #[error(transparent)]
    Interpreter(#[from] InterpreterError),
}

/// Where the user's interrupt goes: the execution a call is waiting on, and
/// the turn that call belongs to. Shared by the tool, the round's hook, and
/// whoever relays the interrupts, which does so while the round runs.
#[derive(Clone, Default)]
pub(crate) struct Interrupts {
    presses: Presses,
    /// Provider id for the next dispatched call; taken before submitting.
    call: Arc<Mutex<Option<String>>>,
    /// Set once the user has stopped a call. The turn's later calls are then
    /// not run, so nothing the model wrote after the stopped call runs before
    /// it has read how that call ended.
    turn_stopped: Arc<AtomicBool>,
}

impl Interrupts {
    pub(crate) fn set_call(&self, call: Option<String>) {
        *self.call.lock().unwrap_or_else(|e| e.into_inner()) = call;
    }

    fn take_call(&self) -> Option<String> {
        self.call.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Relay an interrupt to the execution a call is waiting on, returning
    /// what that does as a sentence for the user; `None` if no call is
    /// waiting.
    pub(crate) fn press(&self) -> Option<String> {
        Some(match self.presses.press()? {
            Press::Stop(id) => format!(
                "stopping execution {id} -- the model will see how it ended (interrupt again to \
                 stop waiting for it)"
            ),
            Press::GiveUp(id) => format!(
                "no longer waiting for execution {id}: it keeps the interpreter until it finishes"
            ),
        })
    }

    /// Stop the execution left holding `interpreter`'s slot with nothing
    /// waiting for it, and say so as a sentence for the user; `None` if there
    /// is none. What [`Session::stop_held`](crate::harness::Session::stop_held)
    /// does, phrased beside what a press says.
    pub(crate) fn stop_held(&self, interpreter: &Interpreter) -> Option<String> {
        let holder = recovery::stop_abandoned(interpreter)?;
        Some(format!(
            "stopping execution {holder}, which holds the interpreter with nothing waiting for \
             it -- the model will see how it ended with a later call"
        ))
    }

    /// Whether the user has stopped a call in the current turn.
    pub(crate) fn turn_stopped(&self) -> bool {
        self.turn_stopped.load(Ordering::SeqCst)
    }

    /// A new turn starts with nothing stopped.
    pub(crate) fn clear_turn(&self) {
        self.turn_stopped.store(false, Ordering::SeqCst);
        self.set_call(None);
    }
}

/// The tool, holding the interpreter it submits to and the byte ceiling on
/// what it hands back.
pub(crate) struct SubmitPython {
    interpreter: Interpreter,
    result_max_bytes: usize,
    /// Late results taken from the interpreter that the last result had no
    /// room to report. `take_late` hands each out once, so they are held here
    /// and lead the next result rather than being lost.
    unreported: Mutex<Vec<Late>>,
    interrupts: Interrupts,
    /// The session's state, which a submission moves to executing and back:
    /// the primary agent's, and no child's.
    lifecycle: Option<Arc<Lifecycle>>,
    /// What the model has been told of what waits on the agent's channels.
    announcer: Announcer,
    /// The agent's count of model requests, whose warnings and notices a
    /// result carries.
    limit: RequestLimit,
}

impl SubmitPython {
    pub(crate) fn new(
        interpreter: Interpreter,
        result_max_bytes: usize,
        announcer: Announcer,
        lifecycle: Option<Arc<Lifecycle>>,
        limit: RequestLimit,
    ) -> Self {
        Self {
            interpreter,
            result_max_bytes,
            unreported: Mutex::new(Vec::new()),
            interrupts: Interrupts::default(),
            lifecycle,
            announcer,
            limit,
        }
    }

    /// Where presses reach this tool's calls.
    pub(crate) fn interrupts(&self) -> Interrupts {
        self.interrupts.clone()
    }

    /// A line for each live object a host program injected since the model
    /// was last told, then one saying what waits on the agent's channels, if
    /// anything arrived since the model was last told, then each warning or
    /// notice of the agent's model requests not yet told: what it delivers,
    /// then how to go on. Nothing when there is none of these. Never an error:
    /// the result matters more, and an announcement missed here is made by a
    /// later call or the next round.
    async fn announcement(&self) -> String {
        let mut text: String = self
            .announcer
            .injections()
            .iter()
            .map(|line| format!("[{line}]\n"))
            .collect();
        match self.announcer.arrived().await {
            Ok(Some(waiting)) => text.push_str(&format!("[{waiting}]\n")),
            Ok(None) => {}
            Err(e) => tracing::debug!("not announcing what waits: {e}"),
        }
        for notice in self.limit.take_notices() {
            text.push_str(&notice);
            text.push('\n');
        }
        text
    }

    /// As if an earlier result had had no room for `late`.
    #[cfg(test)]
    pub(crate) fn with_unreported(self, late: Vec<Late>) -> Self {
        *self
            .unreported
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = late;
        self
    }
}

impl Tool for SubmitPython {
    const NAME: &'static str = NAME;
    type Args = Args;
    type Output = ToolOutput;
    type Error = SubmitError;

    fn description(&self) -> String {
        // Only the primary has a user who can interrupt it, just as only its
        // calls move the session's lifecycle.
        let interrupt = if self.lifecycle.is_some() {
            "only the user's Ctrl-C ends a bare `await` of it"
        } else {
            "only your owner's release or the session's close ends a bare `await` of it"
        };
        format!(
            "Run Python in this session's persistent interpreter, inside the project's container. \
             Top-level `await` is supported. Names you bind stay bound for later calls, and a \
             trailing expression echoes its repr. Code that raises comes back as its traceback \
             rather than as a tool failure, so read it and carry on. Nothing is rolled back: \
             whatever ran before an error happened. The ordinary standard library is here -- \
             pathlib, open(), subprocess, asyncio, json -- operating on the container. Output is \
             bounded, but the values behind it are not: keep a large value bound to a name and print \
             the part you need. Code that keeps the event loop from \
             turning while it keeps a CPU busy is taken for a runaway after about half a minute \
             and interrupted. Waiting on a subprocess or a sleep is not one, and {interrupt}: \
             run long work -- a test suite, a build, a network \
             call -- as a task, `t = asyncio.create_task(asyncio.to_thread(...), name=\"tests\")`, \
             and wait with \
             `await runtime.wait({{t}}, timeout=...)`."
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": "Python source to run. May be several lines."
                }
            },
            "required": ["source"],
            "additionalProperties": false
        })
    }

    // No `annotations`: unset, they read as a tool that is not read-only,
    // destructive and open-world, which is what arbitrary Python is. Stating
    // them would also start serializing them into the tool's definition.

    /// The error as the model reads it: its own text, which names the cause,
    /// where rig's default would say only that the tool failed.
    fn map_error(&self, error: SubmitError) -> ToolExecutionError {
        ToolExecutionError::new(ToolErrorKind::Other, error.to_string()).with_source(error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        Args { source }: Args,
    ) -> Result<ToolOutput, SubmitError> {
        {
            let events = self.interpreter.events();
            let execution = match self
                .interpreter
                .submit_call(&source, self.interrupts.take_call())
            {
                Ok(execution) => execution,
                // Refused at the close: the model reads why, and that nothing
                // more will run, and can say so in its reply.
                Err(InterpreterError::Closed(closed)) => {
                    return Ok(ToolOutput::text(refused(closed.by())));
                }
                // Nothing was sent, so this one is a failure of the tool rather
                // than an outcome of the code.
                Err(e) => return Err(e.into()),
            };
            let id = execution.id();
            tracing::debug!(execution = %id, "submitted");
            // Only source that went to run is executing: a refusal is the
            // model's to read. Interrupts reach it from the start, since that
            // is what a person interrupts.
            let queued = execution.queued();
            let waiting = queued.then(|| self.interrupts.presses.waiting_on(id));
            let lifecycle = self.lifecycle.as_ref().filter(|_| queued);
            if let Some(lifecycle) = lifecycle {
                lifecycle.set(SessionState::Executing);
            }
            let settled =
                recovery::settle(&self.interpreter, execution, &self.interrupts.presses).await;
            if let Some(lifecycle) = lifecycle {
                lifecycle.set(SessionState::RoundRunning);
            }
            // From what was done rather than from the press, which may have
            // lost the race to the outcome and done nothing.
            if settled.waited.user_stopped {
                self.interrupts.turn_stopped.store(true, Ordering::SeqCst);
            }
            // Nothing is waiting on Python from here, so a press while the
            // interpreter is asked what waits finds no call and drops the round.
            drop(waiting);
            // The outcome is this call's alone until it is handed back, and the
            // question below is an await: kept as a late result if the round
            // is dropped there, as one nobody waited for is.
            let unhanded = Unhanded::new(&self.interpreter, id, &settled.outcome);
            // Asked before the lock below is taken, which cannot be held across
            // an await.
            let announcement = self.announcement().await;
            unhanded.handed();
            // Taken after the outcome, so anything that arrived while this ran
            // is reported now rather than a call later -- after whatever an
            // earlier result had no room for, which is older.
            let mut unreported = self
                .unreported
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut late = std::mem::take(&mut *unreported);
            late.extend(self.interpreter.take_late());
            // Ahead of the rest and outside its bound, so no cut takes it.
            let (text, rest, cut) = render_measured(
                late,
                &settled.outcome,
                settled.waited,
                self.result_max_bytes.saturating_sub(announcement.len()),
            );
            *unreported = rest;
            if let Some(Cut { size, max, kept }) = cut {
                events.emit(Payload::ToolResultTruncated {
                    execid: id.public(),
                    size: size as u64,
                    max: max as u64,
                    kept: kept as u64,
                });
            }
            Ok(ToolOutput::text(if announcement.is_empty() {
                text
            } else {
                announcement + &text
            }))
        }
    }
}

/// What a submission refused at the session's close reads as: nothing from it
/// ran, nothing more will, and why.
fn refused(by: &ClosedBy) -> String {
    format!(
        "[outrig] not run: this session is closing -- {by} -- so no code runs from here on. \
         Nothing from this call ran. Finish your reply without submitting more."
    )
}

/// An outcome a call holds between its code reporting and its result being
/// handed back. Dropped in between -- its round was dropped -- it is kept for a
/// later call to report as a late result: the execution is over, so no reply
/// is coming to report it instead.
struct Unhanded<'a> {
    interpreter: &'a Interpreter,
    late: Option<Late>,
}

impl<'a> Unhanded<'a> {
    fn new(interpreter: &'a Interpreter, id: ExecId, outcome: &Outcome) -> Self {
        // An outcome with nothing to report, or one still to come as a late
        // reply, needs no keeping.
        let late = matches!(outcome, Outcome::Ok(_) | Outcome::Error { .. }).then(|| Late {
            id,
            outcome: outcome.clone(),
        });
        Self { interpreter, late }
    }

    /// The result is being handed back; nothing to keep.
    fn handed(mut self) {
        self.late = None;
    }
}

impl Drop for Unhanded<'_> {
    fn drop(&mut self) {
        if let Some(late) = self.late.take() {
            self.interpreter.keep_late(late);
        }
    }
}

/// The longest traceback line a status repeats.
const EXCEPTION_LINE_MAX: usize = 300;

/// Room kept in the status for the line saying how many late results wait for
/// a later call.
const UNREPORTED_NOTICE_MAX: usize = 96;

/// [`render_measured`], for a test that has no use for what it cut.
#[cfg(test)]
pub(crate) fn render(
    late: Vec<Late>,
    outcome: &Outcome,
    waited: Waited,
    max: usize,
) -> (String, Vec<Late>) {
    let (text, unreported, _) = render_measured(late, outcome, waited, max);
    (text, unreported)
}

/// What [`truncate_measured`] cut, as its marker reports it: bytes in, the
/// bound, and the bytes kept ahead of the marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cut {
    pub(crate) size: usize,
    pub(crate) max: usize,
    pub(crate) kept: usize,
}

/// What the model reads for `outcome`, with what the host did to it while it
/// waited, and for any results that arrived with nobody waiting for them, in
/// at most `max` bytes.
///
/// It comes in two parts. The status says how each execution ended -- raised,
/// refused, unknown and not to be re-run -- and is kept whole. The detail is
/// what they printed and the traceback, and it is what gets cut to fit. Cutting
/// the tail of one string instead would take a trailing traceback with it,
/// and with it the only sign that the code raised.
///
/// A late result goes in the next tool result because that is where the
/// interpreter's own between-execution output already travels, and a model
/// that was told an execution's outcome was unknown is owed the answer the
/// first time there is somewhere to put it. Late statuses are added whole, in
/// order, while they fit; those that do not are counted in the status and
/// handed back, for the caller to report next time. At the smallest ceiling
/// config allows there is room for the current status and at least one.
///
/// What the bound cut, if anything, comes back too, for the event log.
pub(crate) fn render_measured(
    mut late: Vec<Late>,
    outcome: &Outcome,
    waited: Waited,
    max: usize,
) -> (String, Vec<Late>, Option<Cut>) {
    let current = render_outcome(outcome, waited);
    let mut status = String::new();
    if let Some(line) = &current.status {
        status.push_str(line);
        status.push('\n');
    }
    let mut shown = 0;
    for record in &late {
        let line = format!(
            "[execution {}, whose call stopped waiting for it, has since finished: {}]\n",
            record.id,
            summary(&record.outcome),
        );
        if status.len() + line.len() + UNREPORTED_NOTICE_MAX > max {
            break;
        }
        status.push_str(&line);
        shown += 1;
    }
    let unreported = late.split_off(shown);
    if !unreported.is_empty() {
        let _ = writeln!(
            status,
            "[{} more results that arrived late will be reported with a later call]",
            unreported.len()
        );
    }

    let mut detail = String::new();
    if !late.is_empty() && !current.detail.is_empty() {
        detail.push_str("[this call]\n");
    }
    detail.push_str(&current.detail);
    for record in &late {
        let rendered = render_outcome(&record.outcome, Waited::default()).detail;
        if !rendered.is_empty() {
            push_block(
                &mut detail,
                &format!("[execution {}]\n{rendered}", record.id),
            );
        }
    }

    // Only a ceiling far below config's floor leaves no room past the current
    // status; cut it rather than exceed the bound.
    let (text, cut) = if status.len() >= max {
        truncate_measured(&status, max)
    } else {
        let (detail, cut) = truncate_measured(&detail, max - status.len());
        status.push_str(&detail);
        (status, cut)
    };
    (text, unreported, cut)
}

/// One outcome, split into what must survive any bound and what may be cut.
struct Rendered {
    /// How it ended, when that is not simply "it ran": one short paragraph.
    status: Option<String>,
    detail: String,
}

/// How a late result ended, as one phrase.
fn summary(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Ok(_) => "it ran to completion".to_string(),
        Outcome::Error { traceback, .. } => format!("it raised {}", exception_line(traceback)),
        Outcome::Refused { .. } => "it was not run".to_string(),
        Outcome::Unknown(_) => "its outcome is unknown".to_string(),
    }
}

/// What a runaway's status adds, so the model does not write another.
const RUNAWAY_ADVICE: &str = "Run long computations as a task, \
     `asyncio.create_task(asyncio.to_thread(...), name=\"tests\")`, which keeps the loop turning, \
     and wait on it \
     with `runtime.wait` and a `timeout=`.";

/// What stopping Python leaves running.
const ORPHANS: &str = "Stopping Python does not stop the processes or threads it started, which \
     may still be running.";

/// What the host did while it waited, then how the code ended -- `raised`, or
/// run to completion -- as one status; `None` when the host did nothing.
///
/// A runaway interrupt is described without naming its target. It may have
/// ended this code, a task another execution left running, or neither, since
/// code can catch it; the outcome and the output say which.
fn stopped(waited: Waited, raised: Option<&str>) -> Option<String> {
    const RUNAWAY: &str = "the event loop stopped answering while a CPU stayed busy, and OutRig \
         interrupted the code spinning on it";
    Some(
        match (waited.user_stopped, waited.runaway_interrupted, raised) {
            (false, false, _) => return None,
            (true, false, Some(raised)) => {
                format!(
                    "[the user interrupted this call, and this code raised {raised}. {ORPHANS}]"
                )
            }
            (true, false, None) => {
                "[the user interrupted this call, but it ran to completion]".into()
            }
            (false, true, Some(raised)) => {
                format!("[this code raised {raised}: {RUNAWAY}. {RUNAWAY_ADVICE}]")
            }
            (false, true, None) => {
                format!(
                    "[during this call {RUNAWAY}; the call then ran to completion. {RUNAWAY_ADVICE}]"
                )
            }
            (true, true, ended) => format!(
                "[the user interrupted this call, and {RUNAWAY}; {}. {ORPHANS} {RUNAWAY_ADVICE}]",
                match ended {
                    Some(raised) => format!("this code raised {raised}"),
                    None => "the call then ran to completion".to_string(),
                }
            ),
        },
    )
}

fn render_outcome(outcome: &Outcome, waited: Waited) -> Rendered {
    match outcome {
        Outcome::Ok(report) => {
            let text = render_report(report);
            Rendered {
                status: stopped(waited, None),
                detail: if text.trim().is_empty() {
                    NO_OUTPUT.to_string()
                } else {
                    text
                },
            }
        }
        Outcome::Error { report, traceback } => {
            let mut detail = render_report(report);
            push_block(&mut detail, traceback);
            let raised = exception_line(traceback);
            Rendered {
                status: Some(
                    stopped(waited, Some(raised))
                        .unwrap_or_else(|| format!("[this code raised {raised}]")),
                ),
                detail,
            }
        }
        Outcome::Refused {
            holder,
            checked: Some(verdict),
        } => Rendered {
            status: Some(format!(
                "Not run: execution {holder} still holds the interpreter, which runs one \
                 execution at a time, and nothing is waiting for it any more. {} Nothing from \
                 this call ran.",
                match verdict {
                    Verdict::Spinning => format!(
                        "OutRig found it spinning and has interrupted it; if that ends it, its \
                         result will be reported with a later call. {RUNAWAY_ADVICE}"
                    ),
                    Verdict::Blocked => "It is blocked in a call such as a subprocess wait or \
                                         a sleep, and frees the interpreter when that returns."
                        .into(),
                    Verdict::Turning => "It is suspended on an await that has not resolved.".into(),
                    Verdict::Starved => "The interpreter is not answering at all: native code \
                                         is holding it, and nothing can interrupt that."
                        .into(),
                }
            )),
            detail: String::new(),
        },
        Outcome::Refused { holder, .. } => Rendered {
            status: Some(format!(
                "Not run: execution {holder} has not finished, and the interpreter runs one \
                 execution at a time. Nothing from this call ran. Its result will be reported \
                 with a later call."
            )),
            detail: String::new(),
        },
        Outcome::Unknown(Unknown::Exited { id, cause }) => Rendered {
            status: Some(format!(
                "The outcome of execution {id} is unknown: the Python interpreter exited before \
                 it reported. Some or all of what it does may have happened. Check for its \
                 effects rather than running it again. The interpreter is gone, so later calls \
                 will fail."
            )),
            detail: format!("How it exited: {cause}"),
        },
        Outcome::Unknown(Unknown::Unresolved { id }) => Rendered {
            status: Some(format!(
                "The outcome of execution {id} is unknown: {}. It may still be running, and \
                 holds the interpreter until it finishes, so later calls are refused until \
                 then. Do not run it again; its result will be reported with a later call.",
                match waited.gave_up {
                    Some(GaveUp::User) => {
                        "the user interrupted it twice, and the host stopped waiting for it".into()
                    }
                    Some(GaveUp::Runaway) => format!(
                        "its event loop kept spinning through {ATTEMPTS} interrupts, and the \
                         host stopped waiting for it"
                    ),
                    None => "the host stopped waiting for it".to_string(),
                }
            )),
            detail: String::new(),
        },
    }
}

/// The traceback's last line -- the exception and its message -- bounded.
///
/// A group's traceback ends in a box border, so [`group_line`] is read first. A
/// note on a plain exception, or a cut tail, is still read as its last line.
fn exception_line(traceback: &str) -> &str {
    let line = group_line(traceback)
        .or_else(|| traceback.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("an exception")
        .trim();
    &line[..floor_char_boundary(line, line.len().min(EXCEPTION_LINE_MAX))]
}

/// The group's own line -- `ExceptionGroup: ...` -- when the traceback ends in
/// an exception group, whose lines all start with two spaces and a `|` or `+`.
///
/// Frames are indented past the bar, so the first `  | ` line that is not is
/// the group's, above any note. A traceback the interpreter cut ends in a line
/// of its own, outside the box, so it names no group: the group may be only the
/// cause of an exception the cut took.
fn group_line(traceback: &str) -> Option<&str> {
    let mut own = None;
    for line in traceback.lines() {
        if line.starts_with("  ") && line.trim_start().starts_with(['|', '+']) {
            if own.is_none()
                && let Some(rest) = line.strip_prefix("  | ")
                && rest.starts_with(|first: char| !first.is_whitespace())
            {
                own = Some(rest);
            }
        } else {
            own = None;
        }
    }
    own
}

/// What an execution wrote, then what it lost past the bound, then what
/// earlier executions wrote since, each labeled with the execution to blame.
fn render_report(report: &Report) -> String {
    let mut text = report.output.clone();
    if report.dropped > 0 {
        push_block(
            &mut text,
            &format!("[{} more bytes of output were dropped]", report.dropped),
        );
    }
    for background in &report.background {
        let mut section = match background.id {
            Some(id) => format!(
                "[output from execution {id}, written after it reported]\n{}",
                background.output
            ),
            None => format!(
                "[output from your construction, before your first round]\n{}",
                background.output
            ),
        };
        if background.dropped > 0 {
            push_block(
                &mut section,
                &format!("[{} more bytes were dropped]", background.dropped),
            );
        }
        push_block(&mut text, &section);
    }
    text
}

/// Append `block` on a line of its own.
fn push_block(text: &mut String, block: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(block);
}

/// [`truncate_measured`], for a test that has no use for what it cut.
#[cfg(test)]
pub(crate) fn truncate_for_llm(result: &str, max: usize) -> String {
    truncate_measured(result, max).0
}

/// Bound `result` to `max` bytes, ending a cut one with a marker saying what
/// was cut and what to do instead, and say what was cut.
///
/// Copied from `outrig-cli`'s `rig_tool.rs`, whose marker advises narrowing a
/// query; this one's advises printing less.
fn truncate_measured(result: &str, max: usize) -> (String, Option<Cut>) {
    if result.is_empty() || result.len() <= max {
        return (result.to_string(), None);
    }
    let original_len = result.len();
    let cut_at = |kept| {
        Some(Cut {
            size: original_len,
            max,
            kept,
        })
    };
    if max == 0 {
        return (String::new(), cut_at(0));
    }

    let mut cut = max.saturating_sub(truncation_marker(original_len, max, 0).len());
    loop {
        cut = floor_char_boundary(result, cut.min(result.len()));
        let marker = truncation_marker(original_len, max, cut);
        if marker.len() >= max {
            return (truncate_marker(&marker, max), cut_at(0));
        }

        let content_budget = max - marker.len();
        if cut <= content_budget {
            let mut truncated = String::with_capacity(cut + marker.len());
            truncated.push_str(&result[..cut]);
            truncated.push_str(&marker);
            debug_assert!(truncated.len() <= max);
            return (truncated, cut_at(cut));
        }

        cut = content_budget;
    }
}

fn truncation_marker(original_len: usize, max: usize, kept: usize) -> String {
    let dropped = original_len.saturating_sub(kept);
    format!(
        concat!(
            "\n\n[outrig: tool result truncated]\n",
            "  original size: {original_len} bytes\n",
            "  max:           {max} bytes\n",
            "  kept:          first {kept} bytes; trailing {dropped} bytes dropped.\n\n",
            "  This result was larger than the configured max. Print less: slice or\n",
            "  summarize the value, or keep it bound to a name and look at the part\n",
            "  you need. Printing the same thing again will be truncated the same way.",
        ),
        original_len = original_len,
        max = max,
        kept = kept,
        dropped = dropped,
    )
}

fn truncate_marker(marker: &str, max: usize) -> String {
    let cut = floor_char_boundary(marker, max.min(marker.len()));
    marker[..cut].to_string()
}

fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    while !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}
