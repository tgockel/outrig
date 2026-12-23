//! `outrig run-new`: an interactive session whose agent acts by writing Python.
//!
//! The loop lives in `outrig`, and this module and `converse` are the terminal
//! around it: the session is started, driven, watched and stopped through
//! [`outrig::harness`] and nothing else of the loop, as any other owner of one
//! would. It shares none of `run`'s session setup, and `run`'s code is left
//! exactly as it was. Nor does it share `run`'s REPL, which reads a line only
//! between rounds: here what the user types reaches the agent's `user`
//! channel while a round runs, too.
//!
//! **The configuration's MCP servers start with the session, as services**,
//! under its rules -- a server holding a credential never in the session's own
//! container -- and one line each says how each start ended: see
//! [`harness::container_spec`], which describes the container, and
//! [`SessionBuilder::mcp`].
//!
//! The session is recorded like any other, in the order that keeps
//! `session.json` honest: the record is written once the interpreter is up,
//! carrying the container name the session reports, so a live record always
//! has a container behind it. The container is `outrig-<sid>`, labeled
//! `org.outrig.session=<sid>`, as `run`'s is: the session id reaches the
//! launch through its `LaunchSpec`, and `discard` and `clean` read the name
//! back to tell a live session from a finished one. Until the record is
//! written, the session directory is held by a lock instead, so nothing else
//! starts a session in it meanwhile.
//!
//! It leaves through the session's report: acknowledged `/sleep`, `/quit`, end of input, or a second
//! Ctrl-C at the prompt close the session to new work, stop it, print what the
//! report found, and exit with the status the report decides. A conversation
//! that fails, or a record that cannot be written, closes the session the same
//! way, and its error is printed after the report.
//!
//! On a terminal the conversation is held on a [`screen`]: a status line and an
//! input box below a conversation that keeps only what the user and the agent
//! sent each other. Anywhere else it is plain lines, as `converse` describes.

use std::ffi::OsString;
use std::fs::File;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use clap::Parser;
use nix::fcntl::{Flock, FlockArg};
use outrig::config::{Config, EnvSecrets, EventsMode, HOST_GRACE_SECS_CEILING, ImageConfig};
use outrig::error::IoPathExt;
use outrig::harness::{
    self, DEFAULT_DRAIN, McpOutcomeKind, McpServiceOutcome, Progress,
    SessionBuilder, Step, Verdict,
};
use outrig::image::{self, BuildOutput, ImageTag};
use outrig::LaunchSpec;

use crate::builtin_image;
use crate::cli::report::{Summary, render_report, summarize};
use crate::cli::log_divert::LogWriter;
use crate::cli::session_setup::{ProgressSpan, Say};
use crate::cli::signals::{EndSignal, Signals, session_ending_line};
use crate::error::{CliError, OutrigError, Result};
use crate::cli::eprint_best_effort;
use crate::paths::{
    PinnedMount, RepoConfig, default_session_root, pin_default_workspace,
    pin_repo_declared_mounts, recheck_pinned_mounts, refuse_mount_field_separators,
    refuse_workspace_field_separator, warn_if_global_config_is_hard_linked,
};
use crate::session::{self, Session, SessionId, SessionLock, SessionStore, resolve_session_root};

use self::converse::{Conversed, Frontend, Interrupts};
use self::output::{Failures, Output};
use self::screen::{Screen, Started};

pub(crate) mod approve;
mod converse;
mod plans;
mod output;
mod screen;
mod storage;

/// How long what the start said is waited for before the screen takes the
/// terminal. The screen draws on `/dev/tty` apart from `Output`'s writers, so
/// a banner still being written would land on its first frame; past this, the
/// session is in plain lines instead.
const HANDOFF_GRACE: Duration = Duration::from_secs(2);

/// How long, once the session is stopped and its record finished, the report
/// is waited for. A destination that has stopped -- a pager paused, a pipe
/// nobody reads -- delays what is printed and not the exit, so the wait ends
/// here with whatever was not written left unsaid.
const REPORT_GRACE: Duration = Duration::from_secs(5);

/// The ids of [`RunNewArgs`]' session flags, which a program, choosing its own session's inputs,
/// refuses. Listed rather than named as a group, so that clap's refusal names the flag given
/// rather than every flag in the group.
const SESSION_FLAGS: [&str; 5] = ["agent", "model", "image", "session_dir", "resume"];

#[derive(Debug, Parser)]
pub struct RunNewArgs {
    /// Pick an `[agents.<name>]` block. Defaults to `default-agent` from
    /// config; with neither, the session runs with no agent preamble.
    #[arg(long, value_name = "NAME")]
    pub agent: Option<String>,

    /// Pick a `[models.<name>]` block for this run. Overrides the agent's
    /// `model` and the top-level `default-model`.
    #[arg(long, value_name = "NAME")]
    pub model: Option<String>,

    /// Pick an `[images.<name>]` block. Overrides the agent's `image` and the
    /// top-level `default-image`. Unlike `outrig run`, a local image ref that
    /// no block names is not accepted.
    #[arg(long, value_name = "NAME")]
    pub image: Option<String>,

    /// Write the session into this directory, which must be empty or not exist
    /// yet (it is created, with any missing parents). The session root gets a
    /// symlink at `<root>/<sid>` pointing at this path.
    #[arg(long = "session-dir", value_name = "PATH")]
    pub session_dir: Option<PathBuf>,

    /// Resume a published checkpoint directory (continuation/<sequence>), in a new
    /// interpreter. Keep differing workspace files; report them in the reset notice.
    #[arg(long, value_name = "DIRECTORY")]
    pub resume: Option<PathBuf>,

    /// With a script: the host Python name on PATH or path (for example python3 or .venv/bin/python).
    /// Overrides global `[host] python`; the static payload is the default.
    /// Requires CPython >=3.12,<3.14. The agent's interpreter is unchanged.
    #[arg(long, value_name = "PATH", requires = "program")]
    pub python: Option<PathBuf>,

    /// With a script: how many seconds the program has to end on its own after the first SIGINT
    /// or SIGTERM forwarded to it, before its process group is stopped -- SIGTERM, five seconds,
    /// SIGKILL. Time spent shutting down a session the program asked to shut down does not count.
    /// Overrides `[host] grace-secs`; 5 when neither is given.
    #[arg(
        long,
        value_name = "SECS",
        requires = "program",
        value_parser = clap::value_parser!(u64).range(..=HOST_GRACE_SECS_CEILING)
    )]
    pub grace: Option<u64>,

    /// A Python program to run on the host, then its own arguments (preview). Everything after
    /// it is the program's, `--help` and OutRig's own flags included.
    #[arg(
        value_name = "SCRIPT",
        trailing_var_arg = true,
        conflicts_with_all = SESSION_FLAGS
    )]
    pub program: Vec<OsString>,
}

