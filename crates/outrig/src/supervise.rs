//! Ownership for cleanup work that outlives the future which owed it.
//!
//! `Drop` cannot await, so a destructor cannot run the `podman rm -f` or
//! `buildah rm` that a cancelled future left owing. What it *can* do is spawn
//! a detached process and hand the reap to someone else. That is what this
//! module is: [`detach_cleanup`] launches the cleanup command without
//! user-facing stdio and moves its handle onto the reaper thread.
//!
//! Two properties come from being an ordinary OS process rather than a task:
//!
//! - It needs no tokio runtime, so it is callable from `Drop` and from the
//!   panic sweep -- the two places that have no runtime to lean on.
//! - It runs to completion even if outrig's runtime is torn down, or outrig
//!   itself exits, immediately afterwards. A spawned task would be cancelled
//!   by either. Ordered build cleanups also carry their bounded retries in
//!   the detached shell; a lone command's reaper retries require outrig to
//!   remain alive.
//!
//! Reaping is what this adds over a bare fire-and-forget spawn. Without it
//! every cleanup leaves a zombie for the life of the process, which is what
//! the pre-0.2.0 detached removal did.
//!
//! There is **one** reaper thread for the process, and it polls with
//! `try_wait` rather than blocking on one child at a time. Both halves matter:
//! a thread per cleanup would let a burst of cancellations -- or a single
//! interceptor shutdown with many attachments -- spend threads, pids and stack
//! reservations in proportion to how many cleanups are in flight, and a queue
//! of blocking waits would let one wedged `podman rm` delay the reaping of
//! every cleanup behind it. Polling costs nothing while idle, because the
//! thread blocks on the channel whenever it is holding no children.
//!
//! See [`crate::process`] for the other half of the story -- the child
//! processes outrig itself is waiting on, and what dropping their future
//! guarantees.
//!
//! An owner that drops a future part way can wait for the cleanup that drop
//! started, and for no other. [`Tracked`] makes its [`Owed`] the owner of the
//! cleanup this thread starts while it polls or drops the future, and each
//! piece started then counts against it: a detached command until the reaper
//! is done with it, a killed process group ([`owe`]) until it is proven
//! empty, blocking work that outlived its future ([`blocking`]) until it
//! returns, and a child process the future dropped until it is reaped.
//! Cleanup started on other threads, or on this one outside those polls,
//! belongs to whoever started it. [`Abandonable`] is the public face of this,
//! for a caller that cancels and then exits.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::process::{Child, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::process::Cmd;

/// How often the reaper re-checks the children it is holding. Only paid while
/// it is holding some; it blocks on the channel otherwise.
const REAP_POLL: Duration = Duration::from_millis(50);

/// How long a cleanup gets before the reaper concludes it is wedged and kills
/// it.
///
/// This is a bound on the *population*, not an opinion about how long a
/// removal should take: without it, cleanups that never return accumulate as
/// live processes for the life of the process, and a caller that cancels
/// repeatedly against a wedged engine would spend pids and handles without
/// limit. A healthy `podman rm -f` finishes in well under a second even when
/// it has to stop the container first, so a minute is far past "slow" and
/// squarely in "will not finish".
const WEDGED_CLEANUP: Duration = Duration::from_secs(60);

/// Whether a cleanup command may be issued a second time.
///
/// A retry re-resolves whatever the command names, at a moment later than the
/// attempt that failed -- so the question is not "did it fail" but "can this
/// argv still mean the same thing". For a per-attempt label or a nonce-bearing
/// name, yes: nothing else on the machine can ever become that. For a bare
/// container name or a pid, no: the engine and the kernel hand both out again,
/// and a retry landing after one moved on would act on whoever holds it now --
/// deleting a replacement container, or entering a replacement namespace and
/// dropping *its* nft table. That is a worse outcome than the leak the retry
/// exists to prevent, so the caller states which kind it has rather than this
/// module guessing from an argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reissue {
    /// The command selects something only this attempt can be.
    Safe,
    /// The command selects by an identity that can be reused. Issued once.
    Once,
    /// A shell that owns its retries. Retry transient spawn failures only,
    /// never replay a shell that started. It reports attempt/backoff boundaries
    /// on stdout, allowing the group watchdog to reset for each phase.
    SelfRetrying,
}

/// What this module has done to the attempt in flight.
///
/// Per attempt, never per obligation: a retry is a different process, so it
/// gets its own wedge deadline and inherits nothing that was aimed at the
/// attempt before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kill {
    /// Nothing yet -- this attempt's wedge deadline is still ahead of it.
    Untried,
    /// Delivered, so an ending that carries no exit code is this module's.
    Sent,
    /// Attempted and refused. Nothing reached the attempt, so however it ends
    /// is not this module's doing; recorded rather than left `Untried` so the
    /// same failing kill is not re-issued and re-logged on every poll.
    Failed,
}

/// Whether a finished attempt was ended by this module's wedge kill, rather
/// than merely having been signalled while one was in flight.
///
/// A delivered kill alone is not proof of causation, and neither half of the
/// question can be dropped.
///
/// `Child::kill` returning `Ok` says a `SIGKILL` was *queued*, not that it is
/// what the process died of. A cleanup can reach its own ending in the window
/// between the `try_wait` that reported it running and the `kill` that follows,
/// and the kill then succeeds against a process that is already a zombie -- so
/// a real non-zero exit would be filed as "we stopped it" and lose the retry it
/// had coming. Something else can win the race too: these cleanups inherit
/// outrig's process group, so a Ctrl-C or an operator's `SIGTERM` reaches them,
/// and either can be the signal `wait` collects after this module's `SIGKILL`
/// went out.
///
/// So the status has to match what was sent, not merely be a signal. `SIGKILL`
/// after a delivered `SIGKILL` is this module's doing; an exit code means the
/// command reached its own ending whatever happened afterwards, and any other
/// signal means something else ended it and the outcome is unknown -- which is
/// the case a replayable cleanup exists for.
///
/// The one it cannot separate is the OOM killer, which sends `SIGKILL` too.
/// Unfixable from an exit status, and the conservative way round: a machine
/// that is out of memory is not one to spend three more processes on.
fn ended_by_our_kill(kill: Kill, status: &std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    kill == Kill::Sent && status.signal() == Some(nix::sys::signal::Signal::SIGKILL as i32)
}

/// Retries a failed cleanup gets before the obligation is abandoned.
///
/// A cleanup that exits non-zero has *not* discharged its obligation, and
/// nothing else will notice: the guard that owed it is gone, there is no
/// caller to report to, and no sweep comes later. Dropping it on the first
/// non-zero exit means a container survives a moment of engine or storage
/// contention permanently, which is the outcome this whole module exists to
/// prevent.
///
/// Finite, because the other failure mode is a removal that can never succeed
/// -- a name that no longer exists, a filter that matches nothing on an engine
/// that reports it as an error -- and retrying that forever would spend
/// processes on it forever. Two retries covers a transient lock; a third
/// attempt failing says the answer is not going to change.
pub(crate) const CLEANUP_RETRIES: u8 = 2;

/// Delay before the first retry; doubled for each one after it.
///
/// Long enough that a retry is not simply the same contended instant again,
/// short enough that the whole sequence is over well inside a session
/// teardown.
pub(crate) const RETRY_BACKOFF: Duration = Duration::from_millis(250);

/// Most *arrivals* the reaper accepts in one pass before it scans.
///
/// Draining until the channel reports empty reads well and starves under
/// sustained ingress: a producer that keeps the queue non-empty would keep the
/// reaper accepting forever, and neither the exit reaping nor the deadline
/// above would ever run. A cap makes each pass finite regardless of arrival
/// rate, and anything still queued is taken on the next one.
///
/// Counted per pass, and deliberately not against the number of cleanups being
/// held: a cap on the population would stop bulk admission precisely when
/// there is a backlog, leaving one arrival per scan.
const REAP_BATCH: usize = 64;

/// Run `cmd` as a detached cleanup process and take responsibility for
/// reaping it.
///
/// Synchronous and runtime-free: safe from `Drop` and from the panic sweep. The
/// exit status is unavailable by construction -- nobody is left to receive it
/// -- so this is for obligations whose failure has nowhere to go. A caller
/// that can await and wants the status should run the command through
/// [`crate::process`] instead.
pub(crate) fn detach_cleanup(cmd: Cmd, reissue: Reissue) {
    detach_cleanup_chain(vec![cmd], reissue);
}

/// [`detach_cleanup`] for obligations that have to run *in order*.
///
/// Handing the reaper one command at a time hands it no ordering: each call
/// spawns its own child and returns, so two cleanups race. Where the second
/// depends on the first having finished, they have to arrive as one
/// obligation, which is what this is.
///
/// Every command runs, in the order given. They are sequenced, not
/// conditional: the later ones are owed whatever became of the earlier, and
/// each gets its own attempt budget.
pub(crate) fn detach_cleanup_chain(cmds: Vec<Cmd>, reissue: Reissue) {
    let mut cmds = std::collections::VecDeque::from(cmds);
    let Some(cmd) = cmds.pop_front() else {
        return;
    };
    // Asked before the head is started, not after it has failed to be taken.
    // Without a reaper there is nothing to notice one command ending and start
    // the next, and the only sequencer left is a shell -- so a chain goes out
    // as one from the start, rather than being launched and then needing a
    // thread to put back in order. That matters because the paths that lose
    // the reaper are the ones out of threads.
    if !cmds.is_empty() && reaper().is_none() {
        Debt::new().fail(format!(
            "cleanup `{}` ran where nothing supervised it",
            cmd.program
        ));
        let mut whole = std::collections::VecDeque::from(vec![cmd]);
        whole.extend(cmds);
        spawn_orphaned_chain(whole);
        return;
    }
    let program = cmd.program;
    let waiting = match spawn_attempt(&cmd, reissue) {
        // Timestamped at spawn, not at dequeue: the deadline is about how long
        // the command has been running, and time spent queued is time running.
        Ok(started) => Wait::started(cmd, started, reissue, cmds),
        // It never started. A binary that is missing or not executable will
        // still be missing in 250 ms, but a process table that was briefly
        // full will not -- and dropping the obligation there loses a resource
        // to a moment of pressure, which is exactly when cleanups arrive in
        // bulk.
        Err(e) => match Wait::pending(cmd, reissue, cmds, &e) {
            Some(waiting) => waiting,
            None => return,
        },
    };

    // Nobody took it. Reaching here takes running out of threads for the whole
    // process -- the reaper is created once, and its channel is unbounded.
    let unqueued = match reaper() {
        Some(reaper) => match reaper.send(waiting) {
            Ok(()) => return,
            Err(std::sync::mpsc::SendError(waiting)) => waiting,
        },
        None => waiting,
    };

    hand_back(unqueued, program);
}

