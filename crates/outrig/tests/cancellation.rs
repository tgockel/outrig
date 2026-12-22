//! Cancellation ownership at the container and image layers, and what a
//! refused image cleanup still owes.
//!
//! Deliberately **not** `e2e`-gated. Podman and buildah are faked with shell
//! scripts, so these run in the ordinary suite -- the same reasoning as
//! `outrig-cli/tests/builtin_default.rs`: a guarantee that only CI's unrunnable
//! row can check is a guarantee nobody checks.
//!
//! What the fakes can prove is that outrig kills the client it spawned and
//! issues the engine-side cleanup it owes. What they cannot prove is that the
//! *engine* then has no container, no working container, and no stray tag;
//! that needs a real podman. `tests/container_cancellation_e2e.rs` and
//! `tests/build_cancellation_e2e.rs` are where it is proved.
//!
//! Process-level ownership (every capture shape, the spawn-to-owner handoff,
//! the cooperative confirmed reap) is covered in `src/process_tests.rs`, which
//! needs no fake at all.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use outrig::MountAccess;
use outrig::container::{
    Container, ContainerCreateOptions, ContainerLaunchSpec, ContainerMount, ExecOptions,
};
use outrig::error::OutrigError;
use outrig::image::ImageTag;

/// Generous ceiling for anything this file polls for. The real figures are
/// milliseconds; this is margin for a loaded runner.
const CEILING: Duration = Duration::from_secs(10);

/// How long a negative waits for a reissued removal that should not come.
///
/// Short, because only the fake is left to wait out: a guard left armed
/// reissues its removal from `Drop`, which runs before the build's future
/// resolves, so by the time a test holds the result that process has been
/// spawned. What remains is the shell starting and publishing.
const SETTLE: Duration = Duration::from_millis(500);

/// A `podman` / `buildah` stand-in that journals every invocation and can be
/// steered per subject.
///
/// The journal is one file per invocation holding the caller's pid and its
/// argv, rather than shared appends to one file: several fakes run at once
/// (the test's own client, plus whatever cleanup outrig detaches), and a
/// per-invocation file cannot interleave with another.
///
/// An invocation becomes *visible* to a test only once acting on it is safe,
/// which is later than when it starts. A test cancels on first sight of an
/// invocation, and for a creating verb the container has to exist -- carrying
/// the attempt label outrig's cleanup filters on -- before that sight, or the
/// kill can beat the fake to recording the label and the label-scoped removal
/// then races the creation it is undoing. So each invocation is staged under a
/// name the test does not look for and renamed into place at its own safe
/// point.
///
/// `run` and `create` record the attempt label they were given, and a removal
/// filtered on a label matches only what carries it -- which is how outrig's
/// cleanup scopes itself to the container it asked for.
///
/// `run`, `create`, `init`, `start`, `build` and `from` sleep instead of
/// returning, so a test can cancel while one is in flight. `build` parks in a
/// shell rather than `exec`ing a sleeper, because it is the one verb outrig
/// asks to stop instead of killing and a trap cannot survive an `exec`: it
/// records the stop as `term.<pid>`, and an `ignore.term.<token>` marker makes
/// it refuse one so a test can reach the escalation. A `fast.<verb>.<token>` marker
/// makes that one verb return immediately when `<token>` appears in its argv,
/// which is how a test reaches the *boundary between* two commands instead of
/// the middle of the first. Scoping the marker to a verb matters: `podman
/// create --name N` and `podman init N` both mention `N`, so an unscoped
/// marker would make the whole sequence fast and the test would prove nothing.
///
/// A `refuse.<verb>.<token>` marker makes the next *n* invocations of that verb
/// fail with nothing done, *n* being the count the marker holds, and an
/// `absent.rmi.<token>` marker makes an `rmi` answer as buildah does for a tag
/// that does not exist. A `lostlayer.<verb>.<token>` marker is the same
/// countdown with buildah's text for a commit whose reused layer went away
/// under it. A `cacheon.<verb>.<token>` marker makes that verb mark its
/// own target cached as it runs, which is another session's build landing on a
/// tag mid-flight. A working container's name carries no token, so for
/// these a `buildah rm` also matches against the `from` that made it. A
/// `slow.<verb>.<token>` marker holds the seconds that verb sleeps before it
/// answers, refusal or not.
///
/// As buildah does, an `rmi` of an image is refused as in use while a `from`
/// made from it has not been removed -- by `rm`, or by a `commit` that took it.
const FAKE: &str = r#"#!/bin/sh
journal="$OUTRIG_FAKE_JOURNAL"
pending=$(mktemp "$journal/pending.XXXXXX")
printf '%s\n%s\n' "$$" "$*" > "$pending"

# Publish this invocation: `inv.` is the prefix the test polls for, and nothing
# may carry it before whatever a cancellation triggered by that sighting is
# entitled to find. rename(2) is atomic, so a published record is a complete
# one. Every exit path below publishes.
#
# Idempotent, because `build` publishes from a different place than every
# other verb and the paths they share must be callable from both.
publish() {
  [ -e "$pending" ] || return 0
  mv "$pending" "$journal/inv.${pending##*/pending.}"
}

# Idle launches inspect the immutable image id and entrypoint before run/create.
# The label read between build and commit must still see an empty label map.
if [ "$1 $2" = "image inspect" ]; then
  publish
  case "$*" in
    *'.Config.Entrypoint'*) printf '{"Id":"%064x","Entrypoint":null}\n' 1 ;;
    *) printf '{}\n' ;;
  esac
  exit 0
fi

# Which container this invocation is about, the per-attempt label it was told
# to stamp on what it creates, and what a removal was scoped to.
subject=
label=
filter=
prev=
for arg in "$@"; do
  case "$prev" in
    --name) subject=$arg ;;
    --label) label=$arg ;;
    --filter) filter=$arg ;;
  esac
  prev=$arg
done
# The last argument, which is what a bare removal names.
target=$prev

# An image tag carries `/` and `:`, which a file name cannot.
flat() { printf '%s' "$1" | tr '/:' '__'; }

# A `cached.<flat tag>` marker simulates another session's build having
# already landed under that tag by the time this one's probe runs --
# `buildah images --quiet <tag>` prints an id instead of the "not known" miss
# every untouched tag gets. Only `commit_image_with_labels`'s pre-commit
# re-probe (issue #393) and `probe_cached` itself read this verb, so no other
# path needs to agree with it.
if [ "$1 $2" = "images --quiet" ]; then
  publish
  if [ -f "$journal/cached.$(flat "$target")" ]; then
    printf '%064x\n' 1
  else
    echo "Error: $target: image not known" 1>&2
    exit 125
  fi
  exit 0
fi

# What a steering marker is matched against: the argv, plus -- for a working
# container, whose name is outrig's own nonce and carries no test's token --
# the argv of the `from` that made it. Read without a fork, since every
# invocation of every verb passes through here.
origin=
if [ "$1" = rm ] && [ -f "$journal/origin.$target" ]; then
  read -r origin < "$journal/origin.$target"
fi
seen=" $* $origin "

# A `cacheon.<verb>.<token>` marker makes that verb mark its target cached as
# it runs: another session's build landing on the tag while this one is still
# working, rather than before it started.
for marker in "$journal"/cacheon."$1".*; do
  [ -e "$marker" ] || continue
  token=${marker##*/cacheon.$1.}
  case "$seen" in
    *"$token"*) : > "$journal/cached.$(flat "$target")" ;;
  esac
done

# A `slow.<verb>.<token>` marker holds the seconds this verb takes to answer.
for marker in "$journal"/slow."$1".*; do
  [ -e "$marker" ] || continue
  token=${marker##*/slow.$1.}
  case "$seen" in
    *"$token"*) sleep "$(cat "$marker")" ;;
  esac
done

# A `refuse.<verb>.<token>` marker holds a count, and that many invocations
# fail the way a busy engine fails one: exit 125, with nothing created and
# nothing removed. Once the count is spent the verb carries on as usual, which
# is the transient failure a retry is for.
for marker in "$journal"/refuse."$1".*; do
  [ -e "$marker" ] || continue
  token=${marker##*/refuse.$1.}
  case "$seen" in
    *"$token"*)
      left=$(cat "$marker")
      if [ "$left" -gt 0 ]; then
        printf '%s\n' "$((left - 1))" > "$marker"
        echo "Error: $1 $target: database is locked" 1>&2
        publish
        exit 125
      fi
      ;;
  esac
done

# A `lostlayer.<verb>.<token>` marker holds a count, and that many invocations
# fail the way containers/storage fails a commit whose reused layer another
# build removed before the image record naming it was created (#728): exit 125,
# with nothing committed and the working container left where it was, so the
# attempt after it can be the same command again.
for marker in "$journal"/lostlayer."$1".*; do
  [ -e "$marker" ] || continue
  token=${marker##*/lostlayer.$1.}
  case "$seen" in
    *"$token"*)
      left=$(cat "$marker")
      if [ "$left" -gt 0 ]; then
        printf '%s\n' "$((left - 1))" > "$marker"
        printf 'Error: committing container "c" to "%s": copying layers and metadata for container "73c77c04": committing the finished image: creating image "6c522665": layer not known\n' "$target" 1>&2
        publish
        exit 125
      fi
      ;;
  esac
done

