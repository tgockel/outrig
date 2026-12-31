use super::*;

static LABELS: Labels = Labels {
    what: "test record",
    claimant: "test",
    warn: |_| {},
    error: |_| {},
};

async fn open(path: &Path, perm: Option<u32>) -> LineSink<&'static str> {
    LineSink::open(path, perm, QUEUE, &LABELS)
        .await
        .expect("open the sink")
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).expect("stat").permissions().mode() & 0o777
}

/// Checks concern the inode we opened, including its owner, not just its pathname.
#[test]
fn a_log_must_be_a_regular_file_owned_by_the_current_user() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("log.jsonl");
    std::fs::write(&path, b"").expect("create");
    let metadata = std::fs::metadata(&path).unwrap();
    let uid = nix::unistd::geteuid().as_raw();
    validate_log(&metadata, &path, uid).unwrap();
    let error = validate_log(&metadata, &path, uid.wrapping_add(1))
        .unwrap_err()
        .to_string();
    assert!(error.contains("owned by uid"), "{error}");
    let error = validate_log(&std::fs::metadata(dir.path()).unwrap(), dir.path(), uid)
        .unwrap_err()
        .to_string();
    assert!(error.contains("not a regular file"), "{error}");
}

#[tokio::test]
async fn a_symlink_is_refused_without_touching_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    std::fs::write(&target, b"keep").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let path = dir.path().join("events.jsonl");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(
        LineSink::<()>::open(&path, Some(0o600), QUEUE, &LABELS)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    assert_eq!(mode(&target), 0o644);
    std::fs::remove_file(&target).unwrap();
    assert!(
        LineSink::<()>::open(&path, Some(0o600), QUEUE, &LABELS)
            .await
            .is_err()
    );
    assert!(
        !target.exists(),
        "a dangling link must not create its target"
    );
}

#[tokio::test]
async fn a_fifo_is_refused_without_a_reader_and_with_one() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    nix::unistd::mkfifo(
        &path,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    for reader in [false, true] {
        let _reader = reader.then(|| {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .unwrap()
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            LineSink::<()>::open(&path, Some(0o600), QUEUE, &LABELS),
        )
        .await
        .expect("opening a FIFO must not wait for a reader");
        assert!(result.is_err(), "no writer may be started for a FIFO");
    }
}

#[tokio::test]
async fn a_device_is_not_a_log() {
    assert!(
        LineSink::<()>::open(Path::new("/dev/full"), Some(0o600), QUEUE, &LABELS)
            .await
            .is_err()
    );
}

/// A mode asked for is the mode the file has, whatever the umask, and
/// whatever mode a file already there had.
#[tokio::test]
async fn a_file_gets_the_mode_it_was_opened_with() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fresh = dir.path().join("fresh.jsonl");
    let mut sink = open(&fresh, Some(0o600)).await;
    sink.close().await;
    assert_eq!(mode(&fresh), 0o600, "a file it creates");

    let existing = dir.path().join("existing.jsonl");
    std::fs::write(&existing, b"").expect("create");
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    let mut sink = open(&existing, Some(0o600)).await;
    sink.close().await;
    assert_eq!(mode(&existing), 0o600, "and one that was there, narrowed");

    let untouched = dir.path().join("untouched.jsonl");
    std::fs::write(&untouched, b"").expect("create");
    std::fs::set_permissions(&untouched, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    let mut sink = open(&untouched, None).await;
    sink.close().await;
    assert_eq!(
        mode(&untouched),
        0o644,
        "and none asked for changes nothing"
    );
}

/// The words a refusal uses are the caller's: a second writer is told whose
/// log it is.
#[tokio::test]
async fn a_second_writer_is_refused_in_the_logs_own_words() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("log.jsonl");
    let _first = open(&path, None).await;
    let refused = LineSink::<&'static str>::open(&path, None, QUEUE, &LABELS)
        .await
        .expect_err("one writer owns it")
        .to_string();
    assert!(
        refused.contains("the test record log") && refused.contains("another test ("),
        "{refused}"
    );
}

/// What `write` returns after is in the file; what `enqueue` returns after
/// is queued, and answered once it is.
#[tokio::test]
async fn a_record_is_in_the_file_once_it_is_answered() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("log.jsonl");
    let mut sink = open(&path, None).await;

    sink.write("a", b"{\"n\":1}\n".to_vec())
        .await
        .expect("written");
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "{\"n\":1}\n");

    let answered = sink
        .enqueue("b", b"{\"n\":2}\n".to_vec())
        .await
        .expect("queued");
    answered.await.expect("answered");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "{\"n\":1}\n{\"n\":2}\n"
    );

    assert!(sink.close().await.is_none(), "it finishes");
    assert!(sink.take_every_loss().is_empty(), "having lost nothing");
}

/// A failed append is a loss filed under the record's owner, with what broke
/// it, and once the rollback cannot be proved, what that did to the file.
#[tokio::test]
async fn a_loss_is_its_owners_with_its_cause_and_its_integrity() {
    let sink = LineSink::failing(&LABELS);
    sink.write("a", b"{}\n".to_vec()).await.expect("answered");
    sink.write("a", b"{}\n".to_vec()).await.expect("answered");
    sink.write("b", b"{}\n".to_vec()).await.expect("answered");

    let Loss {
        records,
        source,
        integrity,
    } = sink.take_loss(&"a").expect("a's loss");
    assert_eq!(records, 2);
    assert!(
        source.to_string().contains("space") || source.to_string().contains("full"),
        "{source}"
    );
    assert!(integrity.is_some(), "the rollback could not be proved");
    assert!(sink.take_loss(&"a").is_none(), "taken once");
    let rest: Vec<_> = sink
        .take_every_loss()
        .into_iter()
        .map(|(who, loss)| (who, loss.records))
        .collect();
    assert_eq!(rest, [("b", 1)]);
}