/// What becomes of an obligation the reaper would not take.
///
/// Split out because it is the only path on which a chain loses its
/// sequencing, and a path that is only reached when a process is out of
/// threads is a path nothing exercises by accident.
fn hand_back(unqueued: Wait, program: &'static str) {
    // A thread rather than a task because this is reached from destructors,
    // where there may be no runtime, and only on a path that already means the
    // process is out of threads for the reaper.
    tracing::debug!(
        target: "outrig::supervise",
        program,
        "no reaper available; this cleanup is supervised on a thread of its own"
    );
    // The obligation is handed over whole -- the attempt in flight, its wedge
    // deadline, its retries and the rest of its chain -- and driven by the same
    // `still_owed` the reaper polls. Waiting the head out and then launching
    // the tail, which this used to do, dropped every one of those: a wedged
    // head held the thread forever, a `wait` that failed started the tail with
    // nothing proving the head had ended, and a replayable command that exited
    // non-zero was never retried.
    let handed = std::sync::Arc::new(std::sync::Mutex::new(Some(unqueued)));
    let taken = handed.clone();
    let spawned = std::thread::Builder::new()
        .name("outrig-cleanup-tail".to_string())
        .spawn(move || {
            // A failed spawn drops the closure rather than handing it back, so
            // the obligation travels through the mutex: whichever side gets it
            // out is the one that owes it.
            let Some(mut waiting) = taken.lock().ok().and_then(|mut held| held.take()) else {
                return;
            };
            while waiting.still_owed() {
                std::thread::sleep(REAP_POLL);
            }
        });
    if spawned.is_ok() {
        return;
    }
    let Some(waiting) = handed.lock().ok().and_then(|mut held| held.take()) else {
        return;
    };
    // Whatever happens below runs unreaped, or not at all, so nothing proves it.
    waiting.owed.fail(format!(
        "cleanup `{program}` ran where nothing supervised it"
    ));

    let Some(mut head) = waiting.child else {
        // Nothing is running at all: the first attempt hit a transient spawn
        // failure and the retry it was queued for has nowhere to happen now.
        // One more attempt, inline and unreaped, because `Drop` cannot wait out
        // a backoff and an unreaped cleanup still beats no cleanup. If even
        // that fails, the obligation is genuinely lost -- say so plainly rather
        // than logging the running-cleanup line, which would read as though
        // something were still in flight.
        spawn_orphaned_chain(waiting.then);
        match spawn_cleanup(&waiting.cmd) {
            Ok(_) => tracing::debug!(
                target: "outrig::supervise",
                program,
                "no reaper available; retried cleanup runs unreaped"
            ),
            Err(_) => tracing::debug!(
                target: "outrig::supervise",
                program,
                "cleanup could not be started and could not be queued; the \
                 resource is abandoned"
            ),
        }
        return;
    };
    if waiting.then.is_empty() {
        // Nothing is queued behind it, so there is no ordering to keep and
        // nothing to wait for. It runs unreaped, which is what this path costs.
        return;
    }
    // Reached only when the reaper thread has died *and* no thread can be made,
    // at which point a short block is the least bad of three bad options: the
    // tail started beside a head still running is the ordering failure the
    // chain exists to prevent, and dropping it loses the tail's obligations
    // for good.
    tracing::debug!(
        target: "outrig::supervise",
        "the rest of a cleanup chain has no thread to sequence it; \
         waiting the head out in place"
    );
    if !proved_gone(&mut head, &waiting.cmd, WEDGED_CLEANUP) {
        // Abandoned rather than run beside a head that may still be going.
        // This is the one outcome that is merely bad rather than wrong.
        tracing::debug!(
            target: "outrig::supervise",
            remaining = waiting.then.len(),
            "a wedged cleanup head could not be proved gone; the rest of \
             its chain is abandoned rather than run beside it"
        );
        return;
    }
    spawn_orphaned_chain(waiting.then);
}

/// Waits `head` out for `patience`, kills it if it is still running by then,
/// and answers whether it is *proved* gone -- signalled **and** collected,
/// rather than merely signalled.
///
/// Only a `true` here lets the rest of a cleanup chain start. A head that
/// cannot be collected may still be running, and a tail started beside it is
/// the overlap the chain exists to prevent; a kill that was refused proves
/// nothing either. Both waits are bounded because the caller may be a
/// destructor.
///
/// What is proved is about *this* process. A command that acts through an
/// agent -- `podman exec`, whose container-side process outlives its killed
/// client -- may still have work going on the other side, and no kill here can
/// establish otherwise.
fn proved_gone(head: &mut Child, cmd: &Cmd, patience: Duration) -> bool {
    let deadline = Instant::now() + patience;
    loop {
        match head.try_wait() {
            Ok(Some(_)) => return true,
            // It cannot be collected, so nothing will ever prove it ended,
            // and signalling something unreapable proves nothing either.
            Err(_) => return false,
            Ok(None) if Instant::now() >= deadline => break,
            Ok(None) => std::thread::sleep(REAP_POLL),
        }
    }
    // `patience` is this module's definition of wedged, and what it does to a
    // wedged command everywhere else is kill it. What is lost is a command
    // that was not going to finish anyway; what is kept is the sequence.
    tracing::debug!(
        target: "outrig::supervise",
        "a cleanup head did not end within the wedged deadline; killing it so \
         the rest of its chain can run in order"
    );
    if kill_cleanup(head, cmd).is_err() {
        return false;
    }
    let until = Instant::now() + patience;
    loop {
        match head.try_wait() {
            Ok(Some(_)) => return true,
            Err(_) => return false,
            Ok(None) if Instant::now() >= until => return false,
            Ok(None) => std::thread::sleep(REAP_POLL),
        }
    }
}

/// Start what is left of a chain with nobody to sequence it.
///
/// Reached only when the reaper is unavailable or gone, which is also the only
/// path on which ordering cannot be kept: there is nothing left to notice one
/// command ending and start the next. Launching them anyway is the lesser
/// loss -- the alternative is dropping them, with nothing coming to discharge
/// what they owed.
fn spawn_orphaned_chain(then: std::collections::VecDeque<Cmd>) {
    if then.is_empty() {
        return;
    }
    let remaining = then.len();
    if let Err(e) = spawn_cleanup(&ordered_shell(then)) {
        tracing::debug!(
            target: "outrig::supervise",
            error = %e,
            remaining,
            "the rest of a cleanup chain could not be started and is abandoned"
        );
        return;
    }
    tracing::debug!(
        target: "outrig::supervise",
        remaining,
        "no reaper available; the rest of the chain runs unreaped, in one shell"
    );
}

/// The commands as a single `sh` that runs them in order.
///
/// A sequencer that needs no runtime and no reaper: it is an ordinary process,
/// so it outlives outrig itself -- the later command still runs when the CLI
/// exits on the error while an earlier one is slow -- and ordering holds on the
/// path where neither is available, where launching the commands side by side
/// is exactly that failure. It starts the next the moment the last one answers,
/// "not known" included.
///
/// Wedging is bounded from outside, by [`kill_cleanup`]: the shell runs in a
/// process group of its own, and the reaper's watchdog
/// signals the group, shell and running command alike. Nothing in here signals
/// anything by number, so no pid it names can have been recycled. What a kill
/// gives up is the tail, which is no loss for a chain of removals: whatever
/// wedged one of them is what the next one would have waited on.
///
/// Every argv element is passed as a positional parameter and referenced by
/// index, so nothing is interpolated into the script: an argument is bytes
/// that no quoting rule gets to see.
fn ordered_shell(cmds: std::collections::VecDeque<Cmd>) -> Cmd {
    let mut script = String::new();
    let mut argv: Vec<std::ffi::OsString> = Vec::new();
    for cmd in cmds {
        let words = shell_words(&cmd, &mut argv);
        if !script.is_empty() {
            script.push_str("; ");
        }
        script.push_str(&words);
    }
    Cmd::new("sh")
        .arg("-c")
        .arg(script)
        .arg("outrig")
        .args(argv)
        .in_own_process_group()
}