# Removals record *what they removed*, so a test can assert on the container
# rather than on the shape of an argv. A label-scoped removal reaches only
# what carries that label; a bare one names its target directly.
case "$1" in
  rm|rmi)
    # An `absent.rmi.<token>` marker: the tag was never created, and the
    # removal says so in buildah's own words -- exit 125 like any other
    # failure, with the storage layer's "not known" the only difference.
    for marker in "$journal"/absent."$1".*; do
      [ -e "$marker" ] || continue
      token=${marker##*/absent.$1.}
      case "$seen" in
        *"$token"*)
          printf 'Error: 1 error occurred:\n\t* %s: image not known\n\n\n' "$target" 1>&2
          publish
          exit 125
          ;;
      esac
    done
    # An image a working container was made from cannot lose its last name.
    if [ "$1" = rmi ]; then
      for made_by in "$journal"/origin.*; do
        [ -e "$made_by" ] || continue
        holder=${made_by##*/origin.}
        read -r made < "$made_by"
        case " $made " in
          *" $target "*)
            [ -e "$journal/removed.$(flat "$holder")" ] && continue
            printf 'Error: 1 error occurred:\n\t* image used by %s: image is in use by a container\n' "$holder" 1>&2
            publish
            exit 125
            ;;
        esac
      done
    fi
    if [ -n "$filter" ]; then
      lbl=${filter#label=}
      if [ -f "$journal/labeled.$lbl" ]; then
        removed=$(cat "$journal/labeled.$lbl")
        : > "$journal/removed.$(flat "$removed")"
      fi
    else
      : > "$journal/removed.$(flat "$target")"
    fi
    publish
    exit 0
    ;;
esac

# `commit --rm` takes the working container it commits.
if [ "$1" = commit ]; then
  case " $* " in
    *" --rm "*) : > "$journal/removed.$(flat "$(printf '%s\n' "$@" | grep '^outrig-label-')")" ;;
  esac
fi

case "$1" in
  run|create|init|start|build|from)
    # A `hold.<verb>.<token>` marker parks the client *before* it creates
    # anything, and says so: a test can then cancel one that is provably alive
    # with nothing behind it. Two causes look identical from outrig's side --
    # the name belongs to somebody else, or podman has simply not got there
    # yet -- and one mechanism serves both, because outrig cannot tell them
    # apart either. Nothing here writes a `labeled.` file, so a removal scoped
    # to the attempt label reaches nothing, which is the point.
    for marker in "$journal"/hold."$1".*; do
      [ -e "$marker" ] || continue
      token=${marker##*/hold.$1.}
      case " $* " in
        *"$token"*)
          : > "$journal/holding.$token"
          publish
          exec sleep 30
          ;;
      esac
    done
    # A `fail.<verb>.<token>` marker is podman's name-collision failure: the
    # name belongs to another container, so nothing is created and no id is
    # recorded. This is the case a name-based cleanup would get wrong.
    for marker in "$journal"/fail."$1".*; do
      [ -e "$marker" ] || continue
      token=${marker##*/fail.$1.}
      case " $* " in
        *"$token"*)
          echo "Error: the container name is already in use" 1>&2
          publish
          exit 125
          ;;
      esac
    done
    # Past here the container exists, carrying the label it was created with.
    # A collision above never gets here, so nothing bearing that label exists.
    # The publish follows the label, never precedes it: that order is what
    # makes a cancellation on first sight of this invocation find a container
    # to remove rather than race its creation.
    if [ -n "$label" ]; then
      printf '%s\n' "$subject" > "$journal/labeled.$label"
    fi
    # A working container answers to the image it was made from; see `seen`.
    # Its name is `outrig-label-<pid>-<nonce>`, so it needs no folding.
    if [ "$1" = from ]; then
      printf '%s\n' "$*" > "$journal/origin.$subject"
    fi
    # `build` publishes later, once its trap is in place -- see the parking
    # block below. A test that cancels on first sight would otherwise be
    # racing the trap's installation, and would measure the window before the
    # client could catch anything rather than what it does when it can.
    [ "$1" = build ] || publish
    # What podman writes for a `create` or a detached `run`: the container's
    # id, 64 hex digits and nothing else. Outrig refuses to build a handle
    # without one -- a handle that cannot name what it made can only name it by
    # a name something else can later have -- so a fake that printed nothing
    # would be modelling an engine outrig declines to work with. From the pid,
    # so two containers never share one.
    case "$1" in
      run|create) printf '%064x\n' "$$" ;;
    esac
    for marker in "$journal"/fast."$1".*; do
      [ -e "$marker" ] || continue
      token=${marker##*/fast.$1.}
      case " $* " in
        *"$token"*) publish; exit 0 ;;
      esac
    done
    # `build` is the one verb outrig asks to stop instead of killing, so it
    # has to stay a shell that can see the signal -- a trap cannot survive an
    # `exec`. It records the stop as `term.<pid>`, under the same pid the
    # journal published, so a test can name one process for both the signal
    # and the reap. `SIGKILL` cannot be trapped, so that file existing is
    # proof of a signal the client could have acted on.
    #
    # An `ignore.term.<token>` marker makes the parked build record the stop
    # and refuse it, which is how a test reaches the escalation behind it.
    if [ "$1" = build ]; then
      ignore=
      for marker in "$journal"/ignore.term.*; do
        [ -e "$marker" ] || continue
        token=${marker##*/ignore.term.}
        case " $* " in
          *"$token"*) ignore=1 ;;
        esac
      done
      sleep 30 &
      child=$!
      if [ -n "$ignore" ]; then
        trap ': > "$journal/term.$$"' TERM
      else
        # The sleeper goes with the shell: it is forked rather than `exec`ed
        # here, so without this it would outlive the stop it was standing in
        # for and leak into the developer's session.
        trap ': > "$journal/term.$$"; kill "$child" 2>/dev/null; exit 0' TERM
      fi
      # Only now is this invocation safe to act on: the trap is installed, so
      # a stop arriving the instant a test sees this record is one the client
      # can answer rather than the window before it could.
      publish
      # `wait` returns as soon as a trapped signal runs, so a refused stop
      # comes back here. The accepting trap exits from inside itself and
      # never returns, so one loop serves both.
      while kill -0 "$child" 2>/dev/null; do
        wait "$child" 2>/dev/null
      done
      exit 0
    fi
    # `exec` so the pid recorded above is the process that is actually
    # asleep: a forked `sleep` would survive the kill and leak into the
    # developer's session. 30s is comfortably longer than any ceiling here, so
    # a sleeper never exits on its own and lets an assertion pass for the wrong
    # reason -- and short enough that a failing run cleans up after itself.
    exec sleep 30
    ;;
esac
publish
exit 0
"#;

/// Install the fakes and return the journal directory.
///
/// `PATH` is process-global, and this repo's convention for env mutation in
/// tests -- a variable name unique to each test -- cannot apply to a name
/// every process already reads. The synchronization instead comes from
/// `OnceLock::get_or_init`, which blocks every other caller until the first
/// has returned: every test in this binary calls this before it does anything
/// else, so each one's spawns happen-after the single write.
fn fake_runtime() -> &'static Path {
    static JOURNAL: OnceLock<PathBuf> = OnceLock::new();
    JOURNAL.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::Builder::new()
            .prefix("outrig-fake-runtime")
            .tempdir()
            .expect("tempdir");
        let bin = root.path().join("bin");
        let journal = root.path().join("journal");
        std::fs::create_dir_all(&bin).expect("create fake bin dir");
        std::fs::create_dir_all(&journal).expect("create journal dir");

        for name in ["podman", "buildah"] {
            let path = bin.join(name);
            std::fs::write(&path, FAKE).expect("write fake");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake");
        }

        let mut path = std::ffi::OsString::from(&bin);
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());

        // SAFETY: edition 2024 marks `env::set_var` unsafe because of
        // multi-thread races. These two writes happen inside `get_or_init`,
        // which every test in this binary enters before spawning anything, so
        // no thread can read either variable concurrently with this write.
        unsafe {
            std::env::set_var("PATH", path);
            std::env::set_var("OUTRIG_FAKE_JOURNAL", &journal);
        }

        // The directory has to outlive every test in the binary, and nothing
        // runs after the last one, so it is left in the system temp dir rather
        // than removed. One small directory per `cargo test` run.
        std::mem::forget(root);
        journal
    })
}

/// A name no other test in this binary will use, and which the fake can be
/// steered by.
fn unique_name(what: &str) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "outrig-cancel-{what}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Make the fake's `verb` return immediately, rather than sleeping, whenever
/// `token` appears in its argv.
fn return_immediately_for(journal: &Path, verb: &str, token: &str) {
    std::fs::write(journal.join(format!("fast.{verb}.{token}")), "").expect("write fast marker");
}

/// Make the fake's `buildah images --quiet <tag>` report `tag` as already
/// present, the shape issue #393's race leaves behind: another session's
/// build landed under the same tag between this one's own cache miss and its
/// commit.
fn mark_cached_for(journal: &Path, tag: &ImageTag) {
    let flat = tag.as_str().replace(['/', ':'], "_");
    std::fs::write(journal.join(format!("cached.{flat}")), "").expect("write cached marker");
}

/// [`mark_cached_for`], except that the tag becomes cached only once the
/// fake's `verb` runs with `token` in its argv: the winner lands while this
/// build is between attempts rather than before it started.
fn mark_cached_when(journal: &Path, verb: &str, token: &str) {
    std::fs::write(journal.join(format!("cacheon.{verb}.{token}")), "")
        .expect("write cacheon marker");
}

/// Make the fake's parked `build` record a stop and refuse it, so a test can
/// reach the escalation waiting behind the grace.
fn ignore_stop_for(journal: &Path, token: &str) {
    std::fs::write(journal.join(format!("ignore.term.{token}")), "").expect("write ignore marker");
}

/// Whether the fake running as `pid` was sent something it could catch.
///
/// `SIGKILL` cannot be trapped, so this file can only have been written by a
/// client that was asked to stop rather than killed where it stood.
fn was_asked_to_stop(journal: &Path, pid: u32) -> bool {
    journal.join(format!("term.{pid}")).exists()
}