/// A write the runtime's blocking pool refuses because it is shutting down is
/// a write failure like any other -- not a panic on a worker thread. This is
/// tokio-rs/tokio#8182's trigger reproduced directly: `shutdown_background`
/// tears the pool down without waiting, and `handle.enter()` lets a future
/// still be polled by hand afterward, the only way to observe what
/// `spawn_blocking` does once nothing is left to run it. A `#[tokio::test]`
/// runtime cannot reach this shape -- it cannot be shut down out from under
/// the test that is still running on it -- so this drives `write_lines` with
/// a borrowed `Waker` instead of a second runtime driving it as a task.
#[test]
fn a_write_refused_by_a_shutting_down_runtime_is_reported_not_panicked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("log.jsonl");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("create the log");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let handle = rt.handle().clone();
    rt.shutdown_background();
    let _guard = handle.enter();

    // The sink only lends its accounting: the writer reads its own queue.
    let (unused, _) = mpsc::channel(1);
    let sink = LineSink::queuing_to(unused, None, &LABELS);
    let (records, queue) = mpsc::channel(1);
    let (done, mut answered) = oneshot::channel();
    records
        .try_send(Job::Record {
            who: "a",
            line: b"{}\n".to_vec(),
            done,
        })
        .expect("the channel has room for one, synchronously");
    // Nothing else is ever queued, so the writer's next `recv` sees the
    // channel closed once this record is dealt with and the loop ends.
    drop(records);

    let mut writer = std::pin::pin!(write_lines(file, queue, sink.clone_parts()));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    // Driven by hand rather than awaited: there is no executor left to hand
    // this to, and that absence is the point. A bound here is a failing test,
    // not impatience -- a writer that is actually stuck leaves
    // `Poll::Pending` forever, and spinning on that silently would only hide
    // it.
    let mut polls = 0;
    while std::future::Future::poll(writer.as_mut(), &mut cx).is_pending() {
        polls += 1;
        assert!(
            polls < 10_000,
            "the writer never finished with its one record"
        );
    }

    let lost = sink
        .take_loss(&"a")
        .map(|loss| (loss.records, loss.integrity.is_some()));
    assert_eq!(
        lost,
        Some((1, true)),
        "a refused spawn is a write failure, reported like any other, and the file is lost with it"
    );
    assert!(
        answered.try_recv().is_ok(),
        "the producer waiting on `done` is still answered, not left hanging"
    );
}

/// A writer that will not stop is stopped at the deadline, and what it had
/// taken and not answered for is counted, by owner, with the file's integrity
/// in doubt.
#[tokio::test(start_paused = true)]
async fn a_writer_stopped_at_its_deadline_reports_what_it_held() {
    let (records, _queue) = mpsc::channel(QUEUE);
    let mut sink =
        LineSink::queuing_to(records, Some(tokio::spawn(std::future::pending())), &LABELS);
    for who in ["a", "a", "b"] {
        let _answered = sink.enqueue(who, b"{}\n".to_vec()).await.expect("queued");
    }

    let started = tokio::time::Instant::now();
    let closed = sink.close().await.expect("a writer that will not stop");
    assert!(closed.to_string().contains("unaccounted"), "{closed}");
    assert_eq!(
        started.elapsed(),
        SHUTDOWN_GRACE,
        "and not a moment past it"
    );

    let counted: Vec<_> = sink
        .take_every_loss()
        .into_iter()
        .map(|(who, loss)| (who, loss.records, loss.integrity.is_some()))
        .collect();
    assert_eq!(counted, [("a", 2, true), ("b", 1, true)]);
}

/// A record offered without waiting is queued while there is room, and lost
/// -- counted as its owner's, with why -- once there is none; a caller that
/// waits for room is held until the writer catches up.
#[tokio::test]
async fn a_full_queue_counts_what_it_cannot_take_and_holds_who_waits() {
    let (records, mut queue) = mpsc::channel(2);
    let sink = LineSink::queuing_to(records, None, &LABELS);
    let room = sink.room();
    for n in 0..3 {
        let queued = sink.try_enqueue("a", format!("{n}\n").into_bytes(), || "full".to_string());
        assert_eq!(queued, n < 2, "record {n}");
    }
    let lost = sink.take_loss(&"a").expect("one lost");
    assert_eq!(
        (lost.records, lost.source.to_string()),
        (1, "full".to_string())
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), room.below(2))
            .await
            .is_err(),
        "two held is not below two"
    );

    // What a writer does with one: takes it, and answers for it.
    let Some(Job::Record { who, .. }) = queue.recv().await else {
        panic!("a record");
    };
    LineSink::leave_pending(&sink.pending, &who);
    sink.freed.notify_waiters();
    within(room.below(2)).await;
}

async fn within<F: std::future::Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), f)
        .await
        .expect("in time")
}

/// A nonblocking observer counts refused handoffs even after the writer has
/// stopped, not only while its queue is full. The two closed-sender forms
/// occur before and after LineSink::close takes away the sender.
#[tokio::test]
async fn nonblocking_records_refused_by_a_closed_writer_are_counted_once() {
    let (records, queue) = mpsc::channel(1);
    let mut sink = LineSink::queuing_to(records, None, &LABELS);
    drop(queue);
    for sender_present in [true, false] {
        if !sender_present {
            sink.records = None;
        }
        assert!(!sink.try_enqueue("a", b"observation\n".to_vec(), || "full".into()));
        let lost = sink.take_loss(&"a").expect("one refused observation");
        assert_eq!(lost.records, 1);
        assert!(lost.source.to_string().contains("writer has stopped"));
        assert!(sink.take_loss(&"a").is_none());
    }
}