/// Run one `outrig run-new` invocation end to end. Returns the process exit
/// code. With `verbose`, a screen shows the agent's working in the
/// conversation too.
pub async fn execute(
    repo: &RepoConfig,
    global_cfg_path: Option<&Path>,
    session_root_flag: Option<&Path>,
    args: &RunNewArgs,
    verbose: u8,
) -> Result<i32> {
    // Read and authenticate the directory before config resolution or any image/container work.
    let resume = args
        .resume
        .as_deref()
        .map(storage::resume_package)
        .transpose()
        .map_err(OutrigError::Configuration)?;
    let repo_root = repo.root.clone();
    let span = ProgressSpan::start("loading config");
    let mut cfg = repo.load_for_run(global_cfg_path, args.agent.as_deref(), args.model.as_deref())?;
    cfg.refuse_resources("outrig run-new (resource runtime not yet available)")?;
    span.done("config loaded");
    if !repo.config_path().exists() {
        eprint_best_effort(format_args!(
            "[outrig] no repo config found; using current directory as workspace ({})\n",
            repo_root.display()
        ));
    }
    // A workspace no config declared is outrig's pick, and outrig never picks
    // the home directory or one above it, nor one that contains the global
    // config; a repo config may not mount either; whichever it is, what is
    // mounted is bound at the path checked here; and a `:` that a clean path
    // resolves through is refused before podman would split on it -- the
    // rules `run` applies (#609, #445, #604, #621, #365). The guards compare
    // pathnames, which a hard link to the global config inside the workspace
    // slips past, so that is warned about (#622).
    warn_if_global_config_is_hard_linked(global_cfg_path);
    let workspace: PathBuf = cfg
        .workspace
        .resolved_host_path(&repo_root)
        .components()
        .collect();
    let pinned_default = if cfg.workspace.declared_host_path().is_some() {
        None
    } else {
        Some(pin_default_workspace(&workspace, &repo_root, global_cfg_path)?)
    };
    refuse_workspace_field_separator(
        pinned_default.as_ref().map_or(&workspace, |p| p.host()),
        &cfg.workspace,
        &repo_root,
    )?;
    refuse_mount_field_separators(&cfg, &repo_root)?;
    // `run-new` starts the config's bindings.
    let mut pinned_mounts =
        pin_repo_declared_mounts(&mut cfg, &repo_root, global_cfg_path, true)?;
    if let Some(pinned) = pinned_default {
        cfg.workspace.set_host_path(pinned.host());
        pinned_mounts.push(pinned);
    }

    // What the session needs from outside, given before it starts: the
    // terminal sees each submission through a subscription of its own, and
    // the event log is a second one when the user asked for it.
    let agent_name = args.agent.clone().or_else(|| cfg.default_agent.clone());
    // Made before the container starts, so a process that cannot start its
    // threads fails with nothing left to stop. The conversation writes through
    // it, and so do the start's own progress, the banner, the closing line and
    // the report, in turn with what the agent sends: the task that starts the
    // session is the one that hears a signal, and a write of its own to a
    // stderr whose reader has stopped would hold it up for good.
    let (out, mut failures) = Output::stdio()?;
    let say = out.say();
    let (question_backend, mut questions) = outrig::harness::QuestionBackend::new();
    let mut builder = SessionBuilder::new(cfg.clone(), agent_name.as_deref(), args.model.as_deref())
        .question_backend(question_backend)
        .secrets(EnvSecrets)
        .repo_root(&repo_root)
        .approver(approve::TerminalApprover)
        .progress(progress_lines(say.clone()));
    if let Some((checkpoint, _)) = &resume {
        builder = builder.resume(checkpoint.clone(), harness::Reconciliation::default());
    }
    if cfg.continuation.rounds.is_some() || cfg.continuation.minutes.is_some() {
        builder = builder.save_cadence(harness::SaveCadence::new(
            cfg.continuation.rounds,
            cfg.continuation.minutes.map(|minutes|
                Duration::from_secs(minutes.get().saturating_mul(60))),
        ));
    }
    for (name, source) in super::skills::sources(&repo_root) {
        builder = builder.skill_source(name, source);
    }
    if matches!(cfg.events.mode(), EventsMode::Record) {
        builder = builder.record_events();
    }
    let mut shown = builder.subscribe_as(outrig::harness::event::Audience::Operator);
    // Before anything is pulled or started, so a config that names no usable
    // model costs nothing.
    builder.check()?;

    let (image_cfg_name, builtin_default) =
        image_config_name(&mut cfg, args.image.as_deref(), agent_name.as_deref())?;
    let image_cfg = cfg.images.get(&image_cfg_name).ok_or_else(|| {
        OutrigError::Configuration(format!(
            "image-config {image_cfg_name:?} does not match any [images.<name>]; `outrig run-new` \
             takes a configured image-config, not a local image ref"
        ))
    })?;

    let store = SessionStore::new(resolve_session_root(
        session_root_flag,
        &cfg,
        &default_session_root(),
    ));
    // Installed before anything a signal could orphan exists, as `run`'s
    // setup installs them: from here SIGINT, SIGTERM and SIGHUP are never at
    // their default disposition, so none of them can kill outrig with a
    // container started and a record unfinished. SIGINT is the conversation's
    // own once it begins -- a Ctrl-C there stops the round, not the session --
    // and a listener that nobody polls keeps the signal for the next wait that
    // does, never the default action.
    let mut signals = Signals::install()?;
    // Asked now, while a terminal cannot yet have hung up; see [`Terminals`].
    let terminals = Terminals::now();
    // Held until this returns: the directory is this invocation's from here.
    let reserved = reserve_session_dir(&store, SessionId::new, args.session_dir.as_deref())?;
    let sid = reserved.sid.clone();
    let (checkpoint_dir, exposed) = continuation_placement(
        &reserved.dir, &workspace, &cfg, &pinned_mounts, &repo_root,
    )?;
    builder = builder.storage(Arc::new(
        storage::DirectoryStorage::new(&checkpoint_dir)
            .exposed_to_agent(exposed)
            .with_resume(resume)
    ));
    let log_dir = reserved.log_dir.clone();

    let mut session = Session {
        id: sid.clone(),
        started_at: SystemTime::now(),
        ended_at: None,
        container_name: String::new(),
        sidecar_container_names: Vec::new(),
        image_tag: String::new(),
        image_config_name: Some(image_cfg_name.clone()),
        agent_name: agent_name.clone(),
        working_dir: repo_root.clone(),
        session_dir: reserved.dir.clone(),
        exit_code: None,
        link_target: None,
    };
    // Log records go the same way while the start runs, until the screen
    // diverts them to itself.
    // Held to the end of the session, and what the screen diverts after goes
    // back to it, never to a write to stderr that waits on its reader.
    let _logs = LogWriter::global().divert({
        let say = say.clone();
        move |record| say(&record.text)
    });
    // Raced, as `run`'s setup races its own: a signal here drops the start,
    // and what it had made -- a build's working containers, a container
    // already up -- is removed on the way out rather than left behind. What
    // the signal says is queued on `out` and not written here: a build's own
    // output can be stuck writing to a stderr nobody reads, holding the stream
    // a write from here would wait for, and this is where the start is
    // dropped from.
    let started = signals
        .race_settled_saying(
            start(Start {
                builder,
                cfg: &cfg,
                image_cfg_name: &image_cfg_name,
                image_cfg,
                repo_root: &repo_root,
                pinned_mounts: &pinned_mounts,
                log_dir,
                record: &mut session,
                say: &say,
            }),
            |line| out.text_best_effort(format!("{line}\n")),
        )
        .await;

    // Written only now, once the container runs under the name recorded. A
    // session that failed to start is recorded too, and at once finalized, so
    // it is never a live record without a container.
    if let Err(e) = store.write_reserved(&session, args.session_dir.is_some()) {
        let Ok(running) = started else {
            out.finish(tokio::time::sleep(REPORT_GRACE)).await;
            return Err(e);
        };
        let summary = summarize(&running.shutdown(DEFAULT_DRAIN).await);
        if summary.verdict != Verdict::Clean {
            say(&render_report(&summary));
        }
        // After the record is as it will be, as for any other end.
        out.finish(tokio::time::sleep(REPORT_GRACE)).await;
        // No conversation ran, so no signal ended one.
        return outcome_of(Err(e), &summary, None);
    }
    let mut running = match started {
        Ok(running) => running,
        Err(e) => {
            // The signal's status for a start a signal ended, so the record
            // says what the process exits with, as a finished session's does.
            let _ = store.finalize(&sid, SystemTime::now(), e.exit_code());
            // After the record, so a destination that has stopped delays
            // what the signal said and not the exit.
            out.finish(tokio::time::sleep(REPORT_GRACE)).await;
            return Err(e);
        }
    };

    // What is said from here on is best effort: a stderr whose reader has gone
    // must not skip the stop and the record that follow.
    say(&render_banner(&Banner {
        image_config_row: builtin_image::banner_image_config_row(&image_cfg_name, builtin_default),
        image_tag: &session.image_tag,
        model: running.model().unwrap_or_default(),
        python_version: running.python_version(),
        container_name: running.container_name(),
        session_id: sid.as_str(),
    }));

    if let Some(resumed) = running.resumed() {
        // The same bounded host opening the model receives, shown before the first prompt.
        // Saved names are data, never terminal controls.
        say(&resume_notice(&resumed.notice));
    }

    let conversed = conversation(
        &mut questions,
        &mut running,
        &mut shown,
        &out,
        &mut failures,
        &mut signals,
        ScreenOptions { verbose: verbose > 0, session_dir: &reserved.dir },
    )
    .await;
    // A hangup that surfaced as a failed read or write, or as input ending,
    // is the signal's, wherever in the conversation it did.
    let conversed = conversed.reconciled(&mut failures);
    // The signal that ended the conversation, if one did: the session stops
    // as it does for `/quit`, and the status it exits with is the signal's,
    // whatever else went wrong on the way.
    let signalled = hangup_behind(conversed.signal, terminals);

    // Said after the screen has given the terminal back, which it drew over
    // and cleared, so a signal's notice is not lost with the screen; said
    // first here, since stopping can take a few seconds and a Ctrl-C there
    // does nothing. Queued, not written here: with stdout and stderr one pipe,
    // a write waits for the message being written to it, and for as long as
    // nobody reads the pipe, which the stop must not wait for.
    if let Some(sig) = signalled {
        out.text_best_effort(session_ending_line(sig));
    }
    out.text_best_effort("[outrig] closing the session\n");
    let report = running.shutdown(DEFAULT_DRAIN).await;
    let summary = summarize(&report);
    out.text_best_effort(render_report(&summary));
    // `/quit` did not wait for what the conversation had queued, so a write of
    // it that has failed since, as the stop ran, fails the session here.
    let conversed = conversed.reconciled(&mut failures);
    let signalled = hangup_behind(signalled, terminals);
    let outcome = outcome_of(conversed.result, &summary, signalled);
    // The status the process exits with, so the record never says otherwise.
    let exit = outcome
        .as_ref()
        .copied()
        .unwrap_or_else(CliError::exit_code);
    if let Err(e) = store.finalize(&sid, SystemTime::now(), exit) {
        tracing::warn!(target: "outrig::cli::run_new", "finalizing session {sid}: {e}");
    }
    // Last, so the record is finished whether or not the report could be
    // written, and the `error:` line printed once this returns follows it.
    out.finish(tokio::time::sleep(REPORT_GRACE)).await;
    outcome
}