/// Wait until the fake running as `pid` records a catchable stop.
async fn expect_asked_to_stop(journal: &Path, pid: u32) -> Duration {
    let started = Instant::now();
    while !was_asked_to_stop(journal, pid) {
        assert!(
            started.elapsed() < CEILING,
            "pid {pid} was never asked to stop within {CEILING:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    started.elapsed()
}

/// Make the fake's `verb` fail the way podman fails a name collision: nothing
/// created, so nothing carrying the attempt label.
fn fail_name_collision_for(journal: &Path, verb: &str, token: &str) {
    std::fs::write(journal.join(format!("fail.{verb}.{token}")), "").expect("write fail marker");
}

/// Make the next `times` invocations of the fake's `verb` that mention `token`
/// fail the way a busy engine fails one, leaving everything where it was.
fn refuse_for(journal: &Path, verb: &str, token: &str, times: u32) {
    std::fs::write(
        journal.join(format!("refuse.{verb}.{token}")),
        format!("{times}\n"),
    )
    .expect("write refuse marker");
}

/// Make the fake's `verb` take `seconds` to answer whenever `token` is in its
/// argv, so a test can make a removal outlast the retries of another.
fn slow_for(journal: &Path, verb: &str, token: &str, seconds: &str) {
    std::fs::write(journal.join(format!("slow.{verb}.{token}")), seconds)
        .expect("write slow marker");
}

/// Make the next `times` invocations of the fake's `verb` that mention `token`
/// fail the way containers/storage fails a commit whose reused layer a
/// concurrent build removed out from under it (#728).
fn lose_layer_for(journal: &Path, verb: &str, token: &str, times: u32) {
    std::fs::write(
        journal.join(format!("lostlayer.{verb}.{token}")),
        format!("{times}\n"),
    )
    .expect("write lostlayer marker");
}

/// Assert the refusals [`refuse_for`] armed have all been spent.
///
/// What makes a later sighting of the target removed mean something: the
/// refusal was not dodged, so the removal that worked came after one that did
/// not. Read off the marker rather than by counting invocations, because the
/// fake records a removal before it publishes the invocation that made it.
fn expect_refusals_spent(journal: &Path, verb: &str, token: &str) {
    expect_countdown_spent(journal, "refuse", verb, token);
}

/// The same for the failures [`lose_layer_for`] armed: a build that succeeded
/// without spending them never met the race it is being tested against.
fn expect_layer_losses_spent(journal: &Path, verb: &str, token: &str) {
    expect_countdown_spent(journal, "lostlayer", verb, token);
}

/// Assert a countdown marker of `kind` armed for `verb` has run out.
fn expect_countdown_spent(journal: &Path, kind: &str, verb: &str, token: &str) {
    let left = std::fs::read_to_string(journal.join(format!("{kind}.{verb}.{token}")))
        .unwrap_or_else(|e| panic!("read {kind} marker: {e}"));
    assert_eq!(
        left.trim(),
        "0",
        "the fake's `{verb}` did not fail as `{kind}` armed it to, so this proves nothing"
    );
}

/// Make the fake's `rmi` answer as buildah does for a tag that was never
/// created.
fn report_absent_for(journal: &Path, token: &str) {
    std::fs::write(journal.join(format!("absent.rmi.{token}")), "").expect("write absent marker");
}

/// Park the fake's `verb` before it creates anything and keep it alive there,
/// so a test can cancel a client that provably has no container behind it.
///
/// Both ways a real client reaches that state share this one marker: the name
/// belongs to someone else, or creation has not happened yet. Outrig never
/// learns why a command ended, so a fake that told them apart would be
/// modelling information outrig does not have.
fn hold_before_creating_for(journal: &Path, verb: &str, token: &str) {
    std::fs::write(journal.join(format!("hold.{verb}.{token}")), "").expect("write hold marker");
}

/// Whether the fake has reached that hold for `token`.
fn holding(journal: &Path, token: &str) -> bool {
    journal.join(format!("holding.{token}")).exists()
}

/// Drive `start` until the fake is provably holding for `token`, asserting it
/// stays pending throughout.
///
/// A single poll would prove nothing: it can stop at the SELinux probe before
/// podman is even spawned, or run all the way to the ordinary error -- and
/// either would let a caller pass without ever testing a cancellation.
async fn drive_until_holding<F: Future>(journal: &Path, start: &mut Pin<Box<F>>, token: &str) {
    let deadline = Instant::now() + CEILING;
    loop {
        assert!(
            futures_util::poll!(&mut *start).is_pending(),
            "the held client must not let the call finish"
        );
        if holding(journal, token) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the fake never reached the hold for {token:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Wait for a removal filtered on `attempt_label`, which is the guard doing
/// its job whether or not anything carries that label.
async fn expect_removal_scoped_to(journal: &Path, attempt_label: &str) {
    let filter = format!("label={attempt_label}");
    let deadline = Instant::now() + CEILING;
    while !removals(journal).iter().any(|argv| argv.contains(&filter)) {
        assert!(
            Instant::now() < deadline,
            "no removal was scoped to {filter:?} within {CEILING:?}; \
             removals seen: {:?}",
            removals(journal)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Whether the fake has removed the container or tag named `subject`.
///
/// This is what the cleanup assertions turn on, rather than the shape of a
/// removal's argv: a label-scoped removal reaches only what carries the label,
/// so "which container went away" is the question worth asking.
fn was_removed(journal: &Path, subject: &str) -> bool {
    // An image tag carries `/` and `:`, which a file name cannot; the fake
    // folds both the same way.
    let flat = subject.replace(['/', ':'], "_");
    journal.join(format!("removed.{flat}")).exists()
}

/// Wait until `subject` has been removed.
///
/// The failure reports the removals the fake saw, since "no removal was
/// issued" and "one was issued but scoped to something this subject does not
/// carry" are different defects and the bare assertion tells them apart.
async fn expect_removed(journal: &Path, subject: &str) {
    let deadline = Instant::now() + CEILING;
    while !was_removed(journal, subject) {
        assert!(
            Instant::now() < deadline,
            "{subject:?} was never removed, within {CEILING:?}; \
             removals seen: {:?}",
            removals(journal)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Assert `subject` is still there, once this attempt's cleanup has provably
/// run.
///
/// The wait is the assertion's foundation, not politeness: a negative is only
/// worth something after the removal that was going to happen has happened. A
/// fixed delay cannot give that -- a regression that reached for the container
/// by name could be held off by scheduling or a cold engine and land just
/// after the sleep expired, destroying the very container this is protecting
/// while the test reported success.
///
/// Either shape ends the wait, deliberately. Requiring the *correct* one would
/// make this assert the guard's scoping, which is
/// [`expect_removal_scoped_to`]'s job; here the only question is whether the
/// cleanup has run, so that "nothing was removed" is a statement about a
/// finished action. The fake publishes a removal's invocation only after
/// recording what it removed, so seeing the invocation means any mark it would
/// have left is already on disk.
async fn expect_not_removed(journal: &Path, attempt_label: &str, subject: &str) {
    let filter = format!("label={attempt_label}");
    let deadline = Instant::now() + CEILING;
    while !removals(journal)
        .iter()
        .any(|argv| argv.contains(&filter) || argv.contains(subject))
    {
        assert!(
            Instant::now() < deadline,
            "no cleanup for {subject:?} ran within {CEILING:?}, so \"nothing \
             was removed\" would assert nothing; removals seen: {:?}",
            removals(journal)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        !was_removed(journal, subject),
        "{subject:?} was removed; nothing may remove a container this call \
         did not create"
    );
}

/// The attempt label podman was told to stamp, read back off the invocation
/// outrig actually issued rather than reconstructed here.
///
/// The launch specs in this file carry no labels of their own, so the attempt
/// label is the only `--label` on the argv.
async fn attempt_label_of(journal: &Path, verb: &str, name: &str) -> String {
    let (_, argv) = invocation(journal, verb, &[name]).await;
    let attempt = flag_value(&argv, "--label");
    assert!(
        attempt.starts_with("org.outrig.attempt="),
        "the start should stamp its attempt label, got {attempt:?}"
    );
    attempt
}

/// Every journalled invocation, as `(pid, argv)`.
fn invocations(journal: &Path) -> Vec<(u32, String)> {
    let Ok(entries) = std::fs::read_dir(journal) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("inv."))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|text| {
            let (pid, argv) = text.split_once('\n')?;
            Some((pid.trim().parse().ok()?, argv.trim().to_string()))
        })
        .collect()
}

/// How many invocations of `verb` the fake was asked for that mention
/// `subject`, whether or not they worked.
fn invocations_of(journal: &Path, verb: &str, subject: &str) -> usize {
    invocations(journal)
        .iter()
        .filter(|(_, argv)| verb_of(argv) == verb && argv.contains(subject))
        .count()
}

/// Every removal the fake was asked for, as an argv.
fn removals(journal: &Path) -> Vec<String> {
    invocations(journal)
        .into_iter()
        .map(|(_, argv)| argv)
        .filter(|argv| verb_of(argv) == "rm" || verb_of(argv) == "rmi")
        .collect()
}

/// How many removals of `verb` the fake was asked for that mention `subject`,
/// whether or not they worked.
fn removals_of(journal: &Path, verb: &str, subject: &str) -> usize {
    removals(journal)
        .iter()
        .filter(|argv| verb_of(argv) == verb && argv.contains(subject))
        .count()
}

/// Assert exactly `n` `rmi`s mentioning `token`, once any further one has had
/// `settle` to show itself.
///
/// All `n` are waited for before the settle starts, so the count is a
/// statement about removals that ran rather than about ones that have not yet.
async fn expect_rmis(journal: &Path, token: &str, n: usize, settle: Duration) {
    let deadline = Instant::now() + CEILING;
    while removals_of(journal, "rmi", token) < n {
        assert!(
            Instant::now() < deadline,
            "only {} of {n} removals ran within {CEILING:?}",
            removals_of(journal, "rmi", token)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(settle).await;
    assert_eq!(
        removals_of(journal, "rmi", token),
        n,
        "the temporary tag's removal ran a different number of times; removals seen: {:?}",
        removals(journal)
    );
}

/// The subcommand an invocation is, which is its first word.
fn verb_of(argv: &str) -> &str {
    argv.split_whitespace().next().unwrap_or_default()
}

/// Wait for an invocation of `verb` whose argv contains every fragment, and
/// return it. Async, and sleeping through tokio rather than the thread, so
/// that the runtime keeps driving whatever this is waiting on.
///
/// The verb is the invocation's first word rather than one more fragment, for
/// the reason the `fast.<verb>.<token>` markers are verb-scoped: a container
/// name embeds the word a test steers on -- `outrig-cancel-init-...` contains
/// `init` -- so a fragment match on the verb finds `create --name
/// outrig-cancel-init-...` and the test cancels a phase earlier than it says.
async fn invocation(journal: &Path, verb: &str, fragments: &[&str]) -> (u32, String) {
    let deadline = Instant::now() + CEILING;
    loop {
        if let Some(found) = invocations(journal)
            .into_iter()
            .find(|(_, argv)| verb_of(argv) == verb && fragments.iter().all(|f| argv.contains(f)))
        {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "no {verb} invocation matched {fragments:?} within {CEILING:?}; saw {:?}",
            invocations(journal)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn invocation_pid(journal: &Path, verb: &str, fragments: &[&str]) -> u32 {
    invocation(journal, verb, fragments).await.0
}

/// The pid of the `podman init` that follows the `podman create` of `name`.
///
/// `init` is addressed by the id `create` printed, never by the name, and the
/// fake prints its own pid in hex for it -- so the way to find the `init` is
/// through the `create`.
async fn init_pid_after_create(journal: &Path, name: &str) -> u32 {
    let created = invocation_pid(journal, "create", &[name]).await;
    let id = format!("{created:064x}");
    invocation_pid(journal, "init", &[id.as_str()]).await
}

/// The value podman or buildah was given for `flag` in `argv`.
fn flag_value(argv: &str, flag: &str) -> String {
    let mut args = argv.split_whitespace();
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next().unwrap_or_default().to_string();
        }
    }
    panic!("{flag} was not in {argv:?}");
}

fn still_running(pid: u32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

/// Poll until `pid` leaves the process table. See `src/process_tests.rs` for
/// why `kill(pid, 0)` is both the liveness and the no-zombie assertion, and
/// why this has to be async.
async fn expect_gone(pid: u32) -> Duration {
    expect_gone_within(pid, CEILING).await
}

/// [`expect_gone`] with a ceiling of the caller's choosing.
///
/// A build that refuses its stop is not gone until the grace behind it has
/// expired, and that grace is the production one -- longer, by design, than
/// the ceiling every other wait here uses.
async fn expect_gone_within(pid: u32, ceiling: Duration) -> Duration {
    let started = Instant::now();
    while still_running(pid) {
        assert!(
            started.elapsed() < ceiling,
            "pid {pid} still occupied a process slot after {ceiling:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    started.elapsed()
}

fn image() -> ImageTag {
    ImageTag::new("example.invalid/cancellation:latest")
}

#[tokio::test]
async fn fake_image_inspection_distinguishes_idle_policy_from_labels() {
    fake_runtime();
    for (format, expected) in [
        ("{{json .Config.Labels}}", serde_json::json!({})),
        (
            r#"{"Id":{{json .ID}},"Entrypoint":{{json .Config.Entrypoint}}}"#,
            serde_json::json!({"Id": format!("{:064x}", 1), "Entrypoint": null}),
        ),
    ] {
        let output = tokio::process::Command::new("podman")
            .args(["image", "inspect", image().as_str(), "--format", format])
            .output()
            .await
            .expect("the fake image inspect runs");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
            expected
        );
    }
}

/// `Container::start` cancelled mid-`podman run`: no `Container` has been
/// constructed, so nothing that exists today would clean up. The name guard
/// covers the window -- the client dies and the reserved name is removed.
#[tokio::test]
async fn a_canceled_start_kills_the_client_and_removes_the_name() {
    let journal = fake_runtime();
    let name = unique_name("start");

    let tag = image();
    let start = Container::start_named(&tag, ContainerLaunchSpec::default(), name.clone(), None);
    let mut start = Box::pin(start);

    // Cancel only once `podman run` is demonstrably in flight, so the drop
    // lands in the window under test rather than before it.
    let running = [name.as_str()];
    let client = tokio::select! {
        _ = &mut start => panic!("the fake `podman run` should not have returned"),
        pid = invocation_pid(journal, "run", &running) => pid,
    };
    drop(start);

    let took = expect_gone(client).await;
    println!("canceled start: client {client} gone in {took:?}");
    expect_removed(journal, &name).await;
}

/// The same window reached the way a caller reaches it: `tokio::time::timeout`
/// drops the future it wrapped. This is the audit's original repro.
#[tokio::test]
async fn a_timed_out_start_leaves_no_client_and_no_name() {
    let journal = fake_runtime();
    let name = unique_name("timeout");

    let tag = image();
    let outcome = tokio::time::timeout(
        Duration::from_millis(400),
        Container::start_named(&tag, ContainerLaunchSpec::default(), name.clone(), None),
    )
    .await;
    assert!(
        outcome.is_err(),
        "the fake `podman run` sleeps, so this must time out"
    );

    let client = invocation_pid(journal, "run", &[name.as_str()]).await;
    let took = expect_gone(client).await;
    println!("timed-out start: client {client} gone in {took:?}");
    expect_removed(journal, &name).await;
}

/// Cancelled *during* `podman create`, before `podman init` has run.
#[tokio::test]
async fn a_canceled_create_removes_the_container() {
    let journal = fake_runtime();
    let name = unique_name("create");

    let options = ContainerCreateOptions::new(image(), ContainerLaunchSpec::default(), &name);
    let mut create = Box::pin(Container::create_initialized(options));

    let creating = [name.as_str()];
    let client = tokio::select! {
        _ = &mut create => panic!("the fake `podman create` should not have returned"),
        pid = invocation_pid(journal, "create", &creating) => pid,
    };
    drop(create);

    expect_gone(client).await;
    expect_removed(journal, &name).await;
}

/// Cancelled at the `create` -> `init` boundary: `create` has returned, so the
/// engine may hold a container, and the future is parked inside `init`. This
/// is the phase boundary with the most to lose, and the one where the pre-guard
/// code removed nothing at all on cancellation.
#[tokio::test]
async fn a_cancel_between_create_and_init_removes_the_container() {
    let journal = fake_runtime();
    let name = unique_name("init");
    // `create` returns at once; `init` is what sleeps. Scoping the marker to
    // `create` is what makes this the boundary case rather than a second copy
    // of the one above.
    return_immediately_for(journal, "create", &name);

    let options = ContainerCreateOptions::new(image(), ContainerLaunchSpec::default(), &name);
    let mut create = Box::pin(Container::create_initialized(options));

    // Waited on by verb: this name embeds `init`, so `podman create --name
    // outrig-cancel-init-...` contains the word too, and a fragment match
    // would park this test in `create` and quietly retire the boundary it
    // exists for. The name keeps the collision rather than dodging it, so the
    // matcher stays honest.
    let client = tokio::select! {
        _ = &mut create => panic!("the fake `podman init` should not have returned"),
        pid = init_pid_after_create(journal, &name) => pid,
    };
    drop(create);

    expect_gone(client).await;
    expect_removed(journal, &name).await;
}

/// Cancelled *during* the `podman create` of a held start. The primary under
/// interception is made this way, and the guard that covers `start_named` and
/// `create_initialized` has to cover it too.
#[tokio::test]
async fn a_canceled_held_start_removes_the_container() {
    let journal = fake_runtime();
    let name = unique_name("held-create");

    let tag = image();
    let mut held = Box::pin(Container::start_named_held(
        &tag,
        ContainerLaunchSpec::default(),
        name.clone(),
        None,
    ));

    let creating = [name.as_str()];
    let client = tokio::select! {
        _ = &mut held => panic!("the fake `podman create` should not have returned"),
        pid = invocation_pid(journal, "create", &creating) => pid,
    };
    drop(held);

    expect_gone(client).await;
    expect_removed(journal, &name).await;
}

/// Cancelled at the `create` -> `init` boundary of a held start, which is the
/// phase boundary a cancelled `run -d` does not have: `create` has returned, so
/// the engine holds a container that no `Container` owns yet.
#[tokio::test]
async fn a_cancel_between_create_and_init_of_a_held_start_removes_the_container() {
    let journal = fake_runtime();
    let name = unique_name("held-init");
    return_immediately_for(journal, "create", &name);

    let tag = image();
    let mut held = Box::pin(Container::start_named_held(
        &tag,
        ContainerLaunchSpec::default(),
        name.clone(),
        None,
    ));

    let client = tokio::select! {
        _ = &mut held => panic!("the fake `podman init` should not have returned"),
        pid = init_pid_after_create(journal, &name) => pid,
    };
    drop(held);

    expect_gone(client).await;
    expect_removed(journal, &name).await;
}

/// `release` is a plain `podman start` of the container it is called on: no
/// `--attach`, so it returns once the container is running rather than when it
/// exits, and no `--interactive`.
#[tokio::test]
async fn release_starts_the_container_detached() {
    let journal = fake_runtime();
    let name = unique_name("release");
    return_immediately_for(journal, "start", &name);

    // A borrowed handle, because `start_named_held` cannot be driven to its
    // return here: the fake's `init` is addressed by an id no test knows
    // before `create` has run, so it could only be made quick for every test.
    // `release` acts on whatever it is called on, which is all this needs.
    let container = Container::attach(name.clone(), image(), None, None);
    container
        .release()
        .await
        .expect("the fake `podman start` succeeds");

    let (_, argv) = invocation(journal, "start", &[name.as_str()]).await;
    assert_eq!(
        argv,
        format!("start {name}"),
        "release runs `podman start <selector>`"
    );
}

/// A container that started successfully and was then dropped without `stop`
/// is still removed -- the pre-existing `Drop for Container` path, kept honest
/// now that it routes through the supervisor rather than an unreaped detached
/// spawn.
#[tokio::test]
async fn a_dropped_container_handle_removes_its_container() {
    let journal = fake_runtime();
    let name = unique_name("dropped");
    return_immediately_for(journal, "run", &name);

    let tag = image();
    let container =
        Container::start_named(&tag, ContainerLaunchSpec::default(), name.clone(), None)
            .await
            .expect("the fake `podman run` returns success");
    drop(container);

    // Removed by the attempt label the start stamped, which the handle keeps
    // -- every removal outrig issues for a container it made is scoped to the
    // attempt that made it, the handle's included. The fake records a removal
    // under what it actually removed, so the name is what this can observe.
    expect_removed(journal, &name).await;
}

/// A cancelled image build leaves no temporary tag.
///
/// The tag is generated inside the build, so the test cannot name it up
/// front -- which is the point: nothing outside the build knows it, so nothing
/// outside the build could have swept it. It is read back out of the recorded
/// `build` argv and the removal is required to name *that* tag. Matching only
/// the `outrig-tmp-` shape would let the concurrent label-commit test, which
/// also builds and removes one, satisfy this assertion while this build's own
/// cleanup was missing.
#[tokio::test]
async fn a_canceled_build_removes_its_temporary_tag() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("built");
    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let build = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false);
    let mut build = Box::pin(build);

    let building = [token.as_str()];
    let (client, argv) = tokio::select! {
        _ = &mut build => panic!("the fake `buildah build` should not have returned"),
        found = invocation(journal, "build", &building) => found,
    };
    let temp_tag = flag_value(&argv, "--tag");
    assert!(
        temp_tag.contains("outrig-tmp-"),
        "the build should target a temporary tag, got {temp_tag:?}"
    );
    drop(build);

    let took = expect_gone(client).await;
    println!("canceled build: buildah {client} gone in {took:?}, tag {temp_tag}");
    expect_removed(journal, &temp_tag).await;
}

/// A cancelled label-stamping pass leaves no buildah working container.
///
/// `buildah build` is steered to return at once so the future reaches
/// `buildah from`, which creates the working container and is where this
/// parks. The name is `outrig-label-<pid>-<nonce>`, generated inside the
/// commit and known to nothing outside it -- which is the reason it needs a
/// guard rather than a sweeper.
#[tokio::test]
async fn a_canceled_label_commit_removes_its_working_container() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("labels");
    return_immediately_for(journal, "build", &token);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let build = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false);
    let mut build = Box::pin(build);

    let from = ["outrig-label-", token.as_str()];
    let (client, argv) = tokio::select! {
        _ = &mut build => panic!("the fake `buildah from` should not have returned"),
        found = invocation(journal, "from", &from) => found,
    };
    let builder = flag_value(&argv, "--name");
    drop(build);

    let took = expect_gone(client).await;
    println!("canceled label commit: buildah {client} gone in {took:?}, builder {builder}");
    expect_removed(journal, &builder).await;
}

/// The `init` -> `start` boundary. `podman start --attach --interactive` is the
/// entrypoint-stdio sidecar's transport, spawned from `McpClient` rather than
/// from `Container`, so it is the one phase that does not run through
/// `container/mod.rs` at all -- worth its own case for exactly that reason.
///
/// The container is `Container::attach`ed, which constructs a handle without
/// touching an engine and, being unowned, will not try to remove anything on
/// drop. That keeps this case about the client and nothing else.
#[tokio::test]
async fn a_canceled_podman_start_attach_kills_its_client() {
    let journal = fake_runtime();
    let name = unique_name("attach");
    let logs = tempfile::tempdir().expect("tempdir");

    let container = Container::attach(name.clone(), image(), None, None);
    let connect = outrig::McpClient::connect_via_podman_start(
        &container,
        "sidecar",
        outrig::container::embedded::McpDeclarationSource::LaunchSpec,
        logs.path(),
    );
    let mut connect = Box::pin(connect);

    let starting = ["--attach", name.as_str()];
    let client = tokio::select! {
        _ = &mut connect => panic!("the fake `podman start` should not have returned"),
        pid = invocation_pid(journal, "start", &starting) => pid,
    };
    drop(connect);

    let took = expect_gone(client).await;
    println!("canceled podman start: client {client} gone in {took:?}");
}

/// A `podman run` that fails because the name is already in use must remove
/// **nothing**. The container holding that name belongs to someone else --
/// another session, a stray that outlived its record, one the user made by
/// hand -- and destroying it is a far worse outcome than the leak the guard
/// exists to prevent.
///
/// The guard removes by the attempt label it stamped on the container it asked
/// for, and a create that lost a collision made nothing carrying that label, so
/// this falls out of the mechanism rather than out of a special case.
#[tokio::test]
async fn a_name_collision_removes_nothing() {
    let journal = fake_runtime();
    let name = unique_name("collision");
    fail_name_collision_for(journal, "run", &name);

    let tag = image();
    let err = Container::start_named(&tag, ContainerLaunchSpec::default(), name.clone(), None)
        .await
        .expect_err("the fake reports the name as already in use");
    assert!(
        format!("{err}").contains("already in use"),
        "the collision should surface as podman reported it, got: {err}"
    );

    let attempt = attempt_label_of(journal, "run", &name).await;
    expect_not_removed(journal, &attempt, &name).await;
}

/// The same rule under cancellation, which is the harder half: outrig never
/// learns why the command ended, so it cannot tell a collision from a
/// container it made. Selecting by the attempt's own label is what lets it not
/// have to -- the label goes on in the creation request, so a container either
/// carries this attempt's and is its to remove, or does not exist. That is also
/// why it is not a `--cidfile`, which podman writes only *after* creating,
/// leaving an interval whose container the cleanup could not name.
#[tokio::test]
async fn a_canceled_start_over_a_taken_name_removes_nothing() {
    let journal = fake_runtime();
    let name = unique_name("collision-cancel");
    hold_before_creating_for(journal, "run", &name);

    let tag = image();
    let start = Container::start_named(&tag, ContainerLaunchSpec::default(), name.clone(), None);
    let mut start = Box::pin(start);

    drive_until_holding(journal, &mut start, &name).await;
    let attempt = attempt_label_of(journal, "run", &name).await;
    drop(start);

    expect_not_removed(journal, &attempt, &name).await;
}

/// The other reason a client can be alive having created nothing: podman has
/// simply not got there yet. Cancelled in that window, outrig must remove
/// nothing -- there is no container of its own to remove, and the name, if it
/// belongs to anything, belongs to somebody else.
///
/// Distinct from the collision case above in what it asserts, not only in what
/// it is called. A guard that had quietly stopped issuing removals altogether
/// would satisfy "nothing was removed" while having abandoned the obligation,
/// so this also requires the removal to be *issued* and scoped to this
/// attempt's label -- reaching nothing because nothing carries it, which is
/// the mechanism the whole design rests on rather than a special case for an
/// empty engine.
#[tokio::test]
async fn a_start_canceled_before_creation_issues_a_removal_that_reaches_nothing() {
    let journal = fake_runtime();
    let name = unique_name("precreate");
    hold_before_creating_for(journal, "run", &name);

    let tag = image();
    let start = Container::start_named(&tag, ContainerLaunchSpec::default(), name.clone(), None);
    let mut start = Box::pin(start);

    drive_until_holding(journal, &mut start, &name).await;

    let attempt = attempt_label_of(journal, "run", &name).await;
    drop(start);

    expect_removal_scoped_to(journal, &attempt).await;
    expect_not_removed(journal, &attempt, &name).await;
}

/// A caller cannot set outrig's own attempt label.
///
/// podman takes the last `--label` for a key, so a caller supplying this one
/// would replace the value cleanup filters on and silently disable it. It is
/// rejected before anything is spawned, and emitted after the caller's labels
/// besides, so neither half alone has to hold.
#[tokio::test]
async fn a_caller_cannot_claim_the_attempt_label() {
    let journal = fake_runtime();
    let name = unique_name("reserved");

    let mut launch = ContainerLaunchSpec::default();
    launch
        .labels
        .insert("org.outrig.attempt".to_string(), "hijacked".to_string());

    let tag = image();
    let err = Container::start_named(&tag, launch, name.clone(), None)
        .await
        .expect_err("the reserved label must be refused");
    assert!(
        format!("{err}").contains("reserved"),
        "the refusal should name the reason, got: {err}"
    );

    // Refused before the spawn, so podman was never asked to make anything.
    let started = invocations(journal)
        .into_iter()
        .filter(|(_, argv)| argv.contains(&name))
        .count();
    assert_eq!(started, 0, "nothing should have been spawned");
}

/// Both idle-start paths refuse mounts hiding podman's init before making a
/// name claim or asking the engine to create anything. Exec-stdio sidecars use
/// these same paths with their binds in `mounts`, rather than `workspace`.
#[tokio::test]
async fn idle_starts_refuse_init_mount_conflicts_before_launch() {
    let journal = fake_runtime();
    let tag = image();
    for held in [false, true] {
        for workspace in [false, true] {
            for destination in [
                "/run",
                "/run/user/..",
                "/run/podman-init",
                "/var/run",
                "/var/run/user/..",
                "/var/run/podman-init",
                "/var/run/podman-init/child",
            ] {
                let name = unique_name("init-mount-conflict");
                let launch = if workspace {
                    ContainerLaunchSpec::workspace("/host/runtime", destination)
                } else {
                    let mut launch = ContainerLaunchSpec::default();
                    launch.mounts.push(ContainerMount::new(
                        "/host/runtime",
                        destination,
                        MountAccess::ReadOnly,
                    ));
                    launch
                };
                let start = async {
                    if held {
                        Container::start_named_held(&tag, launch, name.clone(), None).await
                    } else {
                        Container::start_named(&tag, launch, name.clone(), None).await
                    }
                };
                let error = tokio::time::timeout(CEILING, start)
                    .await
                    .expect("refusal must not reach the sleeping engine")
                    .expect_err("the conflicting mount must be refused");
                let OutrigError::Configuration(message) = error else {
                    panic!("expected Configuration, got {error:?}");
                };
                assert!(message.contains("/host/runtime"), "{message}");
                assert!(message.contains(destination), "{message}");
                assert!(message.contains("needed subdirectory"), "{message}");
                assert!(message.contains("/run/podman-init"), "{message}");
                assert!(
                    !invocations(journal)
                        .iter()
                        .any(|(_, argv)| argv.contains(&name)),
                    "refusal must precede engine calls"
                );
            }
        }
    }
}

/// Entrypoint-stdio sidecars do not use --init, so this restriction must not
/// leak into their create path. Reach the fake engine, then cancel as usual.
#[tokio::test]
async fn entrypoint_create_still_allows_a_run_mount() {
    let journal = fake_runtime();
    let name = unique_name("entrypoint-run-mount");
    let mut launch = ContainerLaunchSpec::default();
    launch.mounts.push(ContainerMount::new(
        "/host/runtime",
        "/run",
        MountAccess::ReadOnly,
    ));
    let options = ContainerCreateOptions::new(image(), launch, &name);
    let mut create = Box::pin(Container::create_initialized(options));
    let creating = [name.as_str()];
    let client = tokio::select! {
        result = &mut create => panic!("should reach the sleeping create, got {result:?}"),
        pid = invocation_pid(journal, "create", &creating) => pid,
    };
    drop(create);
    expect_gone(client).await;
    expect_removed(journal, &name).await;
}

/// A cancelled build asks buildah to stop before it kills it.
///
/// The one command outrig stops this way, and the reason is what the fake
/// cannot model: buildah's per-stage working containers carry no mark outrig
/// can put on them and none `buildah containers --filter` could select by, so
/// the only process able to remove them and prove they were its own is
/// buildah. What is provable here is that a catchable signal reached the
/// client at all -- that the stop was asked and not merely performed. Whether
/// the engine is then clean needs a real engine, and lives in
/// `tests/build_cancellation_e2e.rs`.
#[tokio::test]
async fn a_canceled_build_asks_buildah_to_stop_before_killing_it() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("graceful");
    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let build = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false);
    let mut build = Box::pin(build);

    let building = [token.as_str()];
    let (client, _) = tokio::select! {
        _ = &mut build => panic!("the fake `buildah build` should not have returned"),
        found = invocation(journal, "build", &building) => found,
    };
    drop(build);

    let asked = expect_asked_to_stop(journal, client).await;
    let took = expect_gone(client).await;
    println!("canceled build: buildah {client} asked to stop in {asked:?}, gone in {took:?}");
}

/// The same for the transcript-logged path, which reaches buildah through a
/// different helper and would not inherit the first test's policy.
#[tokio::test]
async fn a_canceled_logged_build_asks_buildah_to_stop_before_killing_it() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");
    // Outside the context: the build writes to it, and a write in the context is a change to
    // what the key hashed.
    let logs = tempfile::tempdir().expect("tempdir");
    let transcript = outrig::Transcript::create(&logs.path().join("log"), false)
        .await
        .expect("create transcript");

    let token = unique_name("logged");
    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let build = outrig::image::ensure_tagged_image_for(
        &token,
        &cfg,
        context.path(),
        &final_tag,
        false,
        Some(&transcript),
    );
    let mut build = Box::pin(build);

    let building = [token.as_str()];
    let (client, _) = tokio::select! {
        _ = &mut build => panic!("the fake `buildah build` should not have returned"),
        found = invocation(journal, "build", &building) => found,
    };
    drop(build);

    let asked = expect_asked_to_stop(journal, client).await;
    let took = expect_gone(client).await;
    println!("canceled logged build: buildah {client} asked in {asked:?}, gone in {took:?}");
}

/// And for the standalone path, which had no guard of any kind before this.
#[tokio::test]
async fn a_canceled_standalone_build_asks_buildah_to_stop_before_killing_it() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("standalone");
    let final_tag = ImageTag::new(format!("example.invalid/{token}:latest"));
    let labels = std::collections::BTreeMap::new();
    let build = outrig::image::build_standalone(
        context.path(),
        Path::new("Dockerfile"),
        Path::new("."),
        &final_tag,
        false,
        &labels,
    );
    let mut build = Box::pin(build);

    let building = [token.as_str()];
    let (client, _) = tokio::select! {
        _ = &mut build => panic!("the fake `buildah build` should not have returned"),
        found = invocation(journal, "build", &building) => found,
    };
    drop(build);

    let asked = expect_asked_to_stop(journal, client).await;
    let took = expect_gone(client).await;
    println!("canceled standalone build: buildah {client} asked in {asked:?}, gone in {took:?}");
}

/// A buildah that refuses the stop is killed anyway. The grace is a bound on
/// how long outrig will wait for a client to clean up after itself, not a
/// promise it will.
///
/// This one waits out the production grace, so it carries its own ceiling:
/// every other wait in this file is bounded by `CEILING`, which the grace is
/// deliberately comparable to.
#[tokio::test]
async fn a_buildah_that_ignores_the_stop_is_killed_anyway() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("stubborn");
    ignore_stop_for(journal, &token);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let build = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false);
    let mut build = Box::pin(build);

    let building = [token.as_str()];
    let (client, _) = tokio::select! {
        _ = &mut build => panic!("the fake `buildah build` should not have returned"),
        found = invocation(journal, "build", &building) => found,
    };
    drop(build);

    let asked = expect_asked_to_stop(journal, client).await;
    let took = expect_gone_within(client, CEILING * 3).await;
    assert!(
        took > Duration::from_secs(1),
        "buildah {client} was gone in {took:?}, so it was never given a grace to refuse"
    );
    println!("stubborn build: buildah {client} asked in {asked:?}, killed after {took:?}");
}

/// A cancelled standalone build removes its temporary tag and leaves the
/// caller's alone.
///
/// The final tag is the caller's requested output and may already name
/// something else, so a cancellation must not reach it. The temporary tag is
/// read back out of the recorded argv, since nothing outside the build knows
/// it -- which is why it needs a guard rather than a sweeper.
#[tokio::test]
async fn a_canceled_standalone_build_removes_only_its_temporary_tag() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("tmptag");
    let final_tag = ImageTag::new(format!("example.invalid/{token}:latest"));
    let labels = std::collections::BTreeMap::new();
    let build = outrig::image::build_standalone(
        context.path(),
        Path::new("Dockerfile"),
        Path::new("."),
        &final_tag,
        false,
        &labels,
    );
    let mut build = Box::pin(build);

    let building = [token.as_str()];
    let (client, argv) = tokio::select! {
        _ = &mut build => panic!("the fake `buildah build` should not have returned"),
        found = invocation(journal, "build", &building) => found,
    };
    let temp_tag = flag_value(&argv, "--tag");
    assert!(
        temp_tag.contains("outrig-tmp-"),
        "a standalone build should target a temporary tag, got {temp_tag:?}"
    );
    assert_ne!(
        temp_tag,
        final_tag.as_str(),
        "the temporary tag must not be the caller's"
    );
    drop(build);

    expect_gone(client).await;
    expect_removed(journal, &temp_tag).await;
    // `expect_removed` above is what makes this safe to read: a removal has
    // provably run, so the caller's tag surviving is a decision rather than a
    // race the assertion happened to win.
    assert!(
        !was_removed(journal, final_tag.as_str()),
        "a cancelled build removed the caller's own tag {final_tag}"
    );
}

/// A standalone build that succeeds still ends up under the name the caller
/// asked for: the temporary tag is a detour, not the output.
#[tokio::test]
async fn a_successful_standalone_build_names_the_image_the_caller_asked_for() {
    let journal = fake_runtime();
    let token = unique_name("renamed");
    return_immediately_for(journal, "build", &token);

    standalone_build(&token)
        .await
        .expect("the fake `buildah build` returns success");

    let final_tag = format!("example.invalid/{token}:latest");
    let (_, tagging) = invocation(journal, "tag", &[final_tag.as_str()]).await;
    let temp_tag = tagging
        .split_whitespace()
        .nth(1)
        .expect("`buildah tag` takes a source and a target")
        .to_string();
    assert!(
        temp_tag.contains("outrig-tmp-"),
        "the tag should rename the temporary image, got {tagging:?}"
    );
    // The temporary name goes, and only the name: by here the image carries
    // both, so this is an untag. Once, too: a removal that worked releases
    // its guard, so nothing reissues it.
    expect_removed(journal, &temp_tag).await;
    expect_rmis(journal, &token, 1, SETTLE).await;
}

/// The graceful stop is scoped to builds. A cancelled container start is
/// still killed outright, which is the bound 0002-39 established and the one
/// every other cancellation test in this file relies on.
#[tokio::test]
async fn a_canceled_container_start_is_still_killed_outright() {
    let journal = fake_runtime();
    let name = unique_name("ungraceful");

    let tag = image();
    let start = Container::start_named(&tag, ContainerLaunchSpec::default(), name.clone(), None);
    let mut start = Box::pin(start);

    let running = [name.as_str()];
    let client = tokio::select! {
        _ = &mut start => panic!("the fake `podman run` should not have returned"),
        pid = invocation_pid(journal, "run", &running) => pid,
    };
    drop(start);

    expect_gone(client).await;
    // Read after the removal has provably run, for the reason
    // `expect_not_removed` gives: a marker that has not appeared yet and one
    // that never will look the same until something else has finished.
    expect_removed(journal, &name).await;
    assert!(
        !was_asked_to_stop(journal, client),
        "podman {client} was asked to stop; only builds are"
    );
}

/// The tag a build of `cfg` in `context` is keyed by, with `token` as its repository so the
/// fakes can find it. A build is refused any other tag (#392).
async fn keyed_tag(token: &str, cfg: &outrig::config::ImageConfig, context: &Path) -> ImageTag {
    outrig::image::compute_tag_for(token, cfg, context)
        .await
        .expect("compute_tag_for")
}

/// A standalone build of `token`'s image from a scratch Dockerfile: the
/// shortest path to a temporary tag and its removal.
async fn standalone_build(token: &str) -> Result<(), OutrigError> {
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");
    let final_tag = ImageTag::new(format!("example.invalid/{token}:latest"));
    outrig::image::build_standalone(
        context.path(),
        Path::new("Dockerfile"),
        Path::new("."),
        &final_tag,
        false,
        &std::collections::BTreeMap::new(),
    )
    .await
}

/// Whether `err` is podman or buildah failing at `verb`, not at anything after.
fn failed_at(err: &OutrigError, verb: &str) -> bool {
    matches!(err, OutrigError::Process { argv, .. } if argv.first().is_some_and(|a| a == verb))
}

/// A temporary-tag removal that buildah refuses is issued again, and the build
/// still reports its own success.
///
/// The refusal leaves the tag where it was, so the only removal that can record
/// it gone is one that came after -- which exists only if the guard stayed
/// armed across the first.
#[tokio::test]
async fn a_refused_temp_tag_removal_is_reissued() {
    let journal = fake_runtime();
    let token = unique_name("refused-tag");
    return_immediately_for(journal, "build", &token);
    refuse_for(journal, "rmi", &token, 1);

    standalone_build(&token)
        .await
        .expect("a refused cleanup must not fail a build that worked");
    expect_refusals_spent(journal, "rmi", &token);

    let (_, argv) = invocation(journal, "build", &[token.as_str()]).await;
    let temp_tag = flag_value(&argv, "--tag");
    expect_removed(journal, &temp_tag).await;
}

/// The same for the label-stamping working container, on the path that owes
/// its removal: a commit that failed.
///
/// The error is the commit's. A cleanup failing behind it must not replace the
/// failure the caller has to act on.
#[tokio::test]
async fn a_refused_working_container_removal_is_reissued() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("refused-builder");
    return_immediately_for(journal, "build", &token);
    return_immediately_for(journal, "from", &token);
    refuse_for(journal, "commit", &token, 1);
    refuse_for(journal, "rm", &token, 1);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let err = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false)
        .await
        .expect_err("the fake refuses the commit");
    assert!(
        failed_at(&err, "commit"),
        "the build should report the commit's failure, got {err}"
    );
    expect_refusals_spent(journal, "rm", &token);

    let (_, from) = invocation(journal, "from", &["outrig-label-", token.as_str()]).await;
    let builder = flag_value(&from, "--name");
    expect_removed(journal, &builder).await;
}

/// Issue #393: two sessions that miss the cache for the same tag at once
/// both build and both reach the commit. `buildah commit` over an existing
/// tag re-points it rather than refusing, so the loser would otherwise
/// overwrite the winner's image, leaving the winner's former image dangling.
///
/// Simulated here by marking `final_tag` cached in the fake's `buildah
/// images` the moment this build's working container is probed, which is
/// exactly what a concurrent winner finishing first looks like from this
/// side. The losing build still succeeds -- the caller asked for an image at
/// `final_tag`, and the race's winner left one there -- but its own working
/// container is discarded, unreleased, rather than committed over it.
#[tokio::test]
async fn a_build_that_loses_the_commit_race_discards_its_own_container() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("commit-race");
    return_immediately_for(journal, "build", &token);
    return_immediately_for(journal, "from", &token);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    mark_cached_for(journal, &final_tag);

    outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false)
        .await
        .expect("a lost commit race is not a build failure");

    assert!(
        invocations(journal)
            .iter()
            .all(|(_, argv)| !(verb_of(argv) == "commit" && argv.contains(&token))),
        "the re-probe should have skipped the commit entirely"
    );

    let (_, from) = invocation(journal, "from", &["outrig-label-", token.as_str()]).await;
    let builder = flag_value(&from, "--name");
    expect_removed(journal, &builder).await;
}