/// Positional parameters keep arbitrary argv bytes out of shell source.
fn shell_words(cmd: &Cmd, argv: &mut Vec<std::ffi::OsString>) -> String {
    debug_assert!(
        !cmd.carries_hidden(),
        "a cleanup chain runs only plain argv"
    );
    std::iter::once(std::ffi::OsString::from(cmd.program))
        .chain(cmd.exec_args().iter().cloned())
        .map(|word| {
            argv.push(word);
            format!("\"${{{}}}\"", argv.len())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Unlike reaper retries, these attempts survive the owning process exiting.
/// Each removal spends only its own budget; a terminal failure still advances
/// to the next removal. Stderr is captured only to recognize an absent target.
fn retrying_shell(cmds: Vec<(Cmd, Reissue, &'static str)>) -> Cmd {
    // The progress reader disappears when outrig exits. Ignore SIGPIPE and
    // failed writes so losing that observer cannot stop the surviving shell.
    let mut script = String::from(
        "trap '' PIPE; progress() { printf . 2>/dev/null || :; }; \
         cleanup() { absent=$1; delays=$2; shift 2; \
         for delay in $delays; do \
         progress; [ \"$delay\" = 0 ] || sleep \"$delay\"; progress; \
         error=$(\"$@\" 2>&1 >/dev/null); status=$?; \
         [ \"$status\" -eq 0 ] && return 0; \
         case \"$error\" in *\"$absent\"*) return 0 ;; esac; \
         done; return \"$status\"; }; ",
    );
    let mut argv = Vec::new();
    for (cmd, reissue, absent) in cmds {
        assert!(
            !absent.is_empty(),
            "an absent-target sentinel must not match everything"
        );
        argv.push(std::ffi::OsString::from(absent));
        let absent_word = format!("\"${{{}}}\"", argv.len());
        let mut delays = String::from("0");
        if reissue == Reissue::Safe {
            for retry in 0..CLEANUP_RETRIES {
                delays.push_str(&format!(
                    " {}",
                    (RETRY_BACKOFF * (1 << retry)).as_secs_f64()
                ));
            }
        }
        argv.push(std::ffi::OsString::from(delays));
        let delays_word = format!("\"${{{}}}\"", argv.len());
        let words = shell_words(&cmd, &mut argv);
        script.push_str(&format!("cleanup {absent_word} {delays_word} {words}; "));
    }
    Cmd::new("sh")
        .arg("-c")
        .arg(script)
        .arg("outrig")
        .args(argv)
        .in_own_process_group()
}

/// Kill the process `child` is, and with it -- for a chain -- whatever it is
/// running.
///
/// `child` is unreaped, which is what makes the signal safe to send: its pid is
/// not free to be handed to anything else while the kernel still holds its
/// status, and a group named by it is not free either.
fn kill_cleanup(child: &mut Child, cmd: &Cmd) -> std::io::Result<()> {
    if cmd.leads_process_group() {
        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(child.id() as i32),
            nix::sys::signal::Signal::SIGKILL,
        )
        .map_err(std::io::Error::from)
    } else {
        child.kill()
    }
}

/// A shell's private, nonblocking progress reader. A socket pair lets us
/// configure the reader before spawning, so any setup failure still means no
/// shell ran and is safe to retry. Only the parent end is nonblocking.
type Progress = std::os::unix::net::UnixStream;

fn spawn_attempt(cmd: &Cmd, reissue: Reissue) -> std::io::Result<(Child, Option<Progress>)> {
    if reissue != Reissue::SelfRetrying {
        return spawn_cleanup(cmd).map(|child| (child, None));
    }
    let (reader, writer) = Progress::pair()?;
    reader.set_nonblocking(true)?;
    let stdout = Stdio::from(std::os::fd::OwnedFd::from(writer));
    spawn_cleanup_with_stdout(cmd, stdout).map(|child| (child, Some(reader)))
}

/// Start one attempt at `cmd`, with stdio nulled.
fn spawn_cleanup(cmd: &Cmd) -> std::io::Result<Child> {
    spawn_cleanup_with_stdout(cmd, Stdio::null())
}

fn spawn_cleanup_with_stdout(cmd: &Cmd, stdout: Stdio) -> std::io::Result<Child> {
    cmd.std_command()
        .stdin(Stdio::null())
        .stdout(stdout)
        // Read back only to tell a target that was never there from a
        // refusal, so a command that does not ask keeps discarding it.
        .stderr(if cmd.absent().is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()
        .inspect_err(|e| {
            tracing::debug!(
                target: "outrig::supervise",
                program = cmd.program,
                error = %e,
                "cleanup command failed to spawn"
            );
        })
}

/// Whether a failure to spawn could come out differently in a moment.
///
/// `EAGAIN` and `ENOMEM` are the fan-out cases -- a full process table, a
/// memory ceiling -- and they pass. A binary that is missing or not executable
/// will not become either, so retrying that only spends attempts.
fn spawn_failure_is_transient(e: &std::io::Error) -> bool {
    !matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    )
}

/// The process-wide reaper, started on first use.
///
/// Only a *successful* start is remembered. Failing to spawn a thread is a
/// symptom of momentary resource pressure -- which is exactly when cleanups
/// pile up -- so caching that failure would disable reaping for the rest of
/// the process, permanently, on the strength of one bad instant. Each caller
/// retries instead.
fn reaper() -> Option<Sender<Wait>> {
    static REAPER: Mutex<Option<Sender<Wait>>> = Mutex::new(None);

    let mut started = REAPER.lock().ok()?;
    if let Some(tx) = started.as_ref() {
        return Some(tx.clone());
    }

    let (tx, rx) = channel::<Wait>();
    std::thread::Builder::new()
        .name("outrig-reap".to_string())
        .spawn(move || reap_loop(rx))
        .ok()?;
    *started = Some(tx.clone());
    Some(tx)
}

/// Hold every handed-over child until it exits, killing any that wedges.
///
/// `try_wait` never blocks, so a cleanup that hangs costs one entry in a `Vec`
/// and delays nothing else -- the reason this polls rather than waiting on one
/// child at a time. The thread parks on `recv` whenever it holds nothing, so
/// an idle process does not poll at all.
fn reap_loop(rx: Receiver<Wait>) {
    let mut waiting: Vec<Wait> = Vec::new();
    while admit_pass(&rx, &mut waiting) {
        waiting.retain_mut(Wait::still_owed);
    }
}

/// Admit one pass's worth of arrivals into `held`. Returns whether the reaper
/// should keep going.
///
/// One receive opens the pass -- blocking while `held` is empty, since there is
/// nothing to poll for -- and whatever is already queued follows it, so a burst
/// costs one scan rather than one per arrival. That opening receive spends
/// budget like any other arrival, so a pass never takes more than
/// [`REAP_BATCH`] in total.
///
/// The budget counts **arrivals**, and how many cleanups are already held is no
/// part of it: a budget against the held population would stop admitting in
/// bulk exactly when there is a backlog, leaving one arrival per scan -- the
/// quadratic the batching exists to avoid.
///
/// A disconnected channel ends the loop only while nothing is held: children
/// already in hand are still owed their reaps, and finishing them needs no
/// further arrival.
///
/// Generic over the item so the reaper's own bookkeeping -- not merely an inner
/// helper of it -- is exercisable against a plain channel; `reap_loop` is the
/// only caller that passes real children.
fn admit_pass<T>(rx: &Receiver<T>, held: &mut Vec<T>) -> bool {
    // What is left of the pass's allowance. The receive that opens it draws on
    // the same one as the arrivals that follow.
    let mut budget = REAP_BATCH;

    if held.is_empty() {
        match rx.recv() {
            Ok(item) => {
                held.push(item);
                budget -= 1;
            }
            // Unreachable while a sender is cached, but returning is the only
            // non-spinning answer if it ever is.
            Err(_) => return false,
        }
    } else if let Ok(item) = rx.recv_timeout(REAP_POLL) {
        held.push(item);
        budget -= 1;
    }

    // `take` stops without consuming a further arrival, so whatever the budget
    // does not cover stays queued for the next pass.
    held.extend(rx.try_iter().take(budget));
    true
}

/// One cleanup obligation: the attempt running now, and what is left to try.
struct Wait {
    /// Kept so a failed attempt can be replayed. Cheap -- a program name and
    /// its argv -- and safe to replay only when `reissue` says so.
    cmd: Cmd,
    /// The attempt in flight, or `None` between attempts.
    child: Option<Child>,
    /// Attempt/backoff boundaries from an internally retrying shell.
    progress: Option<Progress>,
    /// When the attempt in flight began. Reset per attempt, since the wedged
    /// deadline is about one command rather than the obligation. A shell's
    /// progress also resets it at each attempt/backoff boundary.
    since: Instant,
    /// How long an attempt gets before it counts as wedged. Always
    /// [`WEDGED_CLEANUP`] outside tests, which drive it down rather than
    /// sleeping out a minute to watch one deadline pass.
    patience: Duration,
    /// What this module has done to the attempt in flight. Reset alongside
    /// `since`, for the same reason: it is a fact about one command.
    kill: Kill,
    reissue: Reissue,
    /// The rest of an ordered chain, each started only once the one before it
    /// has ended. Empty for the single-command case.
    then: std::collections::VecDeque<Cmd>,
    /// Attempts left after this one.
    retries_left: u8,
    /// When the next attempt may start, while `child` is `None`.
    retry_at: Option<Instant>,
    /// The owner this obligation is owed to, if it was started under one.
    owed: Debt,
}

impl Wait {
    fn started(
        cmd: Cmd,
        (child, progress): (Child, Option<Progress>),
        reissue: Reissue,
        then: std::collections::VecDeque<Cmd>,
    ) -> Self {
        let mut waiting = Self::running(cmd, child, reissue, then);
        waiting.progress = progress;
        waiting
    }

    /// An obligation whose first attempt is already running.
    fn running(
        cmd: Cmd,
        child: Child,
        reissue: Reissue,
        then: std::collections::VecDeque<Cmd>,
    ) -> Self {
        Self {
            cmd,
            child: Some(child),
            progress: None,
            since: Instant::now(),
            patience: WEDGED_CLEANUP,
            kill: Kill::Untried,
            reissue,
            then,
            retries_left: if reissue == Reissue::Safe {
                CLEANUP_RETRIES
            } else {
                0
            },
            retry_at: None,
            owed: Debt::new(),
        }
    }

    /// An obligation whose first attempt could not be started, for a reason
    /// that may not hold in a moment. `None` when there is nothing worth
    /// queueing -- a one-shot cleanup, a budget of zero, or a permanent
    /// failure like a missing binary.
    fn pending(
        cmd: Cmd,
        reissue: Reissue,
        then: std::collections::VecDeque<Cmd>,
        e: &std::io::Error,
    ) -> Option<Self> {
        let retries_left = Self::budget(reissue);
        if retries_left == 0 || !spawn_failure_is_transient(e) {
            Debt::new().fail(format!(
                "cleanup `{}` could not be started: {e}",
                cmd.program
            ));
            // The rest of the chain is still owed even though this one never
            // started, so it is handed back rather than dropped with it.
            if !then.is_empty() {
                detach_cleanup_chain(then.into(), reissue);
            }
            return None;
        }
        Some(Self {
            cmd,
            child: None,
            progress: None,
            since: Instant::now(),
            patience: WEDGED_CLEANUP,
            kill: Kill::Untried,
            reissue,
            then,
            retries_left: retries_left - 1,
            retry_at: Some(Instant::now() + RETRY_BACKOFF),
            owed: Debt::new(),
        })
    }

    /// Start the next command in the chain, if there is one. Returns whether
    /// this obligation is still owed.
    fn advance(&mut self) -> bool {
        let Some(next) = self.then.pop_front() else {
            return false;
        };
        self.cmd = next;
        self.child = None;
        self.since = Instant::now();
        self.kill = Kill::Untried;
        self.retries_left = Self::budget(self.reissue);
        self.retry_at = None;
        self.start_retry()
    }

    fn budget(reissue: Reissue) -> u8 {
        match reissue {
            Reissue::Safe | Reissue::SelfRetrying => CLEANUP_RETRIES,
            Reissue::Once => 0,
        }
    }

    /// Whether this obligation still needs holding.
    ///
    /// Three states end it: the cleanup succeeded, it failed with nothing left
    /// to try, or it cannot be reaped at all. A non-zero *exit* with retries
    /// left is not an ending -- the resource is still there, and nothing else
    /// is coming for it.
    fn still_owed(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return self.start_retry();
        };
        if let Some(progress) = self.progress.as_mut() {
            use std::io::Read;
            let mut bytes = [0; 256];
            // The shell has finitely many phases; bound the drain anyway so
            // progress can never starve the reaper's other obligations.
            if matches!(progress.read(&mut bytes), Ok(n) if n > 0) {
                self.since = Instant::now();
            }
        }
        match child.try_wait() {
            // Still running: kill it if it has had too long, and keep holding
            // it either way so the kill is collected rather than left a
            // zombie.
            Ok(None) => {
                if self.kill == Kill::Untried && self.since.elapsed() >= self.patience {
                    match kill_cleanup(child, &self.cmd) {
                        Ok(()) => {
                            self.kill = Kill::Sent;
                            tracing::debug!(
                                target: "outrig::supervise",
                                pid = child.id(),
                                "cleanup command did not finish; killed"
                            );
                        }
                        // Nothing was delivered, so nothing was done to this
                        // attempt and no ending of it is ours. Recorded, so the
                        // kill is neither re-issued nor re-logged on every poll
                        // from here on.
                        Err(e) => {
                            self.kill = Kill::Failed;
                            tracing::debug!(
                                target: "outrig::supervise",
                                pid = child.id(),
                                error = %e,
                                "cleanup command did not finish and could not be killed"
                            );
                        }
                    }
                }
                true
            }
            Ok(Some(status)) if status.success() => self.advance(),
            // The target was never there, or is already gone: what the
            // removal is for is done.
            Ok(Some(_)) if self.found_target_absent() => self.advance(),
            // Killed by this module for wedging, and so terminal whatever the
            // budget says: the next attempt would be the same command against
            // the same engine that just held it for `WEDGED_CLEANUP`, and the
            // deadline exists to stop spending processes on that.
            Ok(Some(status)) if ended_by_our_kill(self.kill, &status) => {
                tracing::debug!(
                    target: "outrig::supervise",
                    program = self.cmd.program,
                    "cleanup command was killed for wedging; the resource is abandoned"
                );
                self.owed.fail(format!(
                    "cleanup `{}` was killed for wedging",
                    self.cmd.program
                ));
                self.advance()
            }
            Ok(Some(_)) if self.retries_left == 0 => {
                tracing::debug!(
                    target: "outrig::supervise",
                    program = self.cmd.program,
                    reissue = ?self.reissue,
                    "cleanup command failed with no attempts left; the \
                     resource is abandoned"
                );
                self.owed.fail(format!(
                    "cleanup `{}` failed with no attempts left",
                    self.cmd.program
                ));
                self.advance()
            }
            // Everything else that did not exit zero, signals included. A
            // signal leaves the engine-side outcome *unknown* rather than
            // known-failed -- an OOM kill or an operator's SIGKILL says
            // nothing about whether the container went away -- and unknown is
            // the case a replayable cleanup is for. Neither a one-shot nor a
            // started self-retrying shell reaches here: its budget is zero.
            Ok(Some(_)) => {
                let backoff = RETRY_BACKOFF * (1 << (CLEANUP_RETRIES - self.retries_left) as u32);
                self.retries_left -= 1;
                self.child = None;
                self.retry_at = Some(Instant::now() + backoff);
                true
            }
            // `try_wait` itself failing means this child can never be
            // collected, so nothing will ever prove it ended -- and a tail
            // started on an unproved head is the overlap the chain exists to
            // prevent. Holding it achieves nothing either, so the obligation
            // ends here and what was queued behind it is abandoned rather than
            // run beside something that may still be going.
            Err(_) => {
                if !self.then.is_empty() {
                    tracing::debug!(
                        target: "outrig::supervise",
                        program = self.cmd.program,
                        remaining = self.then.len(),
                        "a cleanup head could not be collected; the rest of its \
                         chain is abandoned rather than run beside it"
                    );
                }
                self.owed.fail(format!(
                    "cleanup `{}` could not be collected",
                    self.cmd.program
                ));
                false
            }
        }
    }

    /// Whether the attempt that just exited said its target was not there,
    /// for a command that [says what that sounds like](Cmd::absent_is_done).
    fn found_target_absent(&mut self) -> bool {
        use std::io::Read as _;

        let (Some(sentinel), Some(child)) = (self.cmd.absent(), self.child.as_mut()) else {
            return false;
        };
        let Some(stderr) = child.stderr.take() else {
            return false;
        };
        // The child has exited, so this ends at once; the bound is for a
        // grandchild that kept the pipe.
        let mut said = Vec::new();
        let _ = stderr.take(64 * 1024).read_to_end(&mut said);
        String::from_utf8_lossy(&said).contains(sentinel)
    }

    /// Start the next attempt once its backoff has elapsed. Returns whether
    /// this is still owed.
    fn start_retry(&mut self) -> bool {
        match self.retry_at {
            Some(at) if Instant::now() < at => true,
            _ => match spawn_attempt(&self.cmd, self.reissue) {
                Ok((child, progress)) => {
                    tracing::debug!(
                        target: "outrig::supervise",
                        program = self.cmd.program,
                        pid = child.id(),
                        "retrying a cleanup that did not discharge"
                    );
                    self.child = Some(child);
                    self.progress = progress;
                    if self.reissue == Reissue::SelfRetrying {
                        // Only spawn failures may be retried. Once running,
                        // the shell owns all command attempts, even on failure.
                        self.retries_left = 0;
                    }
                    self.since = Instant::now();
                    self.kill = Kill::Untried;
                    self.retry_at = None;
                    true
                }
                // It could not be started, which `spawn_cleanup` recorded.
                // The same classification as the first attempt: a full process
                // table clears, a missing binary does not, and there is no
                // reason for a retry's spawn failure to end an obligation that
                // an initial one would have kept.
                Err(e) => {
                    if self.retries_left == 0 || !spawn_failure_is_transient(&e) {
                        self.owed.fail(format!(
                            "cleanup `{}` could not be started: {e}",
                            self.cmd.program
                        ));
                        return false;
                    }
                    let backoff =
                        RETRY_BACKOFF * (1 << (CLEANUP_RETRIES - self.retries_left) as u32);
                    self.retries_left -= 1;
                    self.retry_at = Some(Instant::now() + backoff);
                    true
                }
            },
        }
    }
}

/// An obligation to remove something, discharged through [`detach_cleanup`]
/// if it is still owed when this is dropped.
///
/// The shape every engine-side resource outrig names *before* the command
/// that creates it wants: arm the guard first, and no instant exists at which
/// the engine could hold the resource with nothing responsible for it. The
/// ordinary paths still remove these themselves, awaited and in order; the
/// guard covers the path that never gets there.
///
/// Removing something twice has to be harmless, because a removal whose
/// outcome is not known gets issued again: `buildah rmi` of a tag that is
/// already gone changes nothing.
pub(crate) struct CleanupGuard(Option<(Cmd, Reissue)>);

impl CleanupGuard {
    /// Take responsibility for running `remove` unless released first.
    ///
    /// `reissue` is the caller's statement about what `remove` selects; see
    /// [`Reissue`], and prefer [`Reissue::Once`] when in doubt, since the cost
    /// of being wrong the other way is someone else's resource.
    pub(crate) fn arm(remove: Cmd, reissue: Reissue) -> Self {
        Self(Some((remove, reissue)))
    }

    /// The removal this guard owes, for a caller that awaits it first.
    ///
    /// Running this one rather than a copy built beside it is what keeps the
    /// awaited removal and the reissue from drifting apart.
    pub(crate) fn removal(&self) -> &Cmd {
        // Only `release` and `Drop` empty it, and both take the guard.
        let (remove, _) = self.0.as_ref().expect("an armed guard holds its removal");
        remove
    }

    /// The resource is gone by other means, or an owner that will remove it
    /// now exists. Release **after** the awaited cleanup, never before: a
    /// cancellation landing inside that cleanup is exactly the case the guard
    /// is for. And only once that cleanup is known to have worked -- releasing
    /// on the strength of a removal that failed disarms the one retry left.
    pub(crate) fn release(mut self) {
        self.0 = None;
    }

    /// Hand the removals `guards` owe to the reaper as one ordered obligation.
    ///
    /// For removals where a later one cannot succeed until an earlier one has:
    /// dropped separately they run side by side, and the later one can spend
    /// its whole retry budget while the earlier is still being refused.
    ///
    /// One shell owns both sequencing and each removal's bounded retries, so
    /// neither depends on the CLI surviving. `absent` is the stderr sentinel
    /// that discharges a removal immediately, without spending its retries.
    /// The reaper must not replay this shell and multiply the retry budgets;
    /// it retries only an unstarted shell, then reaps it and applies the
    /// process-group wedge watchdog, reset at each attempt/backoff boundary.
    pub(crate) fn detach_chain(guards: Vec<(CleanupGuard, &'static str)>) {
        let cmds: Vec<_> = guards
            .into_iter()
            .filter_map(|(mut guard, absent)| {
                guard.0.take().map(|(cmd, reissue)| (cmd, reissue, absent))
            })
            .collect();
        if !cmds.is_empty() {
            detach_cleanup(retrying_shell(cmds), Reissue::SelfRetrying);
        }
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if let Some((cmd, reissue)) = self.0.take() {
            detach_cleanup(cmd, reissue);
        }
    }
}

/// The cleanup one owner's future started, which the owner can wait for.
#[derive(Clone, Default)]
pub(crate) struct Owed(Arc<Mutex<Ledger>>);

#[derive(Default)]
struct Ledger {
    /// Pieces whose [`Debt`] has not been dropped yet.
    held: usize,
    /// Pieces the wait asks whether they have ended; see [`owe`].
    checks: Vec<Check>,
    /// Why each piece that ended is not proven done.
    failed: Vec<String>,
}

/// One piece of owed work, asked whether it has ended: `None` while it runs,
/// then whether it is proven done.
type Check = Box<dyn FnMut() -> Option<Result<(), String>> + Send>;

thread_local! {
    /// The owner of the cleanup this thread starts: set while a [`Tracked`]
    /// polls or drops its future, and by a thread that drops something on that
    /// future's behalf.
    static OWNER: RefCell<Option<Owed>> = const { RefCell::new(None) };
}

impl Owed {
    /// The owner of the cleanup this thread starts now, if there is one.
    pub(crate) fn current() -> Option<Owed> {
        OWNER
            .try_with(|owner| owner.borrow().clone())
            .ok()
            .flatten()
    }

    /// Make this the owner of the cleanup this thread starts until the guard
    /// is dropped.
    pub(crate) fn enter(&self) -> Entered {
        Entered(OWNER.replace(Some(self.clone())))
    }

    /// Wait up to `within` for every piece to end. `Ok` once all of them are
    /// proven done; otherwise why not, one reason per piece, and last how many
    /// were still running when `within` passed.
    pub(crate) async fn settled(&self, within: Duration) -> Result<(), Vec<String>> {
        let deadline = Instant::now() + within;
        while self.running() > 0 && Instant::now() < deadline {
            tokio::time::sleep(REAP_POLL).await;
        }
        let running = self.running();
        let mut why = self.ledger().failed.clone();
        if running > 0 {
            why.push(format!("{running} still running after {within:?}"));
        }
        if why.is_empty() { Ok(()) } else { Err(why) }
    }

    /// How many pieces are still running, once every check has been asked.
    fn running(&self) -> usize {
        let ledger = &mut *self.ledger();
        ledger.checks.retain_mut(|check| match check() {
            None => true,
            Some(Ok(())) => false,
            Some(Err(why)) => {
                ledger.failed.push(why);
                false
            }
        });
        ledger.held + ledger.checks.len()
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What [`Owed::enter`] replaced, put back when this is dropped.
pub(crate) struct Entered(Option<Owed>);

impl Drop for Entered {
    fn drop(&mut self) {
        let _ = OWNER.try_with(|owner| owner.replace(self.0.take()));
    }
}

/// Owe `check` to the owner of the cleanup this thread starts, if there is
/// one: work nothing else reports the end of, which the owner's wait asks
/// whether it has ended. Synchronous and runtime-free, for `Drop`.
pub(crate) fn owe(check: impl FnMut() -> Option<Result<(), String>> + Send + 'static) {
    if let Some(owner) = Owed::current() {
        owner.ledger().checks.push(Box::new(check));
    }
}

/// A piece of cleanup owed to the owner of the cleanup this thread starts, if
/// there is one, held by whatever does the work: owed until this is dropped,
/// and not proven done once [`Debt::fail`] has said why.
pub(crate) struct Debt(Option<Owed>);

impl Debt {
    pub(crate) fn new() -> Self {
        let owner = Owed::current();
        if let Some(owner) = &owner {
            owner.ledger().held += 1;
        }
        Self(owner)
    }

    pub(crate) fn fail(&self, why: String) {
        if let Some(owner) = &self.0 {
            owner.ledger().failed.push(why);
        }
    }
}

impl Drop for Debt {
    fn drop(&mut self) {
        if let Some(owner) = &self.0 {
            let mut ledger = owner.ledger();
            ledger.held -= 1;
            // Work that panicked has not proven it finished.
            if std::thread::panicking() {
                ledger.failed.push("a cleanup panicked".to_string());
            }
        }
    }
}

/// `F`, with the cleanup started while it is polled or dropped owed to
/// [`Tracked::owed`]: what its own failure paths dropped as it ran, and what
/// dropping it part way released.
pub(crate) struct Tracked<F> {
    /// `None` only inside `drop`, which drops it under the owner.
    future: Option<Pin<Box<F>>>,
    owed: Owed,
}

impl<F> Tracked<F> {
    pub(crate) fn new(future: F) -> Self {
        Self {
            future: Some(Box::pin(future)),
            owed: Owed::default(),
        }
    }

    /// The cleanup this future started, to wait for: what it started as it ran,
    /// and, as this drops the future, what that releases. Taking `self` makes
    /// the drop come before any wait.
    pub(crate) fn owed(self) -> Owed {
        self.owed.clone()
    }
}

impl<F: Future> Future for Tracked<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let _owner = self.owed.enter();
        let future = self.future.as_mut().expect("only `drop` takes the future");
        future.as_mut().poll(cx)
    }
}

impl<F> Drop for Tracked<F> {
    fn drop(&mut self) {
        let _owner = self.owed.enter();
        self.future = None;
    }
}

/// How long [`Abandonable::abandon`] waits: the longest grace anything outrig
/// stops is given -- a `buildah build`'s -- with time over for the kill that
/// ends it and the removals queued behind it.
const ABANDON_WAIT: Duration =
    crate::image::BUILD_TERM_GRACE.saturating_add(Duration::from_secs(5));

/// A future whose cancellation can be waited out.
///
/// outrig is cancelled by dropping its futures, and what a drop sets going
/// runs on after it. Most of that is an ordinary process -- a container's
/// removal -- that outlives this one. A stopped `buildah build` does not: it
/// is given a grace to remove its working containers, the grace is kept by a
/// task on the runtime that spawned it, and a process that exits, or a
/// runtime that shuts down, inside the grace kills buildah part way and
/// leaves them behind.
///
/// Poll this in place of the future -- through `&mut` it can be raced and
/// kept -- and to cancel it, [`abandon`](Self::abandon) it rather than
/// dropping it.
pub struct Abandonable<F>(Tracked<F>);

impl<F> Abandonable<F> {
    pub fn new(future: F) -> Self {
        Self(Tracked::new(future))
    }

    /// Drop the future, and wait for what that sets going -- and for the
    /// cleanup the future set going as it ran -- to finish: a stopped build
    /// until buildah has exited, a removal until it has run. Bounded by a
    /// little more than a stopped build's grace, so a wedged removal is left
    /// to run on its own rather than waited for.
    ///
    /// `Ok` once all of it is proven done; otherwise why not, one reason per
    /// piece that failed or was still running when the wait ended, for a caller
    /// that must not say the work stopped when it is not known to have.
    pub async fn abandon(self) -> Result<(), Vec<String>> {
        let settled = self.0.owed().settled(ABANDON_WAIT).await;
        if let Err(why) = &settled {
            tracing::debug!(
                target: "outrig::supervise",
                why = why.join("; "),
                "abandoned work did not prove it finished"
            );
        }
        settled
    }
}

impl<F: Future> Future for Abandonable<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

/// Run `work` on tokio's blocking pool, as `spawn_blocking` does, owed to the
/// owner it is started under until it returns -- which, once this future is
/// dropped, makes it cleanup. `work` is passed a check that answers whether
/// this future is gone, for work that should stop early once nothing awaits
/// its result.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce(&dyn Fn() -> bool) -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let owed = Debt::new();
    let awaited = Arc::new(());
    let watched = Arc::downgrade(&awaited);
    tokio::task::spawn_blocking(move || {
        let result = work(&|| watched.strong_count() == 0);
        drop(owed);
        result
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `abandon` returns is whether the cleanup its drop set going is
    /// proven done, so a caller can tell a stopped start from one that is not
    /// known to be.
    #[tokio::test]
    async fn abandon_says_whether_the_cleanup_was_proven() {
        struct Fails;
        impl Drop for Fails {
            fn drop(&mut self) {
                Debt::new().fail("the removal failed".to_string());
            }
        }

        let mut clean = Abandonable::new(std::future::pending::<()>());
        let _ = tokio::time::timeout(Duration::from_millis(10), &mut clean).await;
        assert_eq!(clean.abandon().await, Ok(()));

        let mut failing = Abandonable::new(async {
            let _held = Fails;
            std::future::pending::<()>().await
        });
        let _ = tokio::time::timeout(Duration::from_millis(10), &mut failing).await;
        assert_eq!(
            failing.abandon().await,
            Err(vec!["the removal failed".to_string()])
        );
    }

    /// A removal that finds its target was never there is done, not failed
    /// (#644): a build cancelled before it creates its tag owes `rmi` of a
    /// tag nothing made. Without the sentinel the same exit is a failure.
    #[tokio::test]
    async fn a_removal_that_finds_nothing_to_remove_is_proven_done() {
        async fn cancelled(cmd: Cmd) -> Result<(), Vec<String>> {
            let mut start = Abandonable::new(async {
                let _owed = CleanupGuard::arm(cmd, Reissue::Once);
                std::future::pending::<()>().await
            });
            let _ = tokio::time::timeout(Duration::from_millis(10), &mut start).await;
            start.abandon().await
        }
        let gone = || {
            Cmd::new("sh")
                .arg("-c")
                .arg("echo 'image not known' >&2; exit 125")
        };
        assert_eq!(
            cancelled(gone().absent_is_done("image not known")).await,
            Ok(())
        );
        assert!(cancelled(gone()).await.is_err());
        assert!(
            cancelled(
                Cmd::new("sh")
                    .arg("-c")
                    .arg("echo busy >&2; exit 125")
                    .absent_is_done("image not known")
            )
            .await
            .is_err()
        );
    }

    /// Wait for `path` to exist, or fail. The cleanups here are real
    /// processes, so what a test waits on is a side effect on disk.
    fn wait_for(path: &std::path::Path, within: Duration, what: &str) {
        let deadline = Instant::now() + within;
        while !path.exists() {
            assert!(Instant::now() < deadline, "{what} within {within:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The obligation a [`hand_back`] thread is handed, with a wedge deadline
    /// short enough to watch pass. `program` is what the caller would have
    /// passed for logging.
    fn handed(cmd: Cmd, then: Vec<Cmd>, reissue: Reissue, patience: Duration) -> Wait {
        let child = spawn_cleanup(&cmd).expect("the head starts");
        let mut waiting = Wait::running(cmd, child, reissue, then.into());
        waiting.patience = patience;
        waiting
    }

    /// The fallback carries the whole obligation, not just "wait, then go".
    /// A head that will not end is killed at its deadline and collected, and
    /// only then does the rest of the chain run -- where an unbounded `wait`
    /// would hold the thread for as long as the head held out, which for a
    /// wedged engine is forever.
    #[test]
    fn the_fallback_kills_a_wedged_head_before_running_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let after = dir.path().join("after");

        hand_back(
            handed(
                // Directly rather than through a shell: a kill reaches the
                // process this owns, and a shell's child is not it. Thirty
                // seconds rather than ten minutes: far past both the deadline
                // below and the wait below that, so an implementation that
                // merely waits it out still fails here -- but not so far that
                // the failing run leaves a process behind for the rest of the
                // afternoon.
                Cmd::new("/bin/sleep").arg("30"),
                vec![
                    Cmd::new("/bin/sh")
                        .arg("-c")
                        .arg(format!(": > {}", after.display())),
                ],
                Reissue::Safe,
                Duration::from_millis(100),
            ),
            "sleep",
        );

        wait_for(&after, Duration::from_secs(10), "the rest of the chain");
    }

    /// A head that cannot be collected does not start what was queued behind
    /// it. Nothing will ever prove it ended -- `try_wait` is the only thing
    /// that could -- and the restore is what would run beside it.
    #[test]
    fn the_fallback_abandons_a_chain_whose_head_cannot_be_collected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let after = dir.path().join("after");

        let cmd = Cmd::new("/bin/sh").arg("-c").arg("exit 0");
        let child = spawn_cleanup(&cmd).expect("the head starts");
        // Reaped out from under the `Child`, which is what makes every later
        // `try_wait` fail with `ECHILD`. A real one comes from a `SIGCHLD`
        // handler or a `wait` elsewhere in the process.
        nix::sys::wait::waitpid(
            nix::unistd::Pid::from_raw(child.id() as i32),
            Some(nix::sys::wait::WaitPidFlag::empty()),
        )
        .expect("the head is reapable");
        let waiting = Wait::running(
            cmd,
            child,
            Reissue::Safe,
            vec![
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!(": > {}", after.display())),
            ]
            .into(),
        );

        hand_back(waiting, "sh");

        // Long enough that a tail which was going to run would have: the
        // thread polls at `REAP_POLL` and the command is a `:`.
        std::thread::sleep(REAP_POLL * 8);
        assert!(
            !after.exists(),
            "the rest of a chain must not run beside a head nothing can prove ended"
        );
    }

    /// The fallback retries a replayable head that failed, where waiting it
    /// out and moving on would spend its whole retry budget on nothing. The
    /// tail still runs, because a chain is a sequence and not a condition.
    #[test]
    fn the_fallback_retries_a_head_that_failed_and_still_runs_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tried = dir.path().join("tried");
        let after = dir.path().join("after");

        hand_back(
            handed(
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!("echo x >> {}; exit 1", tried.display())),
                vec![
                    Cmd::new("/bin/sh")
                        .arg("-c")
                        .arg(format!(": > {}", after.display())),
                ],
                Reissue::Safe,
                WEDGED_CLEANUP,
            ),
            "sh",
        );

        wait_for(&after, Duration::from_secs(10), "the rest of the chain");
        let attempts = std::fs::read_to_string(&tried)
            .map(|t| t.lines().count())
            .unwrap_or(0);
        assert_eq!(
            attempts,
            CLEANUP_RETRIES as usize + 1,
            "a replayable head keeps its retries on this path too"
        );
    }

    /// A cleanup that exits non-zero has not discharged its obligation, so it
    /// is tried again. Nothing else is coming for the resource -- the guard
    /// that owed the removal is already gone -- which is why a transient
    /// engine failure must not be the end of it.
    ///
    /// The script fails once and succeeds after, so the success marker can
    /// only appear if a *second* attempt ran.
    #[test]
    fn a_cleanup_that_fails_once_is_retried() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tried = dir.path().join("tried");
        let ran = dir.path().join("ran");

        detach_cleanup(
            Cmd::new("/bin/sh").arg("-c").arg(format!(
                "if [ -e {tried} ]; then touch {ran}; else touch {tried}; exit 1; fi",
                tried = tried.display(),
                ran = ran.display()
            )),
            Reissue::Safe,
        );

        wait_for(
            &tried,
            Duration::from_secs(5),
            "the first attempt never ran",
        );
        wait_for(
            &ran,
            Duration::from_secs(5),
            "the failure was never retried",
        );
    }

    /// The wedge classification turns on the exit status and on a kill this
    /// module actually delivered, not on one merely having been attempted.
    ///
    /// Unit-tested rather than raced for: the misfiling needs a cleanup to exit
    /// in the microseconds between `try_wait` and `kill`, at the far end of a
    /// 60-second deadline, which is not a thing a test can arrange. What can be
    /// pinned is the rule that decides it.
    #[test]
    fn a_kill_that_lost_the_race_does_not_count_as_ours() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        // Killed by SIGKILL with our kill delivered: ours.
        assert!(ended_by_our_kill(Kill::Sent, &ExitStatus::from_raw(9)));
        // Exited 1 with our kill delivered: the command reached its own ending
        // first, so this is a failure with a retry coming, not a termination
        // this module caused.
        assert!(!ended_by_our_kill(
            Kill::Sent,
            &ExitStatus::from_raw(1 << 8)
        ));
        // No kill attempted: never ours, however it ended.
        assert!(!ended_by_our_kill(Kill::Untried, &ExitStatus::from_raw(9)));
        assert!(!ended_by_our_kill(
            Kill::Untried,
            &ExitStatus::from_raw(1 << 8)
        ));
        // A kill that was refused reached nothing, so the signal that ended
        // this attempt came from somewhere else and the retry stands.
        assert!(!ended_by_our_kill(Kill::Failed, &ExitStatus::from_raw(9)));
        // Delivered a SIGKILL, collected something else. These cleanups sit in
        // outrig's own process group, so a Ctrl-C or an operator's SIGTERM
        // reaches them and can win the race -- and then the engine-side outcome
        // is unknown rather than known-abandoned, which is what the retry is
        // for. `kill` returning `Ok` only queued a signal; it did not say which
        // one arrived first.
        assert!(!ended_by_our_kill(
            Kill::Sent,
            &ExitStatus::from_raw(nix::sys::signal::Signal::SIGTERM as i32)
        ));
        assert!(!ended_by_our_kill(
            Kill::Sent,
            &ExitStatus::from_raw(nix::sys::signal::Signal::SIGINT as i32)
        ));
    }

    /// A retry is a new attempt and begins with nothing having been done to it.
    ///
    /// Carrying the kill record across attempts left the second one with no
    /// wedge deadline -- the deadline only fires while nothing has been tried
    /// yet -- and filed whatever signal ended it as this module's doing, which
    /// is terminal for the obligation.
    /// The reaper is created once per process and its channel is unbounded, so
    /// the only way an obligation comes back is a process out of threads. That
    /// is exactly when cleanups arrive in bulk, and dropping the rest of a
    /// chain there means the delete-then-restore pair loses its restore: a
    /// live container left pointing at a DNS listener that has stopped, with
    /// nothing coming to put it back.
    #[test]
    fn an_obligation_the_reaper_will_not_take_still_runs_its_chain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let queued = dir.path().join("queued");

        // A `Wait` whose first command is already running and whose chain
        // still has work in it, handed back as the reaper would hand it back.
        let running = spawn_cleanup(&Cmd::new("/bin/sh").arg("-c").arg("exit 0"))
            .expect("spawn the first command");
        let unqueued = Wait::running(
            Cmd::new("/bin/sh").arg("-c").arg("exit 0"),
            running,
            Reissue::Safe,
            std::collections::VecDeque::from(vec![
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!(": > {}", queued.display())),
            ]),
        );

        hand_back(unqueued, "sh");

        wait_for(
            &queued,
            Duration::from_secs(10),
            "the rest of the chain to run anyway",
        );
    }

    /// The fallback must not race the head it was handed. Its tail can only
    /// start once the command already running has ended, or the restore lands
    /// while the redirect is still in place.
    #[test]
    fn an_orphaned_tail_waits_for_the_head_it_was_handed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let head = dir.path().join("head");
        let tail = dir.path().join("tail");

        let running = spawn_cleanup(
            &Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("sleep 0.4; : > {}", head.display())),
        )
        .expect("spawn the head");
        let unqueued = Wait::running(
            Cmd::new("/bin/sh").arg("-c").arg("exit 0"),
            running,
            Reissue::Safe,
            std::collections::VecDeque::from(vec![
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!(": > {}", tail.display())),
            ]),
        );

        hand_back(unqueued, "sh");

        wait_for(&tail, Duration::from_secs(10), "the tail to run");
        assert!(head.exists(), "the head must have finished first");
        let head_at = head.metadata().expect("head").modified().expect("mtime");
        let tail_at = tail.metadata().expect("tail").modified().expect("mtime");
        assert!(
            head_at <= tail_at,
            "the tail started before the head it was handed had ended"
        );
    }

    /// The fallback keeps the order too. Launching the remainder side by side
    /// is the failure the chain exists to prevent, and the path that loses the
    /// reaper is not a path that gets to lose the ordering with it.
    #[test]
    fn an_orphaned_chain_still_runs_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first");
        let second = dir.path().join("second");

        spawn_orphaned_chain(std::collections::VecDeque::from(vec![
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("sleep 0.4; : > {}", first.display())),
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!(": > {}", second.display())),
        ]));

        wait_for(&second, Duration::from_secs(10), "the orphaned chain");
        let first_at = first.metadata().expect("first").modified().expect("mtime");
        let second_at = second
            .metadata()
            .expect("second")
            .modified()
            .expect("mtime");
        assert!(
            first_at <= second_at,
            "the fallback started the second command before the first had ended"
        );
    }

    /// Argv travels as positional parameters, so a command carrying arbitrary
    /// bytes is never interpolated into a script.
    #[test]
    fn an_ordered_shell_passes_argv_rather_than_quoting_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("out");
        let nasty = "a'b\"c $(touch pwned) `id` \\ %s\n";

        spawn_orphaned_chain(std::collections::VecDeque::from(vec![
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("printf '%s' \"$1\" > {}", out.display()))
                .arg("_")
                .arg(nasty),
        ]));

        wait_for(&out, Duration::from_secs(10), "the orphaned command");
        // The file may still be being written when it first appears.
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(&out).unwrap_or_default() != nasty {
            assert!(Instant::now() < deadline, "bytes did not survive the shell");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!dir.path().join("pwned").exists(), "argv is data");
    }

    #[test]
    fn a_retrying_shell_preserves_argv_and_treats_the_sentinel_literally() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("out");
        let mut nasty = b"a'b\"c $(touch pwned) `id` \\ %s\n".to_vec();
        nasty.push(0xff);
        let sentinel = "absent [literal] $(exit 1)";
        let cmd = Cmd::new("/bin/sh")
            .arg("-c")
            .arg("printf '%s' \"$1\" >> \"$2\"; printf '%s' \"$3\" >&2; exit 125")
            .arg("_")
            .arg(std::ffi::OsString::from_vec(nasty.clone()))
            .arg(&out)
            .arg(sentinel);
        let mut child = spawn_cleanup(&retrying_shell(vec![(cmd, Reissue::Safe, sentinel)]))
            .expect("shell starts");
        assert!(child.wait().expect("shell ends").success());
        assert_eq!(std::fs::read(out).expect("argv bytes"), nasty);
    }

    #[test]
    fn a_retrying_shell_does_not_reissue_a_reusable_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("log");
        let cmd = Cmd::new("/bin/sh")
            .arg("-c")
            .arg("echo once >> \"$1\"; exit 125")
            .arg("_")
            .arg(&log);
        let mut child = spawn_cleanup(&retrying_shell(vec![(cmd, Reissue::Once, "not known")]))
            .expect("shell starts");
        assert!(!child.wait().expect("shell ends").success());
        assert_eq!(std::fs::read_to_string(log).expect("log"), "once\n");
    }

    /// A chain runs in order, and the second command does not start until the
    /// first has ended. Two `detach_cleanup` calls would spawn two children
    /// and race; where the second undoes something the first must remove
    /// first, that race is the bug.
    #[test]
    fn a_chain_runs_its_commands_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first");
        let second = dir.path().join("second");

        detach_cleanup_chain(
            vec![
                // Slow on purpose: if the second is not waiting for this, it
                // lands first and the order is observable in the timestamps.
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!("sleep 0.4; : > {}", first.display())),
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!(": > {}", second.display())),
            ],
            Reissue::Safe,
        );

        wait_for(&second, Duration::from_secs(10), "the chain to finish");
        assert!(first.exists(), "the first command must have run");
        let first_at = first.metadata().expect("first").modified().expect("mtime");
        let second_at = second
            .metadata()
            .expect("second")
            .modified()
            .expect("mtime");
        assert!(
            first_at <= second_at,
            "the second command started before the first had ended"
        );
    }

    /// A command that fails does not cancel the rest of its chain: the
    /// ordering is a sequence, not a condition.
    #[test]
    fn a_chain_continues_past_a_command_that_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let after = dir.path().join("after");

        detach_cleanup_chain(
            vec![
                Cmd::new("/bin/sh").arg("-c").arg("exit 1"),
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!(": > {}", after.display())),
            ],
            Reissue::Once,
        );

        wait_for(&after, Duration::from_secs(10), "the rest of the chain");
    }

    #[test]
    fn a_retry_starts_a_fresh_attempt() {
        let mut owed = Wait {
            cmd: Cmd::new("/bin/sh").arg("-c").arg("exit 0"),
            child: None,
            progress: None,
            since: Instant::now(),
            patience: WEDGED_CLEANUP,
            // As if the attempt before this one had been killed for wedging.
            kill: Kill::Sent,
            reissue: Reissue::Safe,
            then: std::collections::VecDeque::new(),
            retries_left: 1,
            retry_at: None,
            owed: Debt::new(),
        };

        assert!(owed.start_retry(), "a retry with budget left is still owed");
        assert_eq!(owed.kill, Kill::Untried);

        // Reaped here, since nothing handed this one to the reaper.
        owed.child
            .take()
            .expect("the retry started")
            .wait()
            .expect("the retry is reapable");
    }

    /// A cleanup that was *signalled* is retried too, when its selector is
    /// replayable.
    ///
    /// An exit code says the command ran and failed; a signal says nothing at
    /// all about whether the resource went away -- an OOM kill or an
    /// operator's SIGKILL leaves the engine in an unknown state, which is
    /// precisely what a replayable removal is for. The wedged case is the
    /// exception, and it is the one this module caused itself.
    ///
    /// The first attempt parks so the test can kill it; only a second attempt
    /// can leave the marker.
    #[test]
    fn a_signalled_cleanup_is_retried() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tried = dir.path().join("tried");
        let ran = dir.path().join("ran");

        detach_cleanup(
            Cmd::new("/bin/sh").arg("-c").arg(format!(
                "if [ -e {ran}.attempted ]; then touch {ran}; else touch {ran}.attempted; \
                 echo $$ >> {tried}; exec sleep 3600; fi",
                ran = ran.display(),
                tried = tried.display()
            )),
            Reissue::Safe,
        );

        let pid = published_pid(&tried, "the first attempt");
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );

        wait_for(
            &ran,
            Duration::from_secs(5),
            "a signalled cleanup was never retried",
        );
    }

    /// A head that ends on its own is proved gone by collecting it, and the
    /// status collected is its own -- not a kill this delivered. Nothing is
    /// signalled when nothing needed to be.
    #[test]
    fn a_head_that_ends_on_its_own_is_proved_gone_without_a_kill() {
        let mut head = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .spawn()
            .expect("spawn head");

        // Patience far longer than the command needs, so reaching the kill at
        // all would be the failure.
        assert!(
            proved_gone(&mut head, &Cmd::new("/bin/true"), Duration::from_secs(5)),
            "a head that exits has to be proved gone"
        );
        let status = head
            .try_wait()
            .expect("collected")
            .expect("and the status kept");
        assert_eq!(
            status.code(),
            Some(7),
            "it ended on its own, so its own status is what was collected: {status:?}"
        );
    }

    /// A head that will not end is killed and *collected* before the rest of
    /// its chain may start. Returning true off the kill alone would let the
    /// tail run beside a head still winding down, which is the overlap the
    /// chain exists to prevent.
    #[test]
    fn a_wedged_head_is_proved_gone_only_once_it_has_been_reaped() {
        // `sleep` directly rather than through a shell: killing a shell
        // reaches the shell, and its own child would outlive this test by ten
        // minutes holding the harness's pipe open.
        let mut head = std::process::Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .expect("spawn head");

        let proved = proved_gone(
            &mut head,
            &Cmd::new("/bin/sleep"),
            Duration::from_millis(100),
        );
        let status = head.try_wait().expect("collected");
        // Observed, then cleaned up, then asserted. An implementation that
        // answered without killing would otherwise leave a ten-minute process
        // holding the test harness's pipes open, and a suite that hangs on a
        // broken mechanism reports nothing about it.
        let _ = head.kill();
        let _ = head.wait();

        assert!(
            proved,
            "a wedged head has to be killed and collected, not abandoned"
        );
        let status = status.expect("proved gone means reaped, so the status is kept");
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(9),
            "and this one was reaped off a kill: {status:?}"
        );
    }

    /// The retries are finite. A removal that can never succeed -- a name that
    /// is already gone on an engine that calls that an error -- must not spend
    /// processes forever, so the obligation is abandoned once the answer stops
    /// changing.
    #[test]
    fn a_cleanup_that_always_fails_stops_after_its_retries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("attempts");

        detach_cleanup(
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("echo x >> {}; exit 1", log.display())),
            Reissue::Safe,
        );

        let attempts = |log: &std::path::Path| {
            std::fs::read_to_string(log)
                .map(|t| t.lines().count())
                .unwrap_or(0)
        };
        let want = CLEANUP_RETRIES as usize + 1;

        // Every backoff, plus room for a loaded machine to run the shells.
        let deadline = Instant::now() + Duration::from_secs(10);
        while attempts(&log) < want {
            assert!(
                Instant::now() < deadline,
                "only {} of {want} attempts ran",
                attempts(&log)
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Past the backoff a fourth attempt would have used, so "no more" is
        // observed rather than assumed from the loop exiting.
        std::thread::sleep(RETRY_BACKOFF * 4 + Duration::from_millis(200));
        assert_eq!(
            attempts(&log),
            want,
            "the obligation should be abandoned after {want} attempts"
        );
    }

    /// The cleanup runs, and its own child is reaped rather than left a
    /// zombie -- the defect that distinguishes this from a bare detached
    /// spawn. Proven by side effect: the marker file only appears if the
    /// process ran, and the reaper thread only exits once `wait` returned.
    #[test]
    fn detached_cleanup_runs_and_is_reaped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");

        detach_cleanup(
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("touch {}", marker.display())),
            Reissue::Safe,
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(marker.exists(), "detached cleanup command did not run");
    }

    /// An armed guard that is never released discharges its obligation.
    #[test]
    fn an_unreleased_guard_runs_its_cleanup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("swept");

        drop(CleanupGuard::arm(
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("touch {}", marker.display())),
            Reissue::Safe,
        ));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(marker.exists(), "a dropped guard did not run its cleanup");
    }

    /// A released guard does not. Without this the guard could be a no-op in
    /// the other direction and the test above would still pass.
    #[test]
    fn a_released_guard_runs_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("swept");

        CleanupGuard::arm(
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("touch {}", marker.display())),
            Reissue::Safe,
        )
        .release();

        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!marker.exists(), "a released guard still ran its cleanup");
    }

    /// Guards detached together run in the order given, and none of them
    /// discharges on its own afterward.
    #[test]
    fn detached_guards_run_as_one_ordered_chain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first");
        let second = dir.path().join("second");

        CleanupGuard::detach_chain(vec![
            (
                CleanupGuard::arm(
                    Cmd::new("/bin/sh")
                        .arg("-c")
                        .arg(format!("sleep 0.4; : > {}", first.display())),
                    Reissue::Safe,
                ),
                "not known",
            ),
            (
                CleanupGuard::arm(
                    Cmd::new("/bin/sh").arg("-c").arg(format!(
                        "test -e {} && : > {}",
                        first.display(),
                        second.display()
                    )),
                    Reissue::Safe,
                ),
                "not known",
            ),
        ]);

        wait_for(&second, Duration::from_secs(10), "the chain to finish");
        assert!(first.exists(), "the first removal must have run");
    }

    /// A chain whose first removal finds nothing to remove goes on to the next
    /// at once, rather than backing off and retrying the first. The first is
    /// what a working container's `rm` says when canceled before `buildah
    /// from` made it, and the next is the temporary tag's `rmi`, which the CLI
    /// exiting would otherwise strand while the retry waited.
    #[test]
    fn a_chain_goes_on_past_a_first_removal_that_finds_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("log");
        let done = dir.path().join("done");
        let record = |what: &str, status: i32| {
            Cmd::new("/bin/sh").arg("-c").arg(format!(
                "echo container not known >&2; echo {what} >> {}; [ {status} -eq 0 ] && : > {}; exit {status}",
                log.display(),
                done.display()
            ))
        };

        CleanupGuard::detach_chain(vec![
            (
                CleanupGuard::arm(record("rm", 125), Reissue::Safe),
                "container not known",
            ),
            (
                CleanupGuard::arm(record("rmi", 0), Reissue::Safe),
                "image not known",
            ),
        ]);

        wait_for(&done, Duration::from_secs(10), "the chain to finish");
        // Past the backoff a retried head would have waited out.
        std::thread::sleep(RETRY_BACKOFF * 2);
        assert_eq!(
            std::fs::read_to_string(&log).expect("log"),
            "rm\nrmi\n",
            "the first removal must run once, then the second"
        );
    }

    /// Every command has its own budget, even when a predecessor exhausts
    /// its budget. The reaper must not multiply them by replaying the shell.
    #[test]
    fn a_detached_chain_bounds_each_removals_retries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("log");
        let record = |what: &str, reissue| {
            (
                CleanupGuard::arm(
                    Cmd::new("/bin/sh")
                        .arg("-c")
                        .arg(format!("echo {what} >> {}; exit 125", log.display())),
                    reissue,
                ),
                "not known",
            )
        };
        CleanupGuard::detach_chain(vec![
            record("first", Reissue::Safe),
            record("last", Reissue::Safe),
        ]);
        wait_for(&log, Duration::from_secs(10), "the chain to start");
        // Includes both commands' backoffs plus a whole additional reaper
        // schedule, so a mistaken outer replay is observable.
        std::thread::sleep(Duration::from_secs(4));
        assert_eq!(
            std::fs::read_to_string(log).expect("log"),
            "first\nfirst\nfirst\nlast\nlast\nlast\n"
        );
    }

    /// An unstarted shell still has the old transient-spawn budget, but a
    /// successfully spawned shell may never spend that budget on a replay.
    #[test]
    fn a_self_retrying_shell_retries_spawn_failures_but_never_replays() {
        for errno in [nix::libc::EAGAIN, nix::libc::ENOMEM] {
            let dir = tempfile::tempdir().expect("tempdir");
            let log = dir.path().join("log");
            let cmd = Cmd::new("/bin/sh")
                .arg("-c")
                .arg("echo attempt >> \"$1\"; exit 125")
                .arg("_")
                .arg(&log);
            let mut waiting = Wait::pending(
                retrying_shell(vec![(cmd, Reissue::Safe, "not known")]),
                Reissue::SelfRetrying,
                Default::default(),
                &std::io::Error::from_raw_os_error(errno),
            )
            .expect("a transient initial spawn failure is retryable");
            assert_eq!(waiting.retries_left, CLEANUP_RETRIES - 1);
            // The initial delay is already tested elsewhere. Skip it so this
            // exercises the transition from pending to successfully started.
            waiting.retry_at = None;
            assert!(waiting.start_retry());
            assert!(waiting.progress.is_some());
            assert_eq!(
                waiting.retries_left, 0,
                "a running shell cannot be replayed"
            );
            let until = Instant::now() + Duration::from_secs(10);
            while waiting.still_owed() {
                assert!(Instant::now() < until, "shell did not finish");
                std::thread::sleep(REAP_POLL);
            }
            assert_eq!(
                std::fs::read_to_string(log).expect("log"),
                "attempt\nattempt\nattempt\n"
            );
        }
        assert!(
            Wait::pending(
                Cmd::new("/nonexistent/cleanup-shell"),
                Reissue::SelfRetrying,
                Default::default(),
                &std::io::Error::from(std::io::ErrorKind::NotFound),
            )
            .is_none(),
            "a permanent spawn failure is not retried"
        );
    }

    /// Three individually healthy attempts take longer than one watchdog
    /// interval in total. Both the attempts and the later removal must finish.
    #[test]
    fn a_self_retrying_shell_gets_a_fresh_deadline_for_each_attempt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("log");
        let tail = dir.path().join("tail");
        let rm = Cmd::new("/bin/sh")
            .arg("-c")
            .arg("echo attempt >> \"$1\"; sleep 0.4; [ $(wc -l < \"$1\") -eq 3 ]")
            .arg("_")
            .arg(&log);
        let rmi = Cmd::new("/bin/sh")
            .arg("-c")
            .arg(": > \"$1\"")
            .arg("_")
            .arg(&tail);
        let shell = retrying_shell(vec![
            (rm, Reissue::Safe, "container not known"),
            (rmi, Reissue::Safe, "image not known"),
        ]);
        let started = spawn_attempt(&shell, Reissue::SelfRetrying).expect("shell starts");
        let mut waiting = Wait::started(shell, started, Reissue::SelfRetrying, Default::default());
        waiting.patience = Duration::from_millis(800);
        let began = Instant::now();
        while waiting.still_owed() {
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "shell did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            began.elapsed() > waiting.patience,
            "the shared deadline must have passed"
        );
        assert_eq!(waiting.kill, Kill::Untried, "no individual attempt wedged");
        assert!(tail.exists(), "the final tag removal must run");
        assert_eq!(
            std::fs::read_to_string(log).expect("log"),
            "attempt\nattempt\nattempt\n"
        );
    }

    /// A chain whose removal wedges is killed whole, and the reaper does it:
    /// the shell and the command it is running both go, where signalling the
    /// shell alone left the command running. The tail is abandoned, as a lone
    /// wedged command is -- it is owed nothing the wedged one would have let go.
    #[test]
    fn a_wedged_chain_is_killed_with_the_command_it_is_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pidfile = dir.path().join("pid");
        let after = dir.path().join("after");

        let shell = retrying_shell(
            vec![
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!("echo $$ > {}; exec sleep 30", pidfile.display())),
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!(": > {}", after.display())),
            ]
            .into_iter()
            .map(|cmd| (cmd, Reissue::Safe, "not known"))
            .collect(),
        );
        let (child, progress) =
            spawn_attempt(&shell, Reissue::SelfRetrying).expect("the shell starts");
        let shell_pid = child.id() as i32;
        let wedged = published_pid(&pidfile, "the wedged removal");

        let mut waiting = Wait::started(
            shell,
            (child, progress),
            Reissue::SelfRetrying,
            Default::default(),
        );
        waiting.patience = Duration::from_millis(100);
        // Driven by hand rather than through the reaper thread, so the test
        // reads the outcome off the same call that made it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while waiting.still_owed() {
            assert!(
                Instant::now() < deadline,
                "the wedged chain was never ended"
            );
            std::thread::sleep(REAP_POLL);
        }

        // Gone, or a zombie that init has yet to collect: the sandbox's pid 1
        // does not reap.
        let dead = |pid: i32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z "))
                || !std::path::Path::new(&format!("/proc/{pid}")).exists()
        };
        let until = Instant::now() + Duration::from_secs(10);
        while !(dead(wedged) && dead(shell_pid)) {
            assert!(Instant::now() < until, "the chain's processes still run");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!after.exists(), "the tail of a wedged chain is abandoned");
    }

    /// Kills the blocked cleanups however the test ends, so a failed assertion
    /// cannot leave processes behind for the next run to trip over.
    struct Blockers {
        pids: Vec<i32>,
        /// The marker files, so teardown can kill a generation this test never
        /// learned the pid of. Belt to `pids`' braces: a retry should not
        /// happen at all, and if one ever does it must not outlive the run.
        markers: Vec<std::path::PathBuf>,
        /// Pids confirmed to have left the process table. The number is the
        /// kernel's to reuse from that moment, so a retired pid is never
        /// signalled again -- including out of `markers`, which still record
        /// it.
        retired: Vec<i32>,
    }

    impl Blockers {
        fn kill_all(&self) {
            let recorded = self.markers.iter().flat_map(|m| generations(m));
            for pid in self.pids.iter().copied().chain(recorded) {
                if self.retired.contains(&pid) {
                    continue;
                }
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }

        /// Confirm every recorded pid has left the process table, retiring
        /// each one the moment it has.
        ///
        /// Retired one at a time rather than in a batch at the end: a pid is
        /// stale from the instant it is confirmed gone, and the test asserts
        /// -- and so can panic into `Drop` -- after that point. A pid this has
        /// not reached yet is still live and stays armed, including when the
        /// assertion in here is the one that fails.
        fn confirm_all_gone(&mut self) {
            for pid in self.pids.clone() {
                wait_until_gone(pid, "a released cleanup");
                self.retired.push(pid);
            }
        }
    }

    impl Drop for Blockers {
        fn drop(&mut self) {
            self.kill_all();
        }
    }

    fn wait_until_gone(pid: i32, what: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "{what} (pid {pid}) was still in the process table"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn published_pid(marker: &std::path::Path, what: &str) -> i32 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Ok(text) = std::fs::read_to_string(marker)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                return pid;
            }
            assert!(std::time::Instant::now() < deadline, "{what} never started");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Spawn a cleanup that blocks until killed, and return its pid. `exec` so
    /// the pid is the sleeper itself, and a bare sleep rather than a poll loop
    /// so that dozens of these cost dozens of idle processes rather than a
    /// fork storm.
    fn blocked_cleanup(marker: &std::path::Path) -> i32 {
        // `Once`, because this test ends its blockers by killing them, and a
        // kill is a case the supervisor replays for a `Safe` selector -- the
        // resource might still be there. Replaying here would only respawn a
        // sleeper the test never learns the pid of, which is how an earlier
        // cut of the retry leaked 72 processes per run. What the blockers are
        // for is the reaper's scheduling; `a_signalled_cleanup_is_retried`
        // covers the policy.
        //
        // The marker appends rather than overwrites, so it records every
        // generation this obligation started and not just the last -- which is
        // what makes the assertion at the end of the test able to see a
        // regression rather than infer one.
        detach_cleanup(
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("echo $$ >> {}; exec sleep 3600", marker.display())),
            Reissue::Once,
        );
        published_pid(marker, "a blocked cleanup")
    }

    /// Every pid a marker file records, in the order they were started.
    fn generations(marker: &std::path::Path) -> Vec<i32> {
        std::fs::read_to_string(marker)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    }

    /// Cleanups that have not finished delay nothing else, and every finished
    /// one is reaped rather than left a zombie, with a held population well
    /// past `REAP_BATCH`.
    ///
    /// This is the property that a thread per cleanup, or a queue of blocking
    /// waits, would each fail differently: the first by spending a thread on
    /// every entry, the second by holding the fast cleanups behind the ones
    /// that never return.
    ///
    /// It does **not** cover the admission budget. Each blocker is awaited
    /// before the next is spawned, so the reaper gets to admit and scan in
    /// between and no queued burst ever forms -- the one-arrival-per-scan bug
    /// passes this happily. `admission_is_budgeted_by_arrivals_not_by_backlog`
    /// is what pins that, against a channel rather than a scheduler.
    ///
    /// `kill(pid, 0)` succeeds for a zombie, so its failure is the reap and not
    /// merely the exit.
    #[test]
    fn blocked_cleanups_do_not_delay_the_others() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Queued first, so a reaper that waits in order is stuck behind them.
        let markers: Vec<std::path::PathBuf> = (0..super::REAP_BATCH + 8)
            .map(|i| dir.path().join(format!("blocked.{i}")))
            .collect();
        let mut blockers = Blockers {
            pids: markers.iter().map(|m| blocked_cleanup(m)).collect(),
            markers: markers.clone(),
            retired: Vec::new(),
        };

        for i in 0..12 {
            let marker = dir.path().join(format!("fast.{i}"));
            detach_cleanup(
                Cmd::new("/bin/sh")
                    .arg("-c")
                    .arg(format!("echo $$ > {}", marker.display())),
                Reissue::Safe,
            );
        }

        let fast: Vec<i32> = (0..12)
            .map(|i| published_pid(&dir.path().join(format!("fast.{i}")), "a fast cleanup"))
            .collect();
        for pid in fast {
            wait_until_gone(pid, "a fast cleanup");
        }
        assert!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(blockers.pids[0]), None).is_ok(),
            "the blocked cleanups should still be blocked"
        );

        // And the reaper collects them too, once they end.
        blockers.kill_all();
        blockers.confirm_all_gone();

        // A one-shot cleanup is issued once however it ends, so nothing here
        // may have been started twice. Checked after the reap, once a retry
        // would have had its backoff and then some.
        std::thread::sleep(RETRY_BACKOFF * 2);
        for marker in &markers {
            assert_eq!(
                generations(marker).len(),
                1,
                "a one-shot cleanup was re-issued, which leaks a process the \
                 test never learns the pid of: {marker:?}"
            );
        }
    }

    /// A pass admits up to `REAP_BATCH` *arrivals*, whatever it is already
    /// holding.
    ///
    /// Driven through `admit_pass` -- the whole pass the reaper runs, opening
    /// receive and budget included -- against a plain channel, so there is no
    /// scheduler in it: the backlog is constructed rather than raced for. The
    /// pre-filled `held` is what the earlier budget counted, and against it
    /// that version admitted nothing at all -- so every queued arrival went
    /// back to costing a full scan, which is the quadratic the batch exists to
    /// prevent, in the backlog it exists for.
    #[test]
    fn admission_is_budgeted_by_arrivals_not_by_backlog() {
        let (tx, rx) = channel::<u32>();
        let queued = REAP_BATCH * 2;
        for i in 0..queued {
            tx.send(i as u32).expect("the receiver is alive");
        }

        // Already holding a full budget's worth of unfinished cleanups.
        let mut held: Vec<u32> = (0..REAP_BATCH as u32).collect();
        assert!(admit_pass(&rx, &mut held), "arrivals are still coming");

        assert_eq!(
            held.len(),
            REAP_BATCH * 2,
            "a full backlog must not stop the pass from admitting"
        );
        assert_eq!(
            rx.try_iter().count(),
            queued - REAP_BATCH,
            "the pass must stop at its budget rather than draining the queue"
        );
    }

    /// The receive that opens the pass spends budget too, so a pass never takes
    /// more than `REAP_BATCH` in total.
    #[test]
    fn the_opening_receive_counts_against_the_budget() {
        let (tx, rx) = channel::<u32>();
        let queued = REAP_BATCH + 1;
        for i in 0..queued {
            tx.send(i as u32).expect("the receiver is alive");
        }

        // Holding nothing, so the pass opens on the blocking receive -- which
        // returns at once here, the queue being full already.
        let mut held = Vec::new();
        assert!(admit_pass(&rx, &mut held), "arrivals are still coming");

        assert_eq!(held.len(), REAP_BATCH, "the opening receive is an arrival");
        assert_eq!(rx.try_iter().count(), queued - REAP_BATCH);
    }

    /// A closed channel ends the loop only when nothing is being held: the
    /// reaps of children already in hand are still owed, and finishing them
    /// needs no further arrival.
    #[test]
    fn a_disconnect_ends_the_pass_only_with_nothing_in_hand() {
        let (tx, rx) = channel::<u32>();
        drop(tx);

        let mut held = vec![1, 2, 3];
        assert!(
            admit_pass(&rx, &mut held),
            "children still in hand are still owed their reaps"
        );
        assert!(
            !admit_pass(&rx, &mut Vec::new()),
            "nothing can arrive and nothing is owed"
        );
    }

    /// A missing cleanup binary is not a panic. `Drop` is the caller, and a
    /// panic there during an unwind aborts the process.
    #[test]
    fn missing_cleanup_binary_does_not_panic() {
        detach_cleanup(Cmd::new("/nonexistent/outrig-cleanup-probe"), Reissue::Safe);
    }

    /// An owner that drops a future waits for the cleanup that drop started
    /// -- a removal, and a supervised process group until it is proven empty
    /// -- and not for cleanup started outside it, here one that does not end
    /// until the test says so.
    #[tokio::test]
    async fn an_owner_waits_for_the_cleanup_its_drop_started_and_no_other() {
        use std::os::unix::process::CommandExt;

        use crate::python::supervisor::{Supervision, spawn_supervised, supervise};

        let dir = tempfile::tempdir().expect("tempdir");
        let removed = dir.path().join("removed");
        let release = dir.path().join("release");
        drop(CleanupGuard::arm(
            Cmd::new("/bin/sh").arg("-c").arg(format!(
                "until [ -e {} ]; do sleep 0.05; done",
                release.display()
            )),
            Reissue::Once,
        ));
        let removal = CleanupGuard::arm(
            Cmd::new("/bin/sh")
                .arg("-c")
                .arg(format!("sleep 1; : > {}", removed.display())),
            Reissue::Safe,
        );
        let mut cmd = tokio::process::Command::new("/bin/sleep");
        cmd.arg("30");
        supervise(&mut cmd, Supervision::default());
        let child = spawn_supervised(cmd).await.expect("a supervised child");
        // A member of the group whose parent is this test: once killed, it
        // stays in the group until the test reaps it.
        let mut member = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(child.pid().as_raw())
            .spawn()
            .expect("a member of the group");

        let owed = Tracked::new(async move {
            let _held = (removal, child);
            std::future::pending::<()>().await;
        })
        .owed();

        let early = owed.settled(Duration::from_millis(500)).await;
        member.wait().expect("reap the member");
        let settled = owed.settled(Duration::from_secs(10)).await;
        std::fs::write(&release, b"").expect("end the other cleanup");
        assert_eq!(early, Err(vec!["2 still running after 500ms".to_string()]));
        assert_eq!(settled, Ok(()));
        assert!(removed.exists(), "the wait ended before the removal");
    }

    /// Cleanup a future's own failure path started while it ran is owed too,
    /// and the wait says why what it waited for is not proven done: a removal
    /// that failed with no attempts left, and one still running at the timeout.
    #[tokio::test]
    async fn a_failed_futures_cleanup_is_owed_and_its_failures_reported() {
        let mut future = Tracked::new(async {
            drop(CleanupGuard::arm(
                Cmd::new("/bin/sh").arg("-c").arg("exit 1"),
                Reissue::Once,
            ));
            drop(CleanupGuard::arm(
                Cmd::new("/bin/sleep").arg("5"),
                Reissue::Once,
            ));
            Err::<(), _>("the launch failed")
        });
        assert!((&mut future).await.is_err());
        let owed = future.owed();

        let why = owed.settled(Duration::from_secs(1)).await;
        assert_eq!(
            why.expect_err("nothing here is proven done"),
            [
                "cleanup `/bin/sh` failed with no attempts left",
                "1 still running after 1s"
            ]
        );
    }

    /// Blocking work whose future is dropped is owed until it returns, and
    /// learns that nothing awaits its result.
    #[tokio::test]
    async fn blocking_work_outliving_its_future_is_owed_until_it_returns() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let told = Arc::new(AtomicBool::new(false));
        let (started, running) = tokio::sync::oneshot::channel();
        let mut work = Tracked::new(blocking({
            let told = Arc::clone(&told);
            move |dropped| {
                let _ = started.send(());
                let deadline = Instant::now() + Duration::from_secs(10);
                while !dropped() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                // Long enough that a wait not held for the work ends first.
                std::thread::sleep(Duration::from_millis(200));
                told.store(dropped(), Ordering::SeqCst);
            }
        }));
        tokio::select! {
            _ = &mut work => panic!("the work returned while it was awaited"),
            _ = running => {}
        }
        let owed = work.owed();

        assert_eq!(owed.settled(Duration::from_secs(10)).await, Ok(()));
        assert!(
            told.load(Ordering::SeqCst),
            "the wait ended before the work returned, or the work was never told"
        );
    }
}