/// A standard stream, as [`Terminals`] asks about it.
trait Stream: IsTerminal + std::os::fd::AsRawFd {}
impl<T: IsTerminal + std::os::fd::AsRawFd> Stream for T {}

/// Which of stdin, stdout and stderr were this process's controlling terminal
/// when the session began.
///
/// A terminal that closes is hung up before anything blocked on it is woken:
/// every descriptor open on it fails its reads, writes and ioctls from then on,
/// and `isatty` says it is no terminal. So a descriptor that was the
/// controlling terminal and is not has certainly hung up, whether or not its
/// SIGHUP has been heard yet -- a read or write can fail with `EIO`, or a read
/// end as input ending, before it -- and the session ends as that signal ends
/// it. Nothing is waited for.
///
/// Only the controlling terminal: its hangup is what sends this process
/// SIGHUP. Another terminal a stream was redirected to hangs up on its own
/// session, and a pipe that closes, or input ending on a terminal that has not,
/// is not a hangup at all.
#[derive(Clone, Copy)]
struct Terminals([bool; 3]);

impl Terminals {
    fn now() -> Self {
        Self::of(
            [&std::io::stdin() as &dyn Stream, &std::io::stdout(), &std::io::stderr()],
            |stream| crate::repl::is_controlling_tty(&stream.as_raw_fd()),
        )
    }

    fn of(streams: [&dyn Stream; 3], controlling: impl Fn(&dyn Stream) -> bool) -> Self {
        Self(streams.map(|stream| stream.is_terminal() && controlling(stream)))
    }

    /// Whether a stream that was the controlling terminal has hung up. The
    /// streams are the same three, asked again.
    fn hung_up(&self, streams: [&dyn Stream; 3]) -> bool {
        self.0
            .iter()
            .zip(streams)
            .any(|(was, now)| *was && !now.is_terminal())
    }
}

/// The signal that ended the conversation: the one it returned or, failing
/// that, the SIGHUP a controlling terminal that has hung up sends.
fn hangup_behind(signal: Option<EndSignal>, started: Terminals) -> Option<EndSignal> {
    let streams: [&dyn Stream; 3] = [&std::io::stdin(), &std::io::stdout(), &std::io::stderr()];
    signal.or_else(|| started.hung_up(streams).then_some(EndSignal::Hangup))
}

/// The conversation: on the screen when the terminal can hold one, and in
/// plain lines on `out` otherwise. The screen gives the terminal back before
/// this returns, so what the session says as it closes is written below the
/// conversation, through `out`, as in the line mode.
struct ScreenOptions<'a> {
    verbose: bool,
    session_dir: &'a std::path::Path,
}

async fn conversation(
    questions: &mut tokio::sync::mpsc::UnboundedReceiver<outrig::harness::QuestionNotice>,
    running: &mut harness::Session,
    shown: &mut harness::event::Subscription,
    out: &Output,
    failures: &mut Failures,
    signals: &mut Signals,
    options: ScreenOptions<'_>,
) -> Conversed {
    // Before the screen takes the terminal, which turns Ctrl-C into a key.
    let mut interrupts = match Interrupts::new() {
        Ok(interrupts) => interrupts,
        Err(e) => return Conversed::failed(e.into()),
    };
    let handed = if screen::wanted() {
        match handed_off(out, signals).await {
            Ok(handed) => handed,
            Err(sig) => {
                return Conversed {
                    signal: Some(sig),
                    result: Ok(()),
                };
            }
        }
    } else {
        false
    };
    let started = if handed {
        // Raced: the screen's first write can wait on a terminal that has
        // stopped reading, and a signal must still reach the stop.
        let start = Screen::start(options.verbose, options.session_dir.to_path_buf());
        tokio::pin!(start);
        let start = tokio::select! {
            start = &mut start => start,
            sig = signals.termination() => {
                screen::give_up(start).await;
                return Conversed { signal: Some(sig), result: Ok(()) };
            }
        };
        start
            .inspect_err(|e| {
                tracing::debug!(target: "outrig::cli::run_new", "no screen, reading plain lines: {e}");
            })
            .ok()
    } else {
        None
    };
    let Some(Started {
        mut screen,
        typed,
        keys,
        failures: mut drawn,
    }) = started
    else {
        let typed = match converse::read_lines() {
            Ok(typed) => typed,
            Err(e) => return Conversed::failed(e.into()),
        };
        return converse::converse(
            converse::Updates { questions, events: shown },
            running,
            Frontend::Lines(out),
            typed,
            &mut interrupts,
            failures,
            signals,
        )
        .await;
    };
    interrupts.listen(keys);
    let conversed = converse::converse(
        converse::Updates { questions, events: shown },
        running,
        Frontend::Screen(&screen),
        typed,
        &mut interrupts,
        &mut drawn,
        signals,
    )
    .await;
    // The terminal is the shell's again from here, so what the session says
    // as it closes -- the signal's notice, the report -- is written below the
    // conversation rather than drawn over by the screen.
    screen.finish().await;
    conversed.reconciled(&mut drawn)
}