/// Issue #393 follow-up: `--no-cache` (`no_cache = true`) must still commit
/// over an existing tag rather than silently keeping it. The pre-commit
/// re-probe exists to let an ordinary race's loser discard its own redundant
/// build; a *forced* rebuild is not a race loser, and skipping the commit for
/// it would mean `outrig build --no-cache` (or any `no_cache` library caller)
/// reports success while leaving the stale image in place -- exactly the
/// staleness a forced rebuild exists to clear.
#[tokio::test]
async fn a_forced_rebuild_commits_over_an_existing_tag() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("forced-rebuild");
    return_immediately_for(journal, "build", &token);
    return_immediately_for(journal, "from", &token);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    // Mark the tag cached, the same shape a race's winner (or a stale local
    // tag `--no-cache` is meant to replace) would leave behind.
    mark_cached_for(journal, &final_tag);

    outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, true)
        .await
        .expect("a forced rebuild still succeeds despite the existing tag");

    invocation(journal, "commit", &[token.as_str()]).await;
}

/// Issue #728: a commit containers/storage refuses because the layer it reused
/// was removed under it is tried again, and the build succeeds.
///
/// The race is another process's: a concurrent build committing identical
/// content puts the layer this one reuses in the store, and the temporary-tag
/// removal ending that build takes it away between this commit's lookup and the
/// image record naming it. It is self-clearing -- the layer is gone, so the next
/// attempt creates its own -- which is why a retry is the whole fix. The fake
/// stands in for the other build by failing the commit once with buildah's own
/// text for it.
#[tokio::test]
async fn a_commit_that_lost_its_layer_is_committed_again() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("lost-layer");
    return_immediately_for(journal, "build", &token);
    return_immediately_for(journal, "from", &token);
    lose_layer_for(journal, "commit", &token, 1);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false)
        .await
        .expect("a layer another build took is not this build's failure");

    expect_layer_losses_spent(journal, "commit", &token);
    assert_eq!(
        invocations_of(journal, "commit", &token),
        2,
        "the commit should have been issued once more, not {:?}",
        invocations(journal)
    );
}

/// A retry looks again before it commits: #393's race can be won by somebody
/// else *during* #728's backoff, and a retry that did not re-probe would
/// re-point the tag over the winner's image -- the exact overwrite the probe
/// before the first attempt exists to prevent.
///
/// The fake marks the tag cached as the first commit runs, which is what a
/// concurrent winner finishing inside this build's backoff looks like from
/// here. The build still succeeds, no second commit is issued, and the working
/// container no commit took is removed.
#[tokio::test]
async fn a_retried_commit_looks_again_before_it_overwrites_a_winner() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("lost-layer-raced");
    return_immediately_for(journal, "build", &token);
    return_immediately_for(journal, "from", &token);
    lose_layer_for(journal, "commit", &token, 1);
    mark_cached_when(journal, "commit", &token);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false)
        .await
        .expect("a lost commit race is not a build failure");

    expect_layer_losses_spent(journal, "commit", &token);
    assert_eq!(
        invocations_of(journal, "commit", &token),
        1,
        "the retry should have re-probed and skipped the commit, not {:?}",
        invocations(journal)
    );

    let (_, from) = invocation(journal, "from", &["outrig-label-", token.as_str()]).await;
    let builder = flag_value(&from, "--name");
    expect_removed(journal, &builder).await;
}

/// A forced rebuild keeps committing across a retry: the re-probe is skipped
/// for it before the first attempt (#393) and must stay skipped for the ones
/// after, or `--no-cache` would quietly keep the stale image a concurrent
/// winner left.
#[tokio::test]
async fn a_forced_rebuild_still_commits_after_a_lost_layer() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("forced-lost-layer");
    return_immediately_for(journal, "build", &token);
    return_immediately_for(journal, "from", &token);
    lose_layer_for(journal, "commit", &token, 1);
    mark_cached_when(journal, "commit", &token);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, true)
        .await
        .expect("a forced rebuild commits whatever is at the tag");

    expect_layer_losses_spent(journal, "commit", &token);
    assert_eq!(
        invocations_of(journal, "commit", &token),
        2,
        "the forced rebuild should have committed on its retry, not {:?}",
        invocations(journal)
    );
}