/// Whether what the start said has been written, so the screen may take the
/// terminal; or the signal that ended the wait.
async fn handed_off(out: &Output, signals: &mut Signals) -> std::result::Result<bool, EndSignal> {
    tokio::select! {
        drained = tokio::time::timeout(HANDOFF_GRACE, out.drained()) => Ok(drained.is_ok()),
        sig = signals.termination() => Err(sig),
    }
}

/// What [`execute`] returns once the session is stopped: the status its report
/// decides, or the error that cut the session short -- the conversation's, or a
/// record that could not be written. The error keeps its text and its status 1,
/// except that a stop not proven outranks it, as it does everything in
/// [`exit_status`] -- a script reading the status must still be told that
/// something may be running.
///
/// A session a signal ended exits with the signal's own 128 plus its number,
/// as it would had the signal killed outrig outright, and as `run` and `mcp`
/// do; a stop not proven still outranks it. The signal is not an error: the
/// session was asked to end and did, so nothing is printed for it beyond the
/// notice already given. Nor does an error take its status: a write that
/// failed as the session closed is still printed, and the session exits as
/// it was asked to, since the stop it proved is the same.
fn outcome_of(ended: Result<()>, summary: &Summary, signalled: Option<EndSignal>) -> Result<i32> {
    let status = exit_status(summary);
    let status = match signalled {
        Some(sig) if status != 3 => sig.exit_code(),
        _ => status,
    };
    match ended {
        Err(e) if status == 3 || signalled.is_some() => Err(e.with_status(status)),
        other => other.map(|()| status),
    }
}

/// The exit status a session's report decides: 0 for a clean stop, 2 for a
/// stop that cut some Python off, 3 for one not proven stopped -- which
/// outranks everything, since something may still be running. A session the
/// interpreter's exit closed keeps its documented 1.
fn exit_status(summary: &Summary) -> i32 {
    match summary.verdict {
        Verdict::NotProvenStopped => 3,
        _ if summary.closed.is_some() => 1,
        Verdict::StoppedWithUnknown => 2,
        Verdict::Clean => 0,
        // A verdict this build does not know is not one it can call clean.
        _ => 3,
    }
}

/// Start/finish lines for each step, with delayed progress while the container
/// starts. Dropping the callback on a failed start also stops its heartbeat.
fn progress_lines(say: Say) -> impl FnMut(Progress) + Send + 'static {
    let mut span = None;
    move |progress| match progress {
        Progress::Started(step) => {
            let started = ProgressSpan::start_saying(
                &say,
                match step {
                    Step::Packages => "installing binding packages",
                    Step::Bindings => "starting bindings",
                    Step::Container => "starting container",
                    Step::Python => "starting python",
                    _ => "starting",
                },
            );
            span = Some(started);
        }
        Progress::ContainerStarting => {
            span = span.take().map(ProgressSpan::with_container_heartbeat);
        }
        Progress::ContainerStartEnded => {
            if let Some(span) = &mut span {
                span.stop_heartbeat();
            }
        }
        Progress::Finished(step) => {
            if let Some(span) = span.take() {
                span.done(match step {
                    Step::Packages => "binding packages installed",
                    Step::Bindings => "bindings started",
                    Step::Container => "container ready",
                    Step::Python => "python ready",
                    _ => "ready",
                });
            }
        }
        _ => {}
    }
}

/// The image-config the session runs: `--image`, the agent's, `default-image`,
/// or outrig's built-in default, in that order. Also says whether it was the
/// built-in, for the startup line. The built-in comes without its servers and
/// sidecars, which a session that starts none has no use for.
fn image_config_name(
    cfg: &mut Config,
    image_flag: Option<&str>,
    agent: Option<&str>,
) -> Result<(String, bool)> {
    let chosen = image_flag
        .or_else(|| agent.and_then(|name| cfg.agents.get(name)?.image.as_deref()))
        .or(cfg.default_image.as_deref())
        .map(str::to_string);
    let Some(injection) = builtin_image::primary_for(cfg, chosen.as_deref()) else {
        return Ok((chosen.expect("a block of the user's was chosen"), false));
    };
    if chosen.is_none() && injection.applied {
        eprint_best_effort(format_args!(
            "[outrig] no --image, agent image, or default-image configured; using outrig's \
             built-in default\n"
        ));
    }
    for note in &injection.notes {
        eprint_best_effort(format_args!("[outrig] {note}\n"));
    }
    let name = match chosen {
        Some(name) => name,
        // A reserved name other than `[images.outrig-default]` is declared, so
        // injection was vetoed and there is nothing to fall back to. Name the
        // block that did it -- the one the note above names.
        None => injection.resolved.map(str::to_string).map_err(|block| {
            OutrigError::Configuration(format!(
                "no --image or default-image configured, and {block} shadows outrig's \
                 built-in default, leaving no [images.outrig-default] to fall back to"
            ))
        })?,
    };
    Ok((name, injection.applied))
}

/// What [`reserve_session_dir`] took for this invocation, all of it held until
/// the invocation returns.
struct Reserved {
    sid: SessionId,
    /// The session's directory, resolved for a `--session-dir`.
    dir: PathBuf,
    log_dir: PathBuf,
    /// One `run-new` at a time in the directory.
    _flock: Flock<File>,
    /// The session's claim as a live one (#366), so `clean` and `discard`
    /// leave it alone before its record or its container exists. The flock
    /// above does not do that: on Linux it is invisible to the OFD lock
    /// [`session::owner_is_live`] probes with.
    _owner: Option<SessionLock>,
}

/// Take the session's directory for this invocation, under an id from `draw`
/// that is claimed under the root, and create its `logs/`, which the launch
/// writes to before the record exists.
///
/// The record is written only once the interpreter is up, so until then the
/// directory is claimed by an exclusive lock on the directory itself. Without
/// it, a second `run-new --session-dir` naming the same directory would pass
/// every check while the first is still starting, and whichever failed would
/// write its record into the other's directory. The lock is not waited for:
/// a second invocation fails at once, having written nothing. The kernel
/// drops it with the process, so a killed invocation leaves nothing stale.
///
/// `explicit` is held to the rule `run`'s follows -- a directory, not inside
/// the root (#429), created if absent, refused unless empty -- here rather
/// than when the record is written, so a bad `--session-dir` fails before
/// anything starts. The id is claimed here too, by `<root>/<id>` as
/// [`SessionStore::claim_id`] makes it, and drawn again while it is taken
/// (#382): claimed after the start, a link the root refused would leave the
/// start's logs in an unregistered directory that a retry could not use
/// (#431). A failure here undoes what this made -- an auto directory, or
/// `explicit`'s `logs/` and the directories created for it -- so the root
/// keeps no entry for a session that never started, and a retry finds
/// `explicit` as it was. A refusal over the lock undoes nothing: the directory
/// is the other invocation's.
fn reserve_session_dir(
    store: &SessionStore,
    draw: impl FnMut() -> SessionId,
    explicit: Option<&Path>,
) -> Result<Reserved> {
    let (sid, dir, flock) = match explicit {
        None => {
            let sid = store.claim_id(draw, None)?;
            let dir = store.symlink_path(&sid);
            // The directory is this invocation's claim, made just now, so a
            // failure removes it.
            let flock = lock_session_dir(&dir)
                .and_then(|flock| create_logs(&dir).map(|()| flock))
                .inspect_err(|_| {
                    let _ = std::fs::remove_dir(&dir);
                })?;
            (sid, dir, flock)
        }
        Some(explicit) => {
            let existing = store.prepare_explicit_dir(explicit)?;
            let flock = lock_session_dir(explicit)?;
            // Checked under the lock, so two invocations cannot both find it
            // free -- and linked under it, so the one refused never links to a
            // directory that is not its own (#430).
            session::refuse_unless_empty(explicit)?;
            let dir = std::fs::canonicalize(explicit).path_ctx("resolve", explicit)?;
            // `logs/` before the link, so nothing is left to fail once the id
            // is claimed.
            let sid = create_logs(&dir)
                .and_then(|()| store.claim_id(draw, Some(&dir)))
                .inspect_err(|_| {
                    let _ = std::fs::remove_dir(dir.join(session::LOGS_DIR));
                    session::remove_created(&dir, &existing);
                })?;
            (sid, dir, flock)
        }
    };
    let owner = session::claim_owner(&dir);
    let log_dir = dir.join(session::LOGS_DIR);
    Ok(Reserved {
        sid,
        dir,
        log_dir,
        _flock: flock,
        _owner: owner,
    })
}