/// The retries are finite: a store that keeps refusing the commit is not one
/// more attempts will fix, and the build reports the commit's failure as it
/// always did -- with its working container removed behind it, which is the
/// path that owes one.
#[tokio::test]
async fn a_commit_that_keeps_losing_its_layer_still_fails_the_build() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("lost-layer-always");
    return_immediately_for(journal, "build", &token);
    return_immediately_for(journal, "from", &token);
    lose_layer_for(journal, "commit", &token, 100);

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let err = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false)
        .await
        .expect_err("the fake never lets the commit through");
    assert!(
        failed_at(&err, "commit"),
        "the build should report the commit's failure, got {err}"
    );
    assert_eq!(
        invocations_of(journal, "commit", &token),
        3,
        "the commit should have been tried three times, not {:?}",
        invocations(journal)
    );

    let (_, from) = invocation(journal, "from", &["outrig-label-", token.as_str()]).await;
    let builder = flag_value(&from, "--name");
    expect_removed(journal, &builder).await;
}

/// Issue #275: the temporary tag cannot go while the working container made
/// from it exists, so its removal waits for the container's however long that
/// takes, instead of spending its own retries first.
///
/// The `rm` is refused twice and takes 300 ms an attempt, which outlasts the
/// ~0.9 s a lone `rmi` reissue is given.
#[tokio::test]
async fn a_temp_tag_removal_waits_for_the_working_container_removal() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("tag-after-builder");
    return_immediately_for(journal, "build", &token);
    return_immediately_for(journal, "from", &token);
    refuse_for(journal, "commit", &token, 1);
    refuse_for(journal, "rm", &token, 2);
    slow_for(journal, "rm", &token, "0.3");

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let err = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false)
        .await
        .expect_err("the fake refuses the commit");
    assert!(
        failed_at(&err, "commit"),
        "the build should report the commit's failure, got {err}"
    );

    let (_, argv) = invocation(journal, "build", &[token.as_str()]).await;
    let temp_tag = flag_value(&argv, "--tag");
    // Already gone when the call returns: a CLI exits on the error, and a
    // background reaper would go with it.
    assert!(
        was_removed(journal, &temp_tag),
        "the temp tag outlived the build call; removals seen: {:?}",
        removals(journal)
    );
    expect_refusals_spent(journal, "rm", &token);
}

/// Issue #633: a build canceled while its working container exists still
/// removes the temporary tag, however long the container's removal takes.
///
/// The cancellation lands in `buildah from`, so both the working container's
/// guard and the tag's are armed and drop together. Dropped separately they
/// run side by side, and the `rmi` -- refused as in use while the container
/// exists -- spends its ~0.9 s of retries against an `rm` that is refused
/// twice and takes 500 ms an attempt. Chained, the `rmi` starts after the `rm`
/// is done, and the container's removal is what the fake's in-use refusal
/// holds the tag's behind.
#[tokio::test]
async fn a_canceled_build_removes_its_tag_after_a_slow_working_container_removal() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let token = unique_name("cancel-chain");
    return_immediately_for(journal, "build", &token);
    refuse_for(journal, "rm", &token, 2);
    slow_for(journal, "rm", &token, "0.5");

    let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let build = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false);
    let mut build = Box::pin(build);

    let from = ["outrig-label-", token.as_str()];
    let (client, from_argv) = tokio::select! {
        _ = &mut build => panic!("the fake `buildah from` should not have returned"),
        found = invocation(journal, "from", &from) => found,
    };
    let builder = flag_value(&from_argv, "--name");
    // The parent stays alive, so the reaper runs what the drop detaches.
    drop(build);
    expect_gone(client).await;

    let (_, build_argv) = invocation(journal, "build", &[token.as_str()]).await;
    let temp_tag = flag_value(&build_argv, "--tag");
    expect_removed(journal, &builder).await;
    expect_removed(journal, &temp_tag).await;
    expect_refusals_spent(journal, "rm", &token);
}