/// The checkpoint store must not be reachable through any agent mount. Resolve the
/// *created* directory as well as every mount; a failed resolution refuses the launch.
fn continuation_placement(
    dir: &Path,
    workspace: &Path,
    cfg: &Config,
    pinned: &[PinnedMount],
    repo_root: &Path,
) -> Result<(PathBuf, bool)> {
    let dir = std::fs::canonicalize(dir).path_ctx("resolve", dir)?;
    let paths = std::iter::once(workspace.to_path_buf())
        .chain(pinned.iter().map(|mount| mount.host().to_path_buf()))
        .chain(cfg.workspace.mounts.iter().map(|mount| mount.resolved_host_path(repo_root)))
        .chain(cfg.sidecars.values().flat_map(|sidecar| &sidecar.mounts)
            .map(|mount| mount.resolved_host_path(repo_root)));
    for path in paths {
        let canonical = std::fs::canonicalize(&path).path_ctx("resolve", &path)?;
        if dir.starts_with(&canonical) || canonical.starts_with(&dir) {
            return Ok((dir, true));
        }
    }
    Ok((dir, false))
}

/// Create `dir`'s `logs/`.
fn create_logs(dir: &Path) -> Result<()> {
    let log_dir = dir.join(session::LOGS_DIR);
    std::fs::create_dir_all(&log_dir).path_ctx("create directory", &log_dir)?;
    Ok(())
}

/// `dir`, locked for this `run-new` alone; refused at once, not waited for,
/// when another holds it.
fn lock_session_dir(dir: &Path) -> Result<Flock<File>> {
    let handle = File::open(dir).path_ctx("open", dir)?;
    Flock::lock(handle, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| {
        OutrigError::Configuration(format!(
            "session directory {} is in use by another `outrig run-new` ({e})",
            dir.display()
        ))
        .into()
    })
}

struct Start<'a> {
    builder: SessionBuilder,
    cfg: &'a Config,
    image_cfg_name: &'a str,
    image_cfg: &'a ImageConfig,
    repo_root: &'a Path,
    /// The repo-declared mounts `cfg` binds, as checked before the start.
    pinned_mounts: &'a [PinnedMount],
    log_dir: PathBuf,
    /// Filled in with the image tag and the container name as each is learned.
    record: &'a mut Session,
    /// Where the start's progress is said.
    say: &'a Say,
}

/// Ensure the image, then start the session in it. On failure nothing is left
/// running.
async fn start(args: Start<'_>) -> Result<harness::Session> {
    let Start {
        builder,
        cfg,
        image_cfg_name,
        image_cfg,
        repo_root,
        pinned_mounts,
        log_dir,
        record,
        say,
    } = args;

    // Ensured here, under the image-config's name as `run` and `build` do,
    // rather than left to `launch`: it never pulls an `image-name`, and it
    // would build a Dockerfile under a nameless tag of its own. A cache miss
    // shows its build as it runs, as `run`'s does, so minutes of building do
    // not read as a hang.
    let span = ProgressSpan::start_saying(say, format!("ensuring image for {image_cfg_name}"));
    let tag = image::compute_tag_for(image_cfg_name, image_cfg, repo_root).await?;
    let image = image::ensure_tagged_image_for_with_output(
        image_cfg_name,
        image_cfg,
        repo_root,
        &tag,
        false,
        None,
        BuildOutput::Stderr,
    )
    .await?;
    span.done(format!(
        "image ready: {} ({})",
        image.tag,
        if image.cache_hit { "cache hit" } else { "built" }
    ));
    record.image_tag = image.tag.to_string();

    // The image work above can take minutes, and the repo is writable by a
    // concurrent session: look again at what the guard validated (#604).
    recheck_pinned_mounts(pinned_mounts)?;
    let spec = launch_spec(cfg, image_cfg_name, &image.tag, repo_root, log_dir, &record.id).await?;
    let session = builder.container(spec).start().await?;
    for line in mcp_lines(&session.mcp().outcomes()) {
        say(&line);
    }
    record.container_name = session.container_name().to_string();
    Ok(session)
}

/// One line for each MCP service the session declared, saying how its start
/// ended: the session goes on with those that are ready.
fn mcp_lines(outcomes: &[(String, McpServiceOutcome)]) -> Vec<String> {
    outcomes
        .iter()
        .map(|(name, outcome)| {
            let (tools, left) = match outcome {
                McpServiceOutcome::Ready {
                    tools, undecoded, ..
                } => (*tools, undecoded.iter().map(ToString::to_string).collect()),
                _ => (0, Vec::new()),
            };
            let cause = outcome
                .cause()
                .map(|cause| (cause.message.as_str(), cause.exit.as_deref()));
            mcp_line(name, outcome.kind(), tools, &left, cause)
        })
        .collect()
}

/// The line for service `name`, whose start ended as `kind`: with `tools`
/// tools when it is ready, and those its server listed that did not decode,
/// `left` out, each named with why; or for `cause`, a message and how its
/// transport ended.
fn mcp_line(
    name: &str,
    kind: McpOutcomeKind,
    tools: usize,
    left: &[String],
    cause: Option<(&str, Option<&str>)>,
) -> String {
    let Some((message, exit)) = cause else {
        let plural = if tools == 1 { "" } else { "s" };
        let left = match left {
            [] => String::new(),
            left => format!("; left out, not decoded: {}", left.join("; ")),
        };
        return format!("[outrig] MCP service {name}: ready, {tools} tool{plural}{left}");
    };
    let kind = kind.as_str();
    let exit = exit
        .map(|exit| format!(" (exit: {exit})"))
        .unwrap_or_default();
    format!("[outrig] MCP service {name}: {kind}, not started: {message}{exit}")
}

/// The launch for `image_cfg_name`, running the already-ensured `tag`, with no
/// MCP server and no sidecar in it: the session started with it starts those
/// the configuration declares. Its container is named for `sid` and carries it
/// as `org.outrig.session`, as `run`'s is.
///
/// The image-config is replaced by one naming `tag`, keeping only its
/// security, so the image that runs is the one the session records and
/// `launch` has nothing to build.
async fn launch_spec(
    cfg: &Config,
    image_cfg_name: &str,
    tag: &ImageTag,
    repo_root: &Path,
    log_dir: PathBuf,
    sid: &SessionId,
) -> Result<LaunchSpec> {
    let container =
        harness::container_spec(cfg, image_cfg_name, Some(tag), repo_root, log_dir).await?;
    Ok(container.spec.with_session_id(sid.as_str()))
}

struct Banner<'a> {
    image_config_row: String,
    image_tag: &'a str,
    model: &'a str,
    python_version: &'a str,
    container_name: &'a str,
    session_id: &'a str,
}

fn resume_notice(notice: &str) -> String {
    notice
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect()
}