/// Issue #916: retries must belong to the detached process, not the CLI's
/// reaper thread. Re-exec this test as a CLI that exits immediately on cancel;
/// only the outer test survives long enough to observe the removals.
#[tokio::test]
async fn a_canceled_build_retries_its_cleanup_after_the_process_exits() {
    const CHILD: &str = "OUTRIG_TEST_EXITING_BUILD";
    if let Some(token) = std::env::var_os(CHILD) {
        // Inherit the parent's fake and journal, rather than making a new one.
        let token = token.into_string().expect("token");
        let journal = PathBuf::from(std::env::var_os("OUTRIG_FAKE_JOURNAL").expect("journal"));
        let context = tempfile::tempdir().expect("tempdir");
        std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n")
            .expect("write Dockerfile");
        let cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
        let final_tag = keyed_tag(&token, &cfg, context.path()).await;
        let build = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false);
        let mut build = Box::pin(build);
        let from = ["outrig-label-", token.as_str()];
        tokio::select! {
            _ = &mut build => panic!("the fake `buildah from` should not have returned"),
            _ = invocation(&journal, "from", &from) => {},
        }
        drop(build);
        std::process::exit(0);
    }

    let journal = fake_runtime();
    let token = unique_name("exit-chain");
    return_immediately_for(journal, "build", &token);
    refuse_for(journal, "rm", &token, 1);
    refuse_for(journal, "rmi", &token, 1);
    let mut child = tokio::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "a_canceled_build_retries_its_cleanup_after_the_process_exits",
            "--nocapture",
        ])
        .env(CHILD, &token)
        .kill_on_drop(true)
        .spawn()
        .expect("spawn exiting CLI");
    let status = tokio::time::timeout(CEILING, child.wait())
        .await
        .expect("CLI exits promptly")
        .expect("wait for CLI");
    assert!(status.success(), "child test failed: {status}");

    let (_, from_argv) = invocation(journal, "from", &["outrig-label-", token.as_str()]).await;
    let builder = flag_value(&from_argv, "--name");
    let (_, build_argv) = invocation(journal, "build", &[token.as_str()]).await;
    let temp_tag = flag_value(&build_argv, "--tag");
    expect_removed(journal, &builder).await;
    expect_removed(journal, &temp_tag).await;
    expect_refusals_spent(journal, "rm", &token);
    expect_refusals_spent(journal, "rmi", &token);
}

/// A tag the build never created is not removed again.
///
/// Every build that fails before tagging reaches the `rmi` of a tag that does
/// not exist, and buildah answers it with exit 125 like any other failure.
/// Read as one, it would cost each failed build a round of detached retries.
/// The tag a successful build's removal took is covered with the rest of that
/// path, in `a_successful_standalone_build_names_the_image_the_caller_asked_for`.
#[tokio::test]
async fn a_temp_tag_that_was_never_created_is_not_reissued() {
    let journal = fake_runtime();
    let token = unique_name("absent-tag");
    refuse_for(journal, "build", &token, 1);
    report_absent_for(journal, &token);

    let err = standalone_build(&token)
        .await
        .expect_err("the fake refuses the build");
    assert!(
        failed_at(&err, "build"),
        "the build should report its own failure, got {err}"
    );
    expect_rmis(journal, &token, 1, SETTLE).await;
}

/// A tag buildah never lets go of is given up on, on the guard's schedule and
/// no other.
///
/// Four removals in all: the awaited one, then the guard's reissue and the two
/// retries `supervise::CLEANUP_RETRIES` allows it. The settle runs past the
/// 1 s backoff a further retry would have waited out, so "no more" is
/// observed rather than assumed.
#[tokio::test]
async fn a_temp_tag_removal_that_keeps_failing_is_abandoned() {
    let journal = fake_runtime();
    let token = unique_name("stuck-tag");
    return_immediately_for(journal, "build", &token);
    refuse_for(journal, "rmi", &token, 100);

    standalone_build(&token)
        .await
        .expect("a refused cleanup must not fail a build that worked");
    expect_rmis(journal, &token, 4, Duration::from_millis(1200)).await;
}

/// Issue #324: a build-arg resolved from a `${VAR}` reference reaches buildah
/// by name, and a failed build reports it as the reference.
///
/// The journal holds the argv the fake was actually given, which is what
/// `/proc/<pid>/cmdline` shows every local user while a real build runs. The
/// error is what `outrig build` prints with no flag at all, so in CI it is the
/// job log.
#[tokio::test]
async fn a_failed_build_reports_a_referenced_build_arg_by_name() {
    let journal = fake_runtime();
    let context = tempfile::tempdir().expect("tempdir");
    std::fs::write(context.path().join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");

    let var = "OUTRIG_TEST_CANCELLATION_BUILD_ARG_REF";
    let secret = "ghp_FAKE_SECRET_DO_NOT_USE_324";
    // SAFETY: edition 2024 marks `env::set_var` unsafe because of multi-thread
    // races; no other test reads or writes this name.
    unsafe { std::env::set_var(var, secret) };

    let token = unique_name("referenced-arg");
    refuse_for(journal, "build", &token, 1);

    let mut cfg = outrig::config::ImageConfig::from_dockerfile("Dockerfile", ".");
    *cfg.build_args_mut() = std::collections::BTreeMap::from([(
        "GH_TOKEN".to_string(),
        outrig::config::EnvValue::EnvRef(var.to_string()),
    )]);
    let final_tag = keyed_tag(&token, &cfg, context.path()).await;
    let err = outrig::image::build_image_for(&token, &cfg, context.path(), &final_tag, false)
        .await
        .expect_err("the fake refuses the build");

    assert!(failed_at(&err, "build"), "got {err}");
    let shown = err.to_string();
    assert!(shown.contains(&format!("GH_TOKEN=${{{var}}}")), "{shown}");
    assert!(!shown.contains(secret), "{shown}");

    let (_, argv) = invocation(journal, "build", &[token.as_str()]).await;
    assert!(argv.contains(" --build-arg GH_TOKEN "), "{argv}");
    assert!(!argv.contains(secret), "{argv}");
}

/// A create the fake podman refuses, for `TOKEN = "${var}"` resolved by
/// `resolve_mcp_env` and turned into options by `options`, which also gets the
/// container's name. The error `outrig` reports names the reference and not
/// the value, and so does the argv the fake was given -- the journal, which is
/// what `/proc/<pid>/cmdline` shows every local user while a real create runs.
async fn a_refused_create_names_a_referenced_env_not_its_value(
    var: &str,
    secret: &str,
    options: impl FnOnce(
        std::collections::BTreeMap<String, outrig::config::ResolvedEnvValue>,
        &str,
    ) -> ContainerCreateOptions,
) {
    let journal = fake_runtime();
    // SAFETY: edition 2024 marks `env::set_var` unsafe because of multi-thread
    // races; no other test reads or writes this name.
    unsafe { std::env::set_var(var, secret) };

    let name = unique_name("referenced-env");
    refuse_for(journal, "create", &name, 1);

    let env = outrig::resolve_mcp_env(
        "fetch",
        std::collections::BTreeMap::from([(
            "TOKEN".to_string(),
            outrig::config::EnvValue::EnvRef(var.to_string()),
        )]),
        &std::collections::BTreeMap::new(),
    )
    .expect("the variable is set");
    let err = Container::create_initialized(options(env, &name))
        .await
        .expect_err("the fake refuses the create");

    assert!(failed_at(&err, "create"), "got {err}");
    let shown = err.to_string();
    assert!(shown.contains(&format!("TOKEN=${{{var}}}")), "{shown}");
    assert!(!shown.contains(secret), "{shown}");

    let (_, argv) = invocation(journal, "create", &[name.as_str()]).await;
    assert!(argv.contains(" --env TOKEN "), "{argv}");
    assert!(!argv.contains(secret), "{argv}");
}

/// Issue #417: an MCP `env` value that `resolve_mcp_env` resolved from a
/// `${VAR}` reference reaches podman by name, and a failed create reports it
/// as the reference.
///
/// This is the composition a library caller writes. Before 0.3 the resolver
/// returned plain strings, which only fit `with_env`, and that passes and
/// shows each value as written.
#[tokio::test]
async fn a_failed_create_reports_a_referenced_mcp_env_by_name() {
    a_refused_create_names_a_referenced_env_not_its_value(
        "OUTRIG_TEST_CANCELLATION_MCP_ENV_REF",
        "s3cret-probe-value-417",
        |env, name| {
            ContainerCreateOptions::new(image(), ContainerLaunchSpec::default(), name)
                .with_resolved_env(env)
        },
    )
    .await;
}

/// Issue #476: an `env` copied from one options object into another keeps
/// the `${VAR}` reference its value was resolved from.
///
/// This is the composition a library caller writes to run a sidecar with the
/// environment an exec was built with. Held as plain strings, `env` copied
/// into `with_env` was passed on podman's command line and shown in the
/// error.
#[tokio::test]
async fn a_failed_create_reports_a_referenced_env_copied_from_exec_options_by_name() {
    a_refused_create_names_a_referenced_env_not_its_value(
        "OUTRIG_TEST_CANCELLATION_COPIED_ENV_REF",
        "s3cret-field-probe-476",
        |env, name| {
            let exec = ExecOptions::new().with_resolved_env(env);
            ContainerCreateOptions::new(image(), ContainerLaunchSpec::default(), name)
                .with_resolved_env(exec.env.clone())
        },
    )
    .await;
}