fn render_banner(banner: &Banner<'_>) -> String {
    format!(
        "{}\n\
         [outrig] image:         {}\n\
         [outrig] model:         {}\n\
         [outrig] python {} ready in {}\n\
         [outrig] session id: {}   (Ctrl-D to exit, /help for slash commands)\n",
        banner.image_config_row,
        banner.image_tag,
        banner.model,
        banner.python_version,
        banner.container_name,
        banner.session_id,
    )
}

#[cfg(test)]
mod tests {
    #[tokio::test(start_paused = true)]
    async fn progress_callback_excludes_slow_preparation_and_post_start_setup() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = lines.clone();
        let mut report = progress_lines(Arc::new(move |line| {
            sink.lock().unwrap().push(line.to_owned());
        }));
        report(Progress::Started(Step::Container));
        // Payload preparation and image acquisition can be slow without a copy.
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(lines.lock().unwrap().len(), 1);
        report(Progress::ContainerStarting);
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        report(Progress::ContainerStartEnded);
        // Interception, inspection and bootstrap are outside the copy boundary.
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        report(Progress::Finished(Step::Container));
        assert_eq!(
            *lines.lock().unwrap(),
            [
                "[outrig] starting container",
                "[outrig] container ready (2m01s)",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn progress_callback_stops_copy_notices_before_failed_start_cleanup() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = lines.clone();
        let mut report = progress_lines(Arc::new(move |line| {
            sink.lock().unwrap().push(line.to_owned());
        }));
        report(Progress::Started(Step::Container));
        report(Progress::ContainerStarting);
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(lines.lock().unwrap().len(), 3);
        report(Progress::ContainerStartEnded);
        let before = lines.lock().unwrap().clone();
        // No Finished(Container) on failure; cleanup may retain the callback.
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(*lines.lock().unwrap(), before);
    }

    #[tokio::test(start_paused = true)]
    async fn progress_callback_reports_only_slow_container_starts_and_stops_on_drop() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = lines.clone();
        let mut report = progress_lines(Arc::new(move |line| {
            sink.lock().unwrap().push(line.to_owned());
        }));
        report(Progress::Started(Step::Bindings));
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        report(Progress::Finished(Step::Bindings));
        assert_eq!(
            *lines.lock().unwrap(),
            [
                "[outrig] starting bindings",
                "[outrig] bindings started (1m00s)",
            ]
        );

        report(Progress::Started(Step::Container));
        report(Progress::ContainerStarting);
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(lines.lock().unwrap().len(), 5);
        assert!(lines.lock().unwrap()[3].contains("--userns=keep-id"));
        report(Progress::ContainerStartEnded);
        report(Progress::Finished(Step::Container));
        let before = lines.lock().unwrap().clone();
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(*lines.lock().unwrap(), before);

        // A failing start never reports Finished. Its callback gets dropped.
        report(Progress::Started(Step::Container));
        report(Progress::ContainerStarting);
        drop(report);
        let before = lines.lock().unwrap().clone();
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(*lines.lock().unwrap(), before);
    }

    use clap::CommandFactory;
    use outrig::EmbeddedMcpPolicy;

    use super::*;

    /// Every session flag is refused before a script: a flag added to [`RunNewArgs`] and not to
    /// [`SESSION_FLAGS`] would be taken and then ignored.
    #[test]
    fn every_session_flag_is_refused_before_a_script() {
        let mut ids: Vec<String> = RunNewArgs::command()
            .get_arguments()
            .map(|arg| arg.get_id().to_string())
            .filter(|id| !["help", "grace", "python", "program"].contains(&id.as_str()))
            .collect();
        ids.sort();
        let mut listed = SESSION_FLAGS.map(str::to_string).to_vec();
        listed.sort();
        assert_eq!(ids, listed);
    }

    /// A controlling terminal whose other end closed is no longer one, and
    /// that is the whole of what says it hung up: not a pipe that closes, not
    /// a terminal that is merely quiet, and not another terminal a stream was
    /// redirected to, whose hangup is its own session's (#644).
    #[test]
    fn only_a_controlling_terminal_that_closed_has_hung_up() {
        let pty = nix::pty::openpty(None, None).expect("a pty");
        // `openpty` leaves both ends inheritable, and a process another test
        // starts meanwhile -- this binary's tests re-run it as a child, and
        // spawn others -- would hold the master open past the drop below.
        for fd in [&pty.master, &pty.slave] {
            nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC))
                .expect("close-on-exec");
        }
        let slave = File::from(pty.slave);
        let all = || [&slave as &dyn Stream, &slave, &slave];
        let controlling = Terminals::of(all(), |_| true);
        let unrelated = Terminals::of(all(), |stream| {
            crate::repl::is_controlling_tty(&stream.as_raw_fd())
        });
        assert!(!controlling.hung_up(all()), "a quiet terminal");

        let (read, write) = std::io::pipe().expect("a pipe");
        let write = File::from(std::os::fd::OwnedFd::from(write));
        let on_a_pipe = Terminals::of([&write, &write, &write], |_| true);
        drop(read);
        assert!(!on_a_pipe.hung_up([&write, &write, &write]), "a pipe");

        drop(pty.master);
        // Still, one forked before that and not yet exec'd holds a copy until
        // it does: the hangup lands once every copy of the master is closed.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !controlling.hung_up(all()) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(controlling.hung_up(all()), "a hung-up controlling terminal");
        assert!(
            !unrelated.hung_up(all()),
            "a terminal that is not this process's own"
        );
    }

    /// A config whose image carries a primary server holding a secret and a
    /// sidecar-hosted server, the two ways an MCP server could start.
    const WITH_SERVERS: &str = r#"
[images.primary]
dockerfile = "Dockerfile"
context    = "."

[images.primary.security]
cap-add = ["NET_ADMIN"]

[images.tools]
image-name = "docker.io/library/alpine:latest"

[sidecars.tools]
image = "tools"

[images.primary.mcp]
leaky = { command = ["/nonexistent-mcp"], env = { TOKEN = "${OUTRIG_TEST_RUN_NEW_UNSET_SECRET}" } }
fs    = { command = ["mcp-fs"], sidecar = "tools" }
"#;

    /// The policy, asserted on what is launched rather than on what Python can
    /// read: the spec carries no server and no sidecar, and ignores the image's
    /// label -- the session's MCP table starts what the configuration declares.
    /// Were `leaky` in the launch, resolving its unset `${..}` alone would fail
    /// it. The image-config, here a
    /// Dockerfile, is pinned to the tag already ensured and keeps its security.
    /// The spec carries the session id, so the container is named and labeled
    /// for it.
    #[tokio::test]
    async fn the_launch_leaves_mcp_servers_to_the_session() {
        let cfg = Config::load_from_str(WITH_SERVERS).expect("config parses");
        cfg.validate(None).expect("config validates");
        let repo = tempfile::tempdir().expect("a repo dir");

        let tag = ImageTag::new("docker.io/library/alpine:latest");
        let sid = SessionId("20260925T000000-abcd".to_string());
        let spec = launch_spec(
            &cfg,
            "primary",
            &tag,
            repo.path(),
            repo.path().join("logs"),
            &sid,
        )
        .await
        .expect("lowers without touching podman");

        assert_eq!(spec.session_id.as_deref(), Some("20260925T000000-abcd"));
        assert!(spec.mcp.is_empty(), "{:?}", spec.mcp.keys());
        assert!(spec.sidecars.is_empty(), "a sidecar would start");
        assert_eq!(spec.embedded_mcp_policy, EmbeddedMcpPolicy::Ignore);
        assert_eq!(
            format!("{:?}", spec.security),
            format!(
                "{:?}",
                outrig::SecuritySpec::from(cfg.images["primary"].security())
            ),
        );
        assert!(
            cfg.images["primary"].mcp().contains_key("leaky") && cfg.sidecars.contains_key("tools"),
            "the session's own config is left whole"
        );
    }

    /// One line an MCP service each: ready with its tools, or why it did not
    /// start and how its server ended.
    #[test]
    fn each_mcp_outcome_is_one_line() {
        assert_eq!(
            mcp_line("fs", McpOutcomeKind::Ready, 12, &[], None),
            "[outrig] MCP service fs: ready, 12 tools"
        );
        assert_eq!(
            mcp_line(
                "fs",
                McpOutcomeKind::Ready,
                2,
                &["\"bad\": invalid type: sequence, expected a map".to_string()],
                None
            ),
            "[outrig] MCP service fs: ready, 2 tools; left out, not decoded: \"bad\": invalid \
             type: sequence, expected a map"
        );
        assert_eq!(
            mcp_line("one", McpOutcomeKind::Ready, 1, &[], None),
            "[outrig] MCP service one: ready, 1 tool"
        );
        assert_eq!(
            mcp_line(
                "leaky",
                McpOutcomeKind::Misconfigured,
                0,
                &[],
                Some(("it holds a credential", None))
            ),
            "[outrig] MCP service leaky: misconfigured, not started: it holds a credential"
        );
        assert_eq!(
            mcp_line(
                "gh",
                McpOutcomeKind::Unavailable,
                0,
                &[],
                Some(("connection closed", Some("code 1")))
            ),
            "[outrig] MCP service gh: unavailable, not started: connection closed (exit: code 1)"
        );
        assert!(mcp_lines(&[]).is_empty());
    }

    /// A summary of a report that `verdict` reads as, and nothing else.
    fn summary(verdict: Verdict) -> Summary {
        Summary {
            verdict,
            continuation_at_risk: false,
            closed: None,
            not_stopped: None,
            executions: Vec::new(),
            hosted: Vec::new(),
            continuation: Vec::new(),
            publications: Vec::new(),
            plans: Vec::new(),
            last_sequence: 0,
            missed: 0,
            log: None,
        }
    }

    /// A summary of a report that `verdict` reads as, for a session the
    /// interpreter's exit closed.
    fn died(verdict: Verdict) -> Summary {
        Summary {
            closed: Some("the Python interpreter exited (exit status: 1)".to_string()),
            ..summary(verdict)
        }
    }

    /// What a stop found decides the status, and one not proven stopped
    /// outranks everything. A report that reads not proven stopped cannot be
    /// had from podman on demand, so this is where 3 is forced.
    #[test]
    fn the_report_decides_the_exit_status() {
        assert_eq!(exit_status(&summary(Verdict::Clean)), 0);
        assert_eq!(exit_status(&summary(Verdict::StoppedWithUnknown)), 2);
        assert_eq!(exit_status(&summary(Verdict::NotProvenStopped)), 3);
        assert_eq!(exit_status(&died(Verdict::Clean)), 1);
        assert_eq!(exit_status(&died(Verdict::StoppedWithUnknown)), 1);
        assert_eq!(exit_status(&died(Verdict::NotProvenStopped)), 3);
    }

    /// A session cut short by an error, as a write to a stdout whose reader
    /// went away does to the conversation.
    fn failed() -> Result<()> {
        Err(std::io::Error::other("stdout went away").into())
    }

    /// An error that cuts the session short keeps its text; only a stop not
    /// proven moves its status from 1 to 3.
    #[test]
    fn an_error_exits_3_only_when_the_stop_is_not_proven() {
        let text = failed().expect_err("it failed").to_string();

        let stuck = outcome_of(failed(), &summary(Verdict::NotProvenStopped), None)
            .expect_err("the conversation's error is returned");
        assert_eq!(stuck.exit_code(), 3);
        assert_eq!(stuck.to_string(), text, "the error is printed as it was");

        for other in [
            summary(Verdict::Clean),
            summary(Verdict::StoppedWithUnknown),
            died(Verdict::Clean),
        ] {
            let err = outcome_of(failed(), &other, None).expect_err("the error is returned");
            assert_eq!(err.exit_code(), 1, "{other:?}");
            assert_eq!(err.to_string(), text);
        }
    }

    /// A signal that ended the session decides the status, as it does for
    /// `run` and `mcp`: 128 plus its number, and the record keeps the same.
    /// It is not an error, so nothing is printed for it.
    #[test]
    fn a_signal_exits_128_plus_its_number() {
        for (sig, code) in [
            (EndSignal::Hangup, 129),
            (EndSignal::Interrupt, 130),
            (EndSignal::Terminate, 143),
        ] {
            let status = outcome_of(Ok(()), &summary(Verdict::Clean), Some(sig))
                .expect("a signal is not an error");
            assert_eq!(status, code, "{sig}");
        }
        // The session did stop cleanly, so what the report found is the
        // signal's status and not the report's 0.
        assert_eq!(exit_status(&summary(Verdict::Clean)), 0);
    }

    /// A write that failed as the signalled session closed is still its
    /// error, printed as it was, but the session leaves as it was asked to:
    /// the stop it proved is the same, so the process and the record keep the
    /// signal's status and not the error's 1.
    #[test]
    fn a_signal_keeps_its_status_when_a_write_failed() {
        let text = failed().expect_err("it failed").to_string();
        for (sig, code) in [(EndSignal::Hangup, 129), (EndSignal::Terminate, 143)] {
            for proven in [summary(Verdict::Clean), summary(Verdict::StoppedWithUnknown)] {
                let err = outcome_of(failed(), &proven, Some(sig))
                    .expect_err("the write's error is still returned");
                assert_eq!(err.exit_code(), code, "{sig}: {proven:?}");
                assert_eq!(err.to_string(), text, "the error is printed as it was");
            }
        }
    }

    /// A stop not proven outranks the signal: a script reading the status
    /// must still be told that something may be running.
    #[test]
    fn a_stop_not_proven_outranks_a_signal() {
        let status = outcome_of(
            Ok(()),
            &summary(Verdict::NotProvenStopped),
            Some(EndSignal::Terminate),
        )
        .expect("no error cut it short");
        assert_eq!(status, 3);

        let stuck = outcome_of(
            failed(),
            &summary(Verdict::NotProvenStopped),
            Some(EndSignal::Terminate),
        )
        .expect_err("the error is still returned");
        assert_eq!(stuck.exit_code(), 3);
    }

    #[test]
    fn resume_notice_keeps_the_opening_but_not_terminal_controls() {
        assert_eq!(
            resume_notice("[outrig] new interpreter\nRestored: a\u{1b}[31m\r"),
            "[outrig] new interpreter\nRestored: a[31m"
        );
    }

    /// What a person needs before typing: the model, and that Python is ready
    /// and which one.
    #[test]
    fn the_banner_names_the_model_and_the_python() {
        let banner = render_banner(&Banner {
            image_config_row: builtin_image::banner_image_config_row("outrig-default", true),
            image_tag: "docker.io/library/alpine:latest",
            model: "sonnet",
            python_version: "3.13.15",
            container_name: "outrig-20260925T000000-abcd",
            session_id: "20260925T000000-abcd",
        });
        assert_eq!(
            banner,
            "[outrig] image-config:  outrig-default (built-in default)\n\
             [outrig] image:         docker.io/library/alpine:latest\n\
             [outrig] model:         sonnet\n\
             [outrig] python 3.13.15 ready in outrig-20260925T000000-abcd\n\
             [outrig] session id: 20260925T000000-abcd   (Ctrl-D to exit, /help for slash commands)\n"
        );
    }

    /// The ids a test hands out, in turn.
    fn ids(ids: &[&str]) -> impl FnMut() -> SessionId {
        let mut ids: Vec<SessionId> = ids.iter().map(|id| SessionId::from(id.to_string())).collect();
        ids.reverse();
        move || ids.pop().expect("an id left to draw")
    }

    /// The rule `run`'s `--session-dir` follows: a directory that is not there
    /// yet is created, with its parents, and one that holds anything is
    /// refused -- a record by what it is, anything else by name.
    #[test]
    fn continuation_placement_resolves_relative_and_symlinked_session_roots() {
        let cwd = std::env::current_dir().unwrap();
        let base = tempfile::tempdir_in(&cwd).unwrap();
        let workspace = base.path().join("workspace");
        let directory = workspace.join(".sessions/one");
        std::fs::create_dir_all(&directory).unwrap();
        let relative = directory.strip_prefix(&cwd).unwrap();
        let (resolved, exposed) = continuation_placement(relative, &workspace,
            &Config::default(), &[], &workspace).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&directory).unwrap());
        assert!(exposed);
        let alias = base.path().join("alias");
        std::os::unix::fs::symlink(&workspace, &alias).unwrap();
        assert!(continuation_placement(&alias.join(".sessions/one"), &workspace,
            &Config::default(), &[], &workspace).unwrap().1);
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(!continuation_placement(&outside, &workspace,
            &Config::default(), &[], &workspace).unwrap().1);
        assert!(continuation_placement(&outside.join("missing"), &workspace,
            &Config::default(), &[], &workspace).is_err());
    }

    #[test]
    fn a_session_dir_is_created_if_absent_and_must_be_empty() {
        let root = tempfile::tempdir().expect("a root");
        let store = SessionStore::new(root.path().to_path_buf());
        let elsewhere = tempfile::tempdir().expect("outside the root");
        let missing = elsewhere.path().join("missing/nested");
        let reserved = reserve_session_dir(&store, ids(&["explicit"]), Some(&missing))
            .expect("an absent dir is created");
        assert_eq!(reserved.log_dir, missing.join("logs"));
        assert!(reserved.log_dir.is_dir());
        assert_eq!(
            std::fs::read_link(root.path().join("explicit")).expect("the id's link"),
            std::fs::canonicalize(&missing).expect("the dir"),
            "the id is claimed by its link before anything starts"
        );

        let used = tempfile::tempdir().expect("a used dir");
        std::fs::write(used.path().join("session.json"), "{}").expect("a record");
        let err = reserve_session_dir(&store, ids(&["used"]), Some(used.path()))
            .err()
            .expect("a dir with a record is refused")
            .to_string();
        assert!(err.contains("holds an earlier session's record"), "{err}");

        let notes = tempfile::tempdir().expect("a dir of notes");
        std::fs::write(notes.path().join("notes.md"), "mine").expect("a note");
        let err = reserve_session_dir(&store, ids(&["notes"]), Some(notes.path()))
            .err()
            .expect("a dir with anything in it is refused")
            .to_string();
        assert!(err.contains("is not empty (it holds notes.md)"), "{err}");
        assert!(
            !notes.path().join("logs").exists(),
            "a refused dir gets nothing"
        );
        assert!(
            !root.path().join("used").exists() && !root.path().join("notes").exists(),
            "nor an id under the root"
        );

        let reserved =
            reserve_session_dir(&store, ids(&["sid"]), None).expect("the default layout");
        assert_eq!(reserved.log_dir, root.path().join("sid").join("logs"));
        assert!(reserved.log_dir.is_dir());
    }

    /// A directory at or under the root would be listed twice, once through
    /// its link (#429): refused before anything is made.
    #[test]
    fn a_session_dir_inside_the_root_is_refused() {
        let root = tempfile::tempdir().expect("a root");
        let store = SessionStore::new(root.path().to_path_buf());
        let inside = root.path().join("mine");
        let err = reserve_session_dir(&store, ids(&["sid"]), Some(&inside))
            .err()
            .expect("inside the root")
            .to_string();
        assert!(err.contains("is inside the session root"), "{err}");
        assert!(!inside.exists(), "and nothing was made for it");
    }

    /// An id another session holds is drawn again, for an explicit directory
    /// as for the default layout (#382), and nothing is made under the taken
    /// one.
    #[test]
    fn a_taken_id_is_drawn_again() {
        let root = tempfile::tempdir().expect("a root");
        let store = SessionStore::new(root.path().to_path_buf());
        std::fs::create_dir(root.path().join("taken")).expect("another session's");

        let reserved =
            reserve_session_dir(&store, ids(&["taken", "free"]), None).expect("drawn again");
        assert_eq!(reserved.sid.as_str(), "free");
        assert_eq!(
            std::fs::read_dir(root.path().join("taken"))
                .expect("still there")
                .count(),
            0,
            "the taken one is left as it was"
        );

        let dir = tempfile::tempdir().expect("a session dir");
        let reserved = reserve_session_dir(&store, ids(&["taken", "other"]), Some(dir.path()))
            .expect("drawn again");
        assert_eq!(reserved.sid.as_str(), "other");
        assert!(root.path().join("other").is_symlink());
    }

    /// A claim the root refuses for a reason other than a taken id undoes the
    /// directories this made for the session, and leaves the ones that were
    /// there (#431).
    #[test]
    fn a_refused_claim_undoes_what_it_made() {
        let scratch = tempfile::tempdir().expect("scratch");
        let root = scratch.path().join("root");
        std::fs::write(&root, "not a directory").expect("a root that cannot hold sessions");
        let store = SessionStore::new(root);
        let fresh = scratch.path().join("fresh/nested");
        reserve_session_dir(&store, ids(&["sid"]), Some(&fresh))
            .err()
            .expect("the root cannot be made");
        assert!(
            !scratch.path().join("fresh").exists(),
            "what the reservation made is gone"
        );
        assert!(scratch.path().is_dir(), "and what was there stays");
    }

    /// A `--session-dir` the session cannot write to is refused before the
    /// root links to it, and is left as it was found.
    #[test]
    fn an_unwritable_session_dir_is_refused_before_it_is_linked() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("a root");
        let store = SessionStore::new(root.path().to_path_buf());
        let dir = tempfile::tempdir().expect("a session dir");
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(dir.path(), mode(0o555)).expect("read-only");
        if nix::unistd::access(dir.path(), nix::unistd::AccessFlags::W_OK).is_ok() {
            return; // root writes regardless of the mode
        }
        let refused = reserve_session_dir(&store, ids(&["sid"]), Some(dir.path()));
        std::fs::set_permissions(dir.path(), mode(0o755)).expect("writable again");
        refused.err().expect("logs/ cannot be made");
        let entries = |dir: &Path| std::fs::read_dir(dir).expect("readable").count();
        assert_eq!(entries(root.path()), 0, "the root links to nothing");
        assert_eq!(entries(dir.path()), 0, "the directory is as it was");
    }

    /// Two invocations naming one directory: the first holds it until it
    /// returns, and the second is refused before it creates or writes anything
    /// there. Once the first lets go, the directory can be taken again.
    #[test]
    fn a_session_dir_is_held_by_one_invocation_at_a_time() {
        let root = tempfile::tempdir().expect("a root");
        let store = SessionStore::new(root.path().to_path_buf());
        let dir = tempfile::tempdir().expect("a session dir");

        let held = reserve_session_dir(&store, ids(&["first"]), Some(dir.path())).expect("free");
        std::fs::remove_dir(dir.path().join("logs")).expect("the first made logs/");
        let err = reserve_session_dir(&store, ids(&["second"]), Some(dir.path()))
            .err()
            .expect("held by the first")
            .to_string();
        assert!(err.contains("is in use by another `outrig run-new`"), "{err}");
        assert!(
            !dir.path().join("logs").exists(),
            "the refused one made nothing there"
        );

        drop(held);
        reserve_session_dir(&store, ids(&["second"]), Some(dir.path())).expect("free again");
    }
}
