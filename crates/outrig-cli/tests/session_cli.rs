//! Integration tests for `outrig_cli::cli::ls`, `outrig_cli::cli::logs`, and
//! `outrig_cli::cli::discard`. Each test owns its own tempdir as the session
//! root, builds sessions on disk via `SessionStore`, and drives the inner
//! `execute_with` form of each command through `tokio::io::duplex` halves.
//!
//! No podman dependency: the discard tests inject their own running-check
//! closure. The `run --session-dir` tests go through the binary instead, with
//! `podman` and `buildah` stubbed out (`common::run_outrig`).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use clap::Parser;
use outrig_cli::cli::build_containers::BuildContainer;
use outrig_cli::cli::clean::Kept;
use outrig_cli::cli::{clean, discard, logs, ls};
use outrig_cli::session::{Session, SessionId, SessionStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

mod common;
use common::{
    GLOBAL_WITH_MODEL, as_legacy_image_key, assert_only_user_files_left, drop_image_tag,
    run_outrig, sample_session, write_outrig_entries, write_raw_session, write_user_files,
};

async fn drain<R: AsyncReadExt + Unpin>(mut r: R) -> String {
    let mut buf = Vec::new();
    let _ = r.read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// The display column each cell of a rendered `ls` row starts in, and -- for a
/// symlinked row -- the column its `-> <target>` suffix starts in.
///
/// Cells are separated by at least the two spaces `render_table` writes
/// between them, and no cell it lays out holds two spaces of its own, so a run
/// of two or more ends one. The link target is the exception: it is a path,
/// which may hold anything a filesystem allows, two consecutive spaces
/// included -- a `TMPDIR` that holds a pair would otherwise read as another
/// cell boundary here. So the scan stops at the arrow, and the target is one
/// cell however it is spelled.
///
/// Counted in display columns rather than `char`s, since that is the unit the
/// reader's alignment is in and the unit a CJK cell differs from its `char`
/// count in. The width rules this needs are only the East Asian ones
/// (`width 2`), so it reimplements that much rather than giving the test crate
/// its own `unicode-width` dependency -- and reimplementing it keeps the
/// assertion independent of the table the code under test measures with.
fn cell_columns(line: &str) -> Vec<usize> {
    let wide = |c: char| {
        ('\u{1100}'..='\u{115F}').contains(&c)
            || ('\u{2E80}'..='\u{A4CF}').contains(&c)
            || ('\u{AC00}'..='\u{D7A3}').contains(&c)
            || ('\u{F900}'..='\u{FAFF}').contains(&c)
            || ('\u{FF00}'..='\u{FF60}').contains(&c)
            || ('\u{FFE0}'..='\u{FFE6}').contains(&c)
    };
    // Split at the separator before the arrow, so the scan below sees only
    // cells the table laid out and never the target's own spacing.
    let (head, linked) = match line.find("  -> ") {
        Some(at) => (&line[..at], true),
        None => (line, false),
    };
    let mut cols = vec![0];
    let mut col = 0;
    let mut spaces = 0;
    for c in head.chars() {
        if c == ' ' {
            spaces += 1;
        } else {
            if spaces >= 2 {
                cols.push(col);
            }
            spaces = 0;
        }
        col += if wide(c) { 2 } else { 1 };
    }
    if linked {
        // `col` is the display width of `head`, and the arrow follows the
        // two-space separator that `find` matched.
        cols.push(col + 2);
    }
    cols
}

// -------- ls --------

#[tokio::test]
async fn ls_lists_newest_first() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());

    for sid_s in ["20260430T091203-44d2", "20260501T134412-3f2a"] {
        let sid = SessionId(sid_s.into());
        let mut s = sample_session(&sid);
        store.create(&sid, None, &mut s).expect("create");
    }

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    let rc = ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);
    assert_eq!(rc, 0);

    let out = drain(stdout_r).await;
    let p_new = out.find("20260501T134412-3f2a").expect("newer present");
    let p_old = out.find("20260430T091203-44d2").expect("older present");
    assert!(p_new < p_old, "newer should come first; got\n{out}");
    assert!(out.contains("ID"));
    assert!(out.contains("STARTED"));
    assert!(out.contains("DURATION"));
    assert!(out.contains("IMAGE"));
    assert!(out.contains("EXIT"));
}

/// The IMAGE column for the two shapes a record can take after the rename: a
/// legacy record keeps its value via the alias, and one with no image config
/// at all degrades to `-` rather than failing. Asserted from a single table so
/// the two cells are compared against the same rendering.
#[tokio::test]
async fn ls_renders_image_column_for_legacy_and_absent_records() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());

    let legacy = SessionId("20260501T134412-3f2a".into());
    write_raw_session(root.path(), &legacy, as_legacy_image_key);

    let absent = SessionId("20260430T091203-44d2".into());
    write_raw_session(root.path(), &absent, |v| {
        v.as_object_mut()
            .expect("object")
            .remove("image_config_name");
    });

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, stderr_r) = duplex(4096);
    let rc = ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);
    assert_eq!(rc, 0);

    let out = drain(stdout_r).await;
    let legacy_row = out
        .lines()
        .find(|l| l.contains(legacy.as_str()))
        .expect("legacy row");
    assert!(
        legacy_row.contains("coding"),
        "the alias should recover IMAGE; got {legacy_row:?}"
    );
    let absent_row = out
        .lines()
        .find(|l| l.contains(absent.as_str()))
        .expect("absent row");
    assert!(
        absent_row.contains(" -  "),
        "an absent image config should render `-`; got {absent_row:?}"
    );
    assert!(
        drain(stderr_r).await.is_empty(),
        "neither shape is a skip -- both parsed"
    );
}

/// Column widths are display widths: neither byte counts nor `char` counts.
/// An image-config name is the key of an `[images.<name>]` block, which for an
/// `image-name` config is only a label held to no grammar -- so it can be any
/// UTF-8 the user wrote.
///
/// `"日本語"` is three characters in nine bytes that occupy six columns, so it
/// separates all three measures, and it is the longest IMAGE cell, so it is
/// the one that sets the column. Measuring it in bytes made the column nine
/// wide and then padded it by `char`s to nine, pushing this row six columns
/// past every other (#371); measuring it in `char`s moves the same row the
/// other way. Only measuring and padding in display columns lines them up.
#[tokio::test]
async fn ls_aligns_columns_around_a_non_ascii_image_name() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());

    for (sid_s, image) in [
        ("20260430T091203-44d2", "日本語"),
        ("20260501T134412-3f2a", "web"),
    ] {
        let sid = SessionId(sid_s.into());
        let mut s = sample_session(&sid);
        s.image_config_name = Some(image.to_string());
        s.ended_at = Some(s.started_at + Duration::from_secs(90));
        s.exit_code = Some(0);
        store.create(&sid, None, &mut s).expect("create");
    }

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    let rc = ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);
    assert_eq!(rc, 0);

    let out = drain(stdout_r).await;
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "a header and two rows; got\n{out}");
    let exits: Vec<usize> = lines
        .iter()
        .map(|l| {
            let cols = cell_columns(l);
            assert_eq!(cols.len(), 5, "five columns in {l:?}");
            cols[4]
        })
        .collect();
    assert!(
        exits.iter().all(|c| *c == exits[0]),
        "every EXIT cell should start in the same column; got\n{out}"
    );
}

/// The `-> <target>` of a symlinked row sits past a padded EXIT cell, so the
/// targets line up under each other as the columns before them do.
///
/// The target directories hold two consecutive spaces in their names, which a
/// filesystem allows and `--session-dir` therefore accepts. Nothing in the
/// table's own spacing may be inferred from inside them: a reader locates the
/// arrow and so must `cell_columns`, or a `TMPDIR` of such a name would fail
/// this test for a table that is lined up correctly.
#[tokio::test]
async fn ls_aligns_the_link_targets_of_symlinked_rows() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());

    let targets = tempfile::tempdir().expect("tempdir targets");
    // The exit codes differ in width, so only padding the EXIT cell can line
    // the two targets up.
    for (sid_s, image, exit, dir) in [
        ("20260430T091203-44d2", "日本語", 0, "two  spaces"),
        ("20260501T134412-3f2a", "web", 130, "and  two  more"),
    ] {
        let sid = SessionId(sid_s.into());
        let mut s = sample_session(&sid);
        s.image_config_name = Some(image.to_string());
        s.exit_code = Some(exit);
        store
            .create(&sid, Some(&targets.path().join(dir)), &mut s)
            .expect("create");
    }

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    let rc = ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);
    assert_eq!(rc, 0);

    let out = drain(stdout_r).await;
    let arrows: Vec<usize> = out
        .lines()
        .filter(|l| l.contains("-> "))
        .map(|l| {
            let cols = cell_columns(l);
            assert_eq!(cols.len(), 6, "the target is a sixth column in {l:?}");
            cols[5]
        })
        .collect();
    assert_eq!(arrows.len(), 2, "both rows are symlinked; got\n{out}");
    assert_eq!(
        arrows[0], arrows[1],
        "both link targets should start in the same column; got\n{out}"
    );
    assert!(
        out.contains("two  spaces") && out.contains("and  two  more"),
        "the targets should render whole, spaces included; got\n{out}"
    );
}

/// The bug that prompted this: one record `ls` can't parse used to abort the
/// whole listing. It must now cost only that row, and say so on stderr.
#[tokio::test]
async fn ls_warns_and_continues_on_unparseable_record() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());

    let good = SessionId("20260501T134412-3f2a".into());
    let mut s = sample_session(&good);
    store.create(&good, None, &mut s).expect("create");

    let bad = SessionId("20260430T091203-44d2".into());
    write_raw_session(root.path(), &bad, drop_image_tag);

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, stderr_r) = duplex(4096);
    let rc = ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls must not fail on one bad record");
    drop(sw);
    drop(ew);
    assert_eq!(rc, 0);

    let out = drain(stdout_r).await;
    assert!(
        out.contains(good.as_str()),
        "good row should list; got\n{out}"
    );
    assert!(
        !out.contains(bad.as_str()),
        "bad row should not list; got\n{out}"
    );

    let err = drain(stderr_r).await;
    assert!(
        err.contains("[outrig] skipping") && err.contains(bad.as_str()),
        "stderr should name the skipped entry; got\n{err}"
    );
    assert!(err.contains("image_tag"), "and the reason; got\n{err}");
}

/// A root where nothing parsed is not an empty root. Reporting "no sessions"
/// there would hide every record behind a message that reads like success.
#[tokio::test]
async fn ls_distinguishes_all_skipped_from_empty_root() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let bad = SessionId("20260430T091203-44d2".into());
    write_raw_session(root.path(), &bad, drop_image_tag);

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, stderr_r) = duplex(4096);
    let rc = ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);
    // The root itself read fine; only its records didn't.
    assert_eq!(rc, 0);
    assert!(drain(stdout_r).await.is_empty(), "no table without rows");

    let err = drain(stderr_r).await;
    assert!(
        err.contains("no readable sessions (1 skipped)"),
        "stderr should not claim the root is empty; got\n{err}"
    );
    assert!(!err.contains("[outrig] no sessions"), "got\n{err}");
}

/// The other half of the skip contract: skipping covers reading and parsing a
/// `session.json`, not reaching the entry at all. A directory entry outrig
/// can't stat is still an error, so the docs must not promise a blanket exit 0.
#[tokio::test]
async fn ls_still_errors_when_an_entry_cannot_be_stat_ed() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    write_raw_session(root.path(), &sid, |_| {});

    // Listable but not traversable: read_dir sees the entry, stat on it fails.
    let restore = std::fs::metadata(root.path()).expect("meta").permissions();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o400)).expect("chmod");

    // root (and some filesystems) ignore the mode bits, which would make the
    // assertion below vacuous rather than wrong. Bail instead of failing.
    if std::fs::symlink_metadata(root.path().join(sid.as_str())).is_ok() {
        std::fs::set_permissions(root.path(), restore).expect("restore");
        eprintln!("skipping: permissions not enforced for this user");
        return;
    }

    let (mut sw, _stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    let result = ls::execute_with(&mut sw, &mut ew, &store).await;
    drop(sw);
    drop(ew);
    std::fs::set_permissions(root.path(), restore).expect("restore");

    let err = result.expect_err("an unstat-able entry is not a skip");
    assert!(
        err.to_string().contains("stat"),
        "should surface the stat failure; got: {err}"
    );
}

#[tokio::test]
async fn ls_marks_symlinked_with_target() {
    let root = tempfile::tempdir().expect("tempdir root");
    let explicit = tempfile::tempdir().expect("tempdir explicit");
    let store = SessionStore::new(root.path().to_path_buf());

    let sid_auto = SessionId("20260430T091203-44d2".into());
    store
        .create(&sid_auto, None, &mut sample_session(&sid_auto))
        .expect("auto");

    let sid_link = SessionId("20260501T141907-9b1c".into());
    store
        .create(
            &sid_link,
            Some(explicit.path()),
            &mut sample_session(&sid_link),
        )
        .expect("link");

    let (mut sw, stdout_r) = duplex(8192);
    let (mut ew, _stderr_r) = duplex(4096);
    ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);

    let out = drain(stdout_r).await;
    let canon = std::fs::canonicalize(explicit.path()).expect("canon");
    let needle = format!("-> {}", canon.display());
    assert!(out.contains(&needle), "expected {needle:?} in:\n{out}");
}

#[tokio::test]
async fn ls_running_session_renders_in_flight() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    // sample_session leaves ended_at + exit_code at None already.
    store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create");

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);

    let out = drain(stdout_r).await;
    let row = out
        .lines()
        .find(|l| l.contains(sid.as_str()))
        .expect("data row");
    // EXIT is the trailing field; running sessions render it as "-".
    assert!(
        row.trim_end().ends_with(" -") || row.trim_end().ends_with(" -  -> "),
        "expected trailing exit '-' in {row:?}"
    );
}

#[tokio::test]
async fn ls_empty_root_is_ok() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let (mut sw, _stdout_r) = duplex(4096);
    let (mut ew, stderr_r) = duplex(4096);
    ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);

    let err = drain(stderr_r).await;
    assert!(err.contains("no sessions"), "got stderr:\n{err}");
}

// -------- logs --------

fn write_log(dir: &std::path::Path, name: &str, content: &[u8]) -> PathBuf {
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let p = logs.join(name);
    std::fs::write(&p, content).expect("write log");
    p
}

#[tokio::test]
async fn logs_no_server_lists_files_with_sizes() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let mut s = sample_session(&sid);
    let dir = store.create(&sid, None, &mut s).expect("create").0;
    write_log(&dir, "fs.stderr", b"hello fs\n");
    write_log(&dir, "shell.stderr", &vec![b'x'; 1228]);

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, stderr_r) = duplex(4096);
    let rc = logs::execute_with(&mut sw, &mut ew, &dir.join("logs"), None, false)
        .await
        .expect("logs");
    drop(sw);
    drop(ew);
    assert_eq!(rc, 0);

    let out = drain(stdout_r).await;
    let err = drain(stderr_r).await;
    assert!(err.contains("logs in"), "stderr should announce dir: {err}");
    assert!(out.contains("fs"), "stdout should mention 'fs': {out}");
    assert!(
        out.contains("shell"),
        "stdout should mention 'shell': {out}"
    );
    assert!(out.contains("KiB"), "stdout should size-format: {out}");
    assert!(!out.contains("fs.stderr"), "should strip .stderr: {out}");
}

/// A subagent launched by another subagent writes its transcript into a
/// directory named for that parent, so the listing has to descend to show it,
/// at any depth.
#[tokio::test]
async fn logs_no_server_lists_nested_subagent_transcripts() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let mut s = sample_session(&sid);
    let dir = store.create(&sid, None, &mut s).expect("create").0;
    std::fs::create_dir_all(dir.join("logs/subagent-audit/subagent-audit")).expect("nested dirs");
    let names = [
        "subagent-audit.log",
        "subagent-audit/subagent-audit.log",
        "subagent-audit/subagent-audit/subagent-deep.log",
    ];
    for name in names {
        write_log(&dir, name, b"=== subagent ===\n");
    }

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    logs::execute_with(&mut sw, &mut ew, &dir.join("logs"), None, false)
        .await
        .expect("logs");
    drop(sw);
    drop(ew);

    let out = drain(stdout_r).await;
    let listed: Vec<&str> = out
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(listed, names, "got: {out}");
}

#[tokio::test]
async fn logs_with_server_cats_file() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let mut s = sample_session(&sid);
    let dir = store.create(&sid, None, &mut s).expect("create").0;
    let body = b"line one\nline two\n";
    write_log(&dir, "fs.stderr", body);

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    logs::execute_with(&mut sw, &mut ew, &dir.join("logs"), Some("fs"), false)
        .await
        .expect("logs");
    drop(sw);
    drop(ew);

    let out = drain(stdout_r).await;
    assert_eq!(out.as_bytes(), body);
}

#[tokio::test]
async fn logs_substring_resolves_uniquely() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    for sid_s in ["20260430T091203-44d2", "20260501T134412-3f2a"] {
        let sid = SessionId(sid_s.into());
        let dir = store
            .create(&sid, None, &mut sample_session(&sid))
            .expect("create")
            .0;
        write_log(&dir, "fs.stderr", format!("body {sid_s}\n").as_bytes());
    }

    let (dir, _) = outrig_cli::cli::resolve_session_arg(&store, "1344").expect("substring");
    let logs_dir = dir.join("logs");

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    logs::execute_with(&mut sw, &mut ew, &logs_dir, Some("fs"), false)
        .await
        .expect("logs");
    drop(sw);
    drop(ew);
    let out = drain(stdout_r).await;
    assert!(
        out.contains("20260501T134412-3f2a"),
        "expected unique match content: {out}"
    );
}

/// A legacy record can hold a path relative to the launch cwd, not this
/// process's cwd. Substring lookup must use the store's resolved directory
/// for both logs and discard's live-owner check (#976).
#[tokio::test]
async fn substring_lookup_uses_resolved_dir_for_logs_and_live_discard() {
    for linked in [false, true] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(tmp.path().join("store"));
        let sid = SessionId("20260501T134412-3f2a".into());
        let mut session = sample_session(&sid);
        let explicit = tmp.path().join("explicit");
        let (dir, owner) = store
            .create(&sid, linked.then_some(explicit.as_path()), &mut session)
            .expect("create");
        let _owner = owner.expect("live owner lock");
        session.session_dir = PathBuf::from("missing-launch-cwd").join(sid.as_str());
        assert!(!session.session_dir.exists());
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_vec(&session).expect("serialize"),
        )
        .expect("write stale record");
        write_log(&dir, "fs.stderr", b"live log\n");

        let (resolved, _) =
            outrig_cli::cli::resolve_session_arg(&store, "1344").expect("substring logs lookup");
        assert_eq!(resolved, dir);
        let (mut sw, stdout_r) = duplex(4096);
        let (mut ew, _stderr_r) = duplex(4096);
        logs::execute_with(&mut sw, &mut ew, &resolved.join("logs"), Some("fs"), false)
            .await
            .expect("logs");
        drop(sw);
        assert_eq!(drain(stdout_r).await, "live log\n");

        let (mut ew, _stderr_r) = duplex(4096);
        let stdin = tokio::io::BufReader::new(tokio::io::empty());
        let args = args_for_id("1344", true);
        let err = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
            .await
            .expect_err("live session must not be discarded via substring");
        assert!(err.to_string().contains("still running"), "{err}");
        assert!(
            err.to_string().contains(&dir.display().to_string()),
            "{err}"
        );
        assert!(dir.join("session.json").exists());
        assert_eq!(
            std::fs::read(dir.join("logs/fs.stderr")).unwrap(),
            b"live log\n"
        );
        assert!(store.symlink_path(&sid).exists());
    }
}

/// An entry that exists but can't be parsed must not be reported as absent --
/// "no session matching" sends the user looking for a record that is right
/// there on disk. Before the listing learned to skip, the parse error at least
/// reached them.
#[tokio::test]
async fn logs_reports_unreadable_record_rather_than_not_found() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let bad = SessionId("20260430T091203-44d2".into());
    write_raw_session(root.path(), &bad, drop_image_tag);

    let err = outrig_cli::cli::resolve_session_arg(&store, "0430")
        .expect_err("an unreadable record is not a clean miss");
    let msg = err.to_string();
    assert!(
        msg.contains("is unreadable") && msg.contains(bad.as_str()),
        "should name the unreadable entry; got: {msg}"
    );
    assert!(msg.contains("image_tag"), "and the reason; got: {msg}");
    assert!(
        !msg.contains("no session matching"),
        "should not claim nothing matched; got: {msg}"
    );
}

/// A query matching nothing at all still gets the plain not-found error.
#[tokio::test]
async fn logs_still_reports_a_genuine_miss_as_not_found() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let bad = SessionId("20260430T091203-44d2".into());
    write_raw_session(root.path(), &bad, drop_image_tag);

    let err = outrig_cli::cli::resolve_session_arg(&store, "nonesuch").expect_err("miss");
    assert!(
        err.to_string().contains("no session matching"),
        "got: {err}"
    );
}

#[tokio::test]
async fn logs_substring_ambiguous_errors() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    for sid_s in ["20260501T134412-3f2a", "20260501T141907-9b1c"] {
        let sid = SessionId(sid_s.into());
        store
            .create(&sid, None, &mut sample_session(&sid))
            .expect("create");
    }

    let err = outrig_cli::cli::resolve_session_arg(&store, "20260501")
        .expect_err("ambiguous should error");
    let msg = format!("{err}");
    assert!(msg.contains("ambiguous"), "expected ambiguous error: {msg}");
    assert!(msg.contains("3f2a") && msg.contains("9b1c"), "{msg}");
}

#[tokio::test]
async fn logs_session_dir_skips_root_lookup() {
    // Session lives at an explicit path; no root needed.
    let scratch = tempfile::tempdir().expect("scratch");
    let dir = scratch.path();
    let body = b"direct cat\n";
    write_log(dir, "fs.stderr", body);

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    logs::execute_with(&mut sw, &mut ew, &dir.join("logs"), Some("fs"), false)
        .await
        .expect("logs");
    drop(sw);
    drop(ew);
    let out = drain(stdout_r).await;
    assert_eq!(out.as_bytes(), body);
}

#[tokio::test]
async fn logs_follow_streams_appended_writes() {
    let scratch = tempfile::tempdir().expect("scratch");
    let dir = scratch.path();
    let path = write_log(dir, "fs.stderr", b"first\n");
    let logs_dir = dir.join("logs");

    let (mut sw, mut stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);

    let path_for_writer = path.clone();
    let writer = tokio::spawn(async move {
        // Let cat_file complete first dump, then start polling.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let mut f = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&path_for_writer)
            .await
            .expect("open append");
        f.write_all(b"second\n").await.expect("append");
        f.flush().await.expect("flush");
    });

    let follow = tokio::spawn(async move {
        // Cancel the follow loop after we've had time to observe the append.
        tokio::time::timeout(
            Duration::from_secs(2),
            logs::execute_with(&mut sw, &mut ew, &logs_dir, Some("fs"), true),
        )
        .await
    });

    // Read until we see both lines or timeout.
    let mut acc = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let mut buf = [0u8; 256];
        loop {
            let n = stdout_r.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&buf[..n]);
            if acc.windows(b"second".len()).any(|w| w == b"second") {
                break;
            }
        }
    })
    .await;

    writer.await.expect("writer joined");
    let _ = follow.await;
    let s = String::from_utf8_lossy(&acc);
    assert!(s.contains("first"), "missing initial dump: {s}");
    assert!(s.contains("second"), "missing appended write: {s}");
}

#[tokio::test]
async fn logs_follow_handles_truncation() {
    let scratch = tempfile::tempdir().expect("scratch");
    let dir = scratch.path();
    let path = write_log(dir, "fs.stderr", b"original\n");
    let logs_dir = dir.join("logs");

    let (mut sw, mut stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);

    let path_for_writer = path.clone();
    let writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Truncate first, give the polling loop a chance to observe len=0,
        // then rewrite. Tests the size-shrunk -> reopen branch in
        // `follow_file`. A single atomic write would happen too fast for
        // a 200ms poll to detect.
        let f = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path_for_writer)
            .await
            .expect("open truncate");
        f.sync_all().await.expect("sync truncate");
        drop(f);
        tokio::time::sleep(Duration::from_millis(400)).await;
        tokio::fs::write(&path_for_writer, b"rotated-content\n")
            .await
            .expect("rewrite");
    });

    let follow = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_secs(2),
            logs::execute_with(&mut sw, &mut ew, &logs_dir, Some("fs"), true),
        )
        .await
    });

    let mut acc = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let mut buf = [0u8; 256];
        loop {
            let n = stdout_r.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&buf[..n]);
            if acc.windows(b"rotated".len()).any(|w| w == b"rotated") {
                break;
            }
        }
    })
    .await;

    writer.await.expect("writer joined");
    let _ = follow.await;
    let s = String::from_utf8_lossy(&acc);
    assert!(s.contains("original"), "missing initial: {s}");
    assert!(s.contains("rotated-content"), "missing rotated: {s}");
}

/// Once the session's record is finalized, `--follow` returns on its own
/// instead of sitting forever (#383): the doc promises exactly that, and
/// before this the loop only ever ended on `ctrl_c`.
#[tokio::test]
async fn logs_follow_returns_once_the_session_is_finalized() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;
    write_log(
        &dir,
        "fs.stderr",
        b"first
",
    );
    let logs_dir = dir.join("logs");

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);

    let finalizer = {
        let store = store.clone();
        let sid = sid.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            store
                .finalize(&sid, SystemTime::now(), 0)
                .expect("finalize");
        })
    };

    let follow = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_secs(2),
            logs::execute_with(&mut sw, &mut ew, &logs_dir, Some("fs"), true),
        )
        .await
    });

    let drain_task = tokio::spawn(async move { drain(stdout_r).await });

    finalizer.await.expect("finalizer joined");
    let result = follow
        .await
        .expect("follow task joined")
        .expect("follow did not time out");
    result.expect("execute_with returned an error");
    let out = drain_task.await.expect("drain joined");
    assert!(out.contains("first"), "missing initial dump: {out}");
}

/// The race the finalization check can lose if it samples after this
/// tick's read instead of before: a writer's last bytes land, then the
/// session is finalized, both nearly back-to-back as `session_setup::
/// teardown` does it (drain, then finalize) -- so `--follow` has to catch
/// those bytes on the very tick it notices the record is done, not return
/// having skipped them because the record looked finished first.
#[tokio::test]
async fn logs_follow_catches_the_final_write_before_returning() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;
    let path = write_log(&dir, "fs.stderr", b"first\n");
    let logs_dir = dir.join("logs");

    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);

    let finalizer = {
        let store = store.clone();
        let sid = sid.clone();
        let path = path.clone();
        tokio::spawn(async move {
            // Give `execute_with` time to finish its initial `cat_file` dump
            // and start polling.
            tokio::time::sleep(Duration::from_millis(150)).await;
            // The last bytes a writer ever produces, immediately followed by
            // the finalize that marks the session over -- same order
            // `session_setup::teardown` uses (drain the writer, then
            // finalize), and with no poll tick deliberately interposed
            // between them.
            {
                use std::io::Write as _;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .expect("open append")
                    .write_all(b"final\n")
                    .expect("final write");
            }
            store
                .finalize(&sid, SystemTime::now(), 0)
                .expect("finalize");
        })
    };

    let follow = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_secs(2),
            logs::execute_with(&mut sw, &mut ew, &logs_dir, Some("fs"), true),
        )
        .await
    });

    let drain_task = tokio::spawn(async move { drain(stdout_r).await });

    finalizer.await.expect("finalizer joined");
    let result = follow
        .await
        .expect("follow task joined")
        .expect("follow did not time out");
    result.expect("execute_with returned an error");
    let out = drain_task.await.expect("drain joined");
    assert!(out.contains("first"), "missing initial dump: {out}");
    assert!(
        out.contains("final"),
        "lost the write that landed right before finalize: {out}"
    );
}

// -------- discard --------

fn args_for_id(id: &str, yes: bool) -> discard::DiscardArgs {
    discard::DiscardArgs {
        session: Some(id.to_string()),
        yes,
        session_dir: None,
    }
}

fn args_for_dir(dir: &std::path::Path, yes: bool) -> discard::DiscardArgs {
    discard::DiscardArgs {
        session: None,
        yes,
        session_dir: Some(dir.to_path_buf()),
    }
}

#[tokio::test]
async fn discard_yes_removes_auto_session() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;
    assert!(dir.exists());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    let rc = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    drop(ew);
    assert_eq!(rc, 0);
    assert!(!dir.exists(), "auto dir should be removed: {dir:?}");
}

#[tokio::test]
async fn discard_yes_removes_symlinked_session() {
    let root = tempfile::tempdir().expect("tempdir root");
    let explicit = tempfile::tempdir().expect("tempdir explicit");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T141907-9b1c".into());
    let target = store
        .create(&sid, Some(explicit.path()), &mut sample_session(&sid))
        .expect("create")
        .0;
    let link = root.path().join(sid.as_str());
    assert!(target.exists());
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("link")
            .file_type()
            .is_symlink()
    );

    let (mut ew, stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    drop(ew);

    assert!(!target.exists(), "link target should be removed");
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "symlink should be gone"
    );
    let msg = drain(stderr_r).await;
    assert!(msg.contains("(symlink)"), "expected symlink notice: {msg}");
}

#[tokio::test]
async fn discard_refuses_when_running() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    let err = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(true) })
        .await
        .expect_err("should refuse");
    drop(ew);
    let msg = format!("{err}");
    assert!(msg.contains("still running"), "{msg}");
    assert!(msg.contains("outrig-20260501T134412-3f2a"), "{msg}");
    assert!(dir.exists(), "dir must remain after refusal");
}

/// #877: an engine error, at either check, must preserve all session data.
#[tokio::test]
async fn discard_preserves_session_when_running_probe_fails() {
    for yes in [false, true] {
        for by_dir in [false, true] {
            for fail_at in [1, 2] {
                let root = tempfile::tempdir().expect("tempdir root");
                let explicit = tempfile::tempdir().expect("tempdir explicit");
                let store = SessionStore::new(root.path().to_path_buf());
                let sid = SessionId("20260501T134412-3f2a".into());
                let dir = store
                    .create(&sid, Some(explicit.path()), &mut sample_session(&sid))
                    .expect("create")
                    .0;
                std::fs::create_dir_all(dir.join("logs")).unwrap();
                let log = dir.join("logs/agent.log");
                std::fs::write(&log, b"session log").unwrap();
                let launcher = dir.join("outrig-enter");
                std::fs::write(&launcher, b"session launcher").unwrap();
                let record = std::fs::read(dir.join("session.json")).unwrap();
                let relative_link = root.path().join("older-registration");
                let relative_target = std::path::PathBuf::from("..")
                    .join(explicit.path().file_name().expect("tempdir name"));
                std::os::unix::fs::symlink(&relative_target, &relative_link).unwrap();

                let (mut ew, stderr_r) = duplex(4096);
                let stdin = tokio::io::BufReader::new(&b"y\n"[..]);
                let args = if by_dir {
                    args_for_dir(&dir, yes)
                } else {
                    args_for_id(sid.as_str(), yes)
                };
                let mut calls = 0;
                let err = discard::execute_with(&mut ew, stdin, &store, &args, |_| {
                    calls += 1;
                    let fail = calls == fail_at;
                    async move {
                        if fail {
                            Err(outrig::error::OutrigError::Configuration(
                                "podman: connection refused".into(),
                            )
                            .into())
                        } else {
                            Ok(false)
                        }
                    }
                })
                .await
                .expect_err("an unknown running state must prevent discard");
                assert!(err.to_string().contains("connection refused"), "{err}");
                assert_eq!(calls, fail_at);
                assert_eq!(std::fs::read(dir.join("session.json")).unwrap(), record);
                assert_eq!(std::fs::read(log).unwrap(), b"session log");
                assert_eq!(std::fs::read(launcher).unwrap(), b"session launcher");
                assert_eq!(std::fs::read_link(store.symlink_path(&sid)).unwrap(), dir);
                assert_eq!(std::fs::read_link(&relative_link).unwrap(), relative_target);
                drop(ew);
                let stderr = drain(stderr_r).await;
                if fail_at == 1 {
                    assert!(!stderr.contains("Discard"), "no prompt on query failure");
                }
            }
        }
    }
}

/// #869: the container was stopped when `discard` made its first check --
/// the one its own `[y/N]` prompt is answered for -- and is running by the
/// time the removal would run. A closure that answers `false` once and
/// `true` after is `discard`'s container check having asked twice: once
/// before the prompt, which the record passes, and once more right before
/// the removal, which it does not.
#[tokio::test]
async fn discard_refuses_when_the_container_starts_during_the_prompt() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(&b"y\n"[..]);
    let args = args_for_id(sid.as_str(), false);
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let is_running = move |_: String| {
        let asked = asked.clone();
        async move { Ok(asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0) }
    };
    let err = discard::execute_with(&mut ew, stdin, &store, &args, is_running)
        .await
        .expect_err("should refuse at the second look");
    drop(ew);
    let msg = format!("{err}");
    assert!(msg.contains("still running"), "{msg}");
    assert!(dir.exists(), "dir must remain after refusal");
}

#[tokio::test]
async fn discard_session_dir_path_works() {
    let root = tempfile::tempdir().expect("tempdir root");
    let explicit = tempfile::tempdir().expect("tempdir explicit");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T141907-9b1c".into());
    let target = store
        .create(&sid, Some(explicit.path()), &mut sample_session(&sid))
        .expect("create")
        .0;
    assert!(target.exists());
    let relative_link = root.path().join("legacy-relative");
    let relative_target =
        std::path::PathBuf::from("..").join(explicit.path().file_name().expect("tempdir name"));
    std::os::unix::fs::symlink(&relative_target, &relative_link).expect("relative link");

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&target, true);
    let err = discard::execute_with(
        &mut ew,
        tokio::io::BufReader::new(tokio::io::empty()),
        &store,
        &args,
        |_| async { Ok(true) },
    )
    .await
    .expect_err("running session must be refused");
    assert!(err.to_string().contains("still running"));
    assert!(target.join("session.json").exists());
    assert_eq!(std::fs::read_link(&relative_link).unwrap(), relative_target);
    assert!(std::fs::symlink_metadata(store.symlink_path(&sid)).is_ok());

    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    drop(ew);

    assert!(!target.exists(), "explicit dir should be removed");
    assert!(std::fs::symlink_metadata(relative_link).is_err());
    let link = root.path().join(sid.as_str());
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "remove_by_path should sweep the dangling symlink"
    );
}

/// #326's reproduction: a directory that held the user's files before it held
/// a session record. Discard removes the record and keeps the rest.
#[tokio::test]
async fn discard_keeps_files_outrig_did_not_write() {
    let root = tempfile::tempdir().expect("tempdir root");
    let notes = tempfile::tempdir().expect("tempdir notes");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20261003T120000-aaaa".into());
    let target = store
        .create(&sid, Some(notes.path()), &mut sample_session(&sid))
        .expect("create")
        .0;
    write_outrig_entries(&target);
    write_user_files(&target);

    let (mut ew, stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    let rc = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    drop(ew);

    assert_eq!(rc, 0);
    assert_only_user_files_left(&target);
    assert!(
        std::fs::symlink_metadata(root.path().join(sid.as_str())).is_err(),
        "the link goes even though the directory stays"
    );
    let msg = drain(stderr_r).await;
    let dir = target.display();
    assert!(
        msg.contains(&format!(
            "[outrig] removed the session record from {dir}\n\
             [outrig] kept {dir}, which also holds KEEP_ME.txt, photos\n"
        )),
        "expected the kept directory reported: {msg}"
    );
    assert!(msg.contains("(symlink)"), "expected symlink notice: {msg}");
}

/// #337's reproduction: `--session-dir <root>/<sid>` names the link. The record
/// is in the directory the link points at, and that is what has to go -- and
/// what the report names.
#[tokio::test]
async fn discard_session_dir_through_the_link_removes_the_record() {
    let root = tempfile::tempdir().expect("tempdir root");
    let explicit = tempfile::tempdir().expect("tempdir explicit");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20261003T110000-dddd".into());
    let target = store
        .create(&sid, Some(explicit.path()), &mut sample_session(&sid))
        .expect("create")
        .0;
    write_outrig_entries(&target);
    let link = root.path().join(sid.as_str());

    let (mut ew, stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&link, true);
    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    drop(ew);

    assert!(!target.exists(), "the record's directory should be removed");
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "and the link to it"
    );
    let msg = drain(stderr_r).await;
    assert_eq!(msg, format!("[outrig] removed {}\n", target.display()));
}

#[tokio::test]
async fn discard_without_yes_aborts_on_n() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(&b"n\n"[..]);
    let args = args_for_id(sid.as_str(), false);
    let rc = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    drop(ew);
    assert_eq!(rc, 0);
    assert!(dir.exists(), "dir must remain after 'n' answer");
}

#[tokio::test]
async fn discard_accepts_yes_at_prompt() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(&b"yes\n"[..]);
    let args = args_for_id(sid.as_str(), false);
    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    drop(ew);
    assert!(!dir.exists());
}

// -------- clean --------

const DAY_SECS: u64 = 24 * 60 * 60;

fn days(count: u64) -> Duration {
    Duration::from_secs(count * DAY_SECS)
}

fn clean_args(older_than: Duration, yes: bool) -> clean::CleanArgs {
    clean::CleanArgs {
        older_than,
        yes,
        build_containers: false,
        session: None,
        unreadable: false,
    }
}

/// `clean_args` narrowed to one session id, the `--session <ID>` form.
fn clean_args_for(older_than: Duration, yes: bool, session: &str) -> clean::CleanArgs {
    clean::CleanArgs {
        session: Some(session.to_string()),
        ..clean_args(older_than, yes)
    }
}

/// A removal sink for a `clean` case that expects nothing to be removed.
///
/// A named fn item rather than twenty `|_| async { Ok(()) }` literals, and
/// the same shape production passes: `podman_remove_force_batch` and
/// `buildah_remove_batch` are fn items too.
/// The stray-removal hook. Returns the names still present afterwards, so
/// `Ok(vec![])` means every container in the batch went away.
async fn no_removals(names: Vec<String>) -> outrig_cli::error::Result<Vec<Kept>> {
    panic!("nothing should have been removed, but {names:?} was");
}

/// The build-container removal hook, which still reports only success or
/// failure -- `buildah rm` names containers by id, and nothing has been
/// measured skipping one.
async fn no_build_removals(names: Vec<String>) -> outrig_cli::error::Result<()> {
    panic!("no build container should have been removed, but {names:?} was");
}

/// The default second-look hook for tests that are not exercising the
/// record-removal race: nothing is running, so every target the first look
/// passed still gets removed.
async fn no_recheck_running() -> outrig_cli::error::Result<BTreeSet<String>> {
    Ok(BTreeSet::new())
}

fn clean_now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

fn session_with_age(
    id: &SessionId,
    now: SystemTime,
    started_age: Duration,
    ended_age: Option<Duration>,
) -> Session {
    let mut session = sample_session(id);
    session.started_at = now - started_age;
    session.ended_at = ended_age.map(|age| now - age);
    session.exit_code = session.ended_at.map(|_| 0);
    session
}

#[test]
fn clean_default_older_than_is_30_days() {
    let args = clean::CleanArgs::try_parse_from(["clean"]).expect("parse clean args");
    assert_eq!(args.older_than, clean::DEFAULT_OLDER_THAN);
    assert!(!args.yes);
}

#[test]
fn clean_duration_parser_accepts_units_and_rejects_invalid() {
    assert_eq!(clean::parse_duration("7d").expect("days"), days(7));
    assert_eq!(
        clean::parse_duration("12h").expect("hours"),
        Duration::from_secs(12 * 60 * 60)
    );
    assert_eq!(
        clean::parse_duration("45m").expect("minutes"),
        Duration::from_secs(45 * 60)
    );
    assert_eq!(
        clean::parse_duration("10s").expect("seconds"),
        Duration::from_secs(10)
    );

    assert!(clean::parse_duration("0d").is_err());
    assert!(clean::parse_duration("30x").is_err());
    assert!(clean::parse_duration("days").is_err());

    // A unit that is more than one byte wide is an unknown unit, not a reason to panic.
    assert!(clean::parse_duration("7д").is_err());
    assert!(clean::parse_duration("7日").is_err());
    assert!(clean::parse_duration("é").is_err());
}

#[test]
fn clean_older_than_with_a_multibyte_unit_is_a_usage_error() {
    let err = clean::CleanArgs::try_parse_from(["clean", "--older-than", "7д"])
        .expect_err("`д` is not a duration unit");
    assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    assert_eq!(err.exit_code(), 2);
    assert!(
        err.to_string()
            .contains("duration unit must be one of s, m, h, or d"),
        "unexpected message: {err}"
    );
}

#[tokio::test]
async fn clean_default_30d_removes_only_old_finished_sessions() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let old_sid = SessionId("20260501T134412-3f2a".into());
    let old_dir = store
        .create(
            &old_sid,
            None,
            &mut session_with_age(&old_sid, now, days(40), Some(days(31))),
        )
        .expect("old create")
        .0;
    let recent_sid = SessionId("20260502T134412-4a4a".into());
    let recent_dir = store
        .create(
            &recent_sid,
            None,
            &mut session_with_age(&recent_sid, now, days(29), Some(days(29))),
        )
        .expect("recent create")
        .0;

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);
    assert_eq!(rc, 0);

    assert!(!old_dir.exists(), "old session should be removed");
    assert!(recent_dir.exists(), "recent session should remain");
    let err = drain(stderr_r).await;
    assert!(err.contains("older than 30d"), "stderr:\n{err}");
    assert!(err.contains("cleaned 1 session"), "stderr:\n{err}");
}

#[tokio::test]
async fn clean_custom_older_than_uses_requested_cutoff() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let old_sid = SessionId("20260501T134412-3f2a".into());
    let old_dir = store
        .create(
            &old_sid,
            None,
            &mut session_with_age(
                &old_sid,
                now,
                Duration::from_secs(8_000),
                Some(Duration::from_secs(7_200)),
            ),
        )
        .expect("old create")
        .0;
    let recent_sid = SessionId("20260502T134412-4a4a".into());
    let recent_dir = store
        .create(
            &recent_sid,
            None,
            &mut session_with_age(
                &recent_sid,
                now,
                Duration::from_secs(1_000),
                Some(Duration::from_secs(1_000)),
            ),
        )
        .expect("recent create")
        .0;

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(Duration::from_secs(60 * 60), true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert!(!old_dir.exists(), "old session should be removed");
    assert!(recent_dir.exists(), "recent session should remain");
    let err = drain(stderr_r).await;
    assert!(err.contains("older than 1h"), "stderr:\n{err}");
}

#[tokio::test]
async fn clean_without_yes_aborts_on_n() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(
            &sid,
            None,
            &mut session_with_age(&sid, now, days(40), Some(days(31))),
        )
        .expect("create")
        .0;

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(&b"n\n"[..]);
    let args = clean_args(clean::DEFAULT_OLDER_THAN, false);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0);
    assert!(dir.exists(), "dir must remain after abort");
    let err = drain(stderr_r).await;
    assert!(err.contains("will remove 1 session"), "stderr:\n{err}");
    assert!(err.contains("aborted"), "stderr:\n{err}");
}

#[tokio::test]
async fn clean_accepts_yes_at_prompt() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(
            &sid,
            None,
            &mut session_with_age(&sid, now, days(40), Some(days(31))),
        )
        .expect("create")
        .0;

    let (mut ew, _stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(&b"yes\n"[..]);
    let args = clean_args(clean::DEFAULT_OLDER_THAN, false);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert!(!dir.exists());
}

#[tokio::test]
async fn clean_skips_running_sessions() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut session_with_age(&sid, now, days(40), None))
        .expect("create")
        .0;
    let running = format!("outrig-{}", sid.as_str());

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::from([running]),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert!(dir.exists(), "running session should remain");
    let err = drain(stderr_r).await;
    assert!(err.contains("skipped running sessions"), "stderr:\n{err}");
    assert!(
        err.contains("no stopped sessions or stray containers older than 30d"),
        "stderr:\n{err}"
    );
}

/// #876: old records can contain a session_dir relative to another cwd.
/// Exercise ordinary entries and relative registry symlinks without changing
/// the process cwd (the tests run in parallel).
async fn clean_stale_session_dir(claim_before_preview: bool, claim_before_removal: bool) {
    for linked in [false, true] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(tmp.path().join("store"));
        let now = clean_now();
        let sid = SessionId("20260501T134412-3f2a".into());
        let mut session = session_with_age(&sid, now, days(40), None);
        let (dir, _) = store.create(&sid, None, &mut session).expect("create");
        let dir = if linked {
            let external = tmp.path().join("external");
            std::fs::rename(&dir, &external).expect("move session");
            std::os::unix::fs::symlink("../external", &dir).expect("registry link");
            external
        } else {
            dir
        };
        // Guaranteed not to exist from this cwd, like ./s/<id> recorded by a
        // launch elsewhere. Leave the on-disk field stale throughout clean.
        session.session_dir = PathBuf::from("missing-launch-cwd").join(sid.as_str());
        assert!(!session.session_dir.exists());
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_vec(&session).expect("serialize"),
        )
        .expect("write stale record");
        write_outrig_entries(&dir);
        let resolved_dir = store.get_by_id(&sid).expect("resolve entry").0;
        let mut owner = claim_before_preview
            .then(|| outrig_cli::session::claim_owner(&dir).expect("claim before preview"));
        let (mut ew, stderr_r) = duplex(8192);
        let rc = clean::execute_with(
            &mut ew,
            tokio::io::BufReader::new(tokio::io::empty()),
            &store,
            &clean_args(clean::DEFAULT_OLDER_THAN, true),
            now,
            BTreeSet::new(),
            Vec::new(),
            Vec::new(),
            no_removals,
            no_build_removals,
            || {
                if claim_before_removal {
                    owner =
                        Some(outrig_cli::session::claim_owner(&dir).expect("claim before removal"));
                }
                std::future::ready(Ok(BTreeSet::new()))
            },
        )
        .await
        .expect("clean");
        drop(ew);
        let err = drain(stderr_r).await;
        assert_eq!(rc, 0, "{err}");
        if claim_before_preview || claim_before_removal {
            assert!(dir.join("session.json").exists(), "live record lost: {err}");
            assert_eq!(
                std::fs::read(dir.join("logs/fs.stderr")).unwrap(),
                b"server stderr\n"
            );
            assert_eq!(std::fs::read(dir.join("outrig-enter")).unwrap(), b"\x7fELF");
            assert!(
                store.symlink_path(&sid).exists(),
                "registry entry lost: {err}"
            );
            assert!(!err.contains("[outrig] removed"), "{err}");
            if claim_before_preview {
                assert!(err.contains("skipped running sessions"), "{err}");
            } else {
                assert!(err.contains("kept (container is now running)"), "{err}");
            }
        } else {
            assert!(
                !dir.join("session.json").exists(),
                "ownerless record retained: {err}"
            );
            assert!(
                err.contains(&format!("[outrig] removed {}", resolved_dir.display())),
                "{err}"
            );
        }
        drop(owner);
    }
}

#[tokio::test]
async fn clean_stale_session_dir_skips_live_owner_at_preview() {
    clean_stale_session_dir(true, false).await;
}

#[tokio::test]
async fn clean_stale_session_dir_keeps_owner_claimed_before_removal() {
    clean_stale_session_dir(false, true).await;
}

#[tokio::test]
async fn clean_stale_session_dir_removes_ownerless_record() {
    clean_stale_session_dir(false, false).await;
}

/// #869: a session whose container was stopped at the preview's listing but
/// is running by the time the removal would run -- someone (or something)
/// started it while `clean` sat at its prompt -- keeps its record. The first
/// look (the `running` set passed in) says it is stopped, so it previews and
/// prompts as removable; `recheck_running`, standing in for the listing
/// `clean` takes again right before the removal, says otherwise.
#[tokio::test]
async fn clean_keeps_a_session_whose_container_starts_during_the_prompt() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let started = SessionId("20260501T134412-3f2a".into());
    let started_dir = store
        .create(
            &started,
            None,
            &mut session_with_age(&started, now, days(40), None),
        )
        .expect("create")
        .0;
    let stays_gone = SessionId("20260501T141907-9b1c".into());
    let stays_gone_dir = store
        .create(
            &stays_gone,
            None,
            &mut session_with_age(&stays_gone, now, days(40), None),
        )
        .expect("create")
        .0;
    let started_container = format!("outrig-{}", started.as_str());

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        move || {
            let started_container = started_container.clone();
            async move { Ok(BTreeSet::from([started_container])) }
        },
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0, "a session kept at the second look is not a failure");
    assert!(
        started_dir.exists(),
        "the session whose container started during the prompt must survive"
    );
    assert!(
        !stays_gone_dir.exists(),
        "a session that stayed stopped is still removed"
    );
    let err = drain(stderr_r).await;
    assert!(err.contains(started.as_str()), "stderr:\n{err}");
    assert!(
        err.contains(&format!("[outrig] removed {}", stays_gone_dir.display())),
        "stderr:\n{err}"
    );
}

/// #869 follow-up: `classify_strays` ran before the second look, so a
/// stopped sidecar labeled with a session the second look just retained must
/// not ride along into the stray batch -- its record is still there, so the
/// sidecar is not stray. Before the fix, `classify_strays`'s `target_ids`
/// (built from the pre-prompt targets) still marked the retained session as
/// "being removed", so its sidecar reached `remove_containers` anyway.
#[tokio::test]
async fn clean_does_not_sweep_the_sidecar_of_a_session_the_second_look_retained() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut session_with_age(&sid, now, days(40), None))
        .expect("create")
        .0;
    let primary_container = format!("outrig-{}", sid.as_str());
    let sidecar = labeled(
        "outrig-20260501T134412-3f2a-tools",
        sid.as_str(),
        Some("tools"),
        false,
        days(40),
        now,
    );

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        vec![sidecar],
        Vec::new(),
        no_removals,
        no_build_removals,
        move || {
            let primary_container = primary_container.clone();
            async move { Ok(BTreeSet::from([primary_container])) }
        },
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0);
    assert!(
        dir.exists(),
        "the session whose container started during the prompt must survive"
    );
    let err = drain(stderr_r).await;
    assert!(
        err.contains("kept containers whose session record is still there"),
        "stderr:\n{err}"
    );
}

/// The `--unreadable` half of the same race: the record cannot be read, but
/// the second look still protects it.
#[tokio::test]
async fn clean_unreadable_keeps_a_record_whose_container_starts_during_the_prompt() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = unreadable_session(tmp.path());
    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(days(30), true)
    };
    let container = format!("outrig-{}", sid.as_str());

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        clean_now(),
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        move || {
            let container = container.clone();
            async move { Ok(BTreeSet::from([container])) }
        },
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0);
    assert!(
        dir.join("session.json").exists(),
        "the unreadable record must survive its container starting mid-prompt"
    );
    let err = drain(stderr_r).await;
    assert!(err.contains(sid.as_str()), "stderr:\n{err}");
}

#[tokio::test]
async fn clean_removes_stale_unfinalized_non_running_sessions() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut session_with_age(&sid, now, days(40), None))
        .expect("create")
        .0;

    let (mut ew, _stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert!(!dir.exists(), "stale non-running session should be removed");
}

#[tokio::test]
async fn clean_removes_symlinked_session_target_and_link() {
    let root = tempfile::tempdir().expect("tempdir root");
    let explicit = tempfile::tempdir().expect("tempdir explicit");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20260501T134412-3f2a".into());
    let target = store
        .create(
            &sid,
            Some(explicit.path()),
            &mut session_with_age(&sid, now, days(40), Some(days(31))),
        )
        .expect("create")
        .0;
    let link = root.path().join(sid.as_str());
    assert!(target.exists());
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("link")
            .file_type()
            .is_symlink()
    );

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert!(!target.exists(), "target should be removed");
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "symlink should be removed"
    );
    let err = drain(stderr_r).await;
    assert!(err.contains("(symlink)"), "stderr:\n{err}");
}

/// #429: before `create` refused an explicit directory under the root, it
/// left `<root>/x` (the directory) and `<root>/<sid>` (the link to it) as two
/// entries for one record. `list` reads that as one row now, so `clean` sees
/// one target and removes it once instead of previewing two and failing on
/// the second.
#[tokio::test]
async fn clean_removes_a_directory_duplicated_by_its_own_link_once() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20261005T200230-5c0d".into());

    let dir = root.path().join("x");
    std::fs::create_dir_all(&dir).expect("mkdir x");
    let session = session_with_age(&sid, now, days(40), Some(days(31)));
    std::fs::write(
        dir.join("session.json"),
        serde_json::to_string(&session).expect("to_string"),
    )
    .expect("write session.json");
    let canon_dir = std::fs::canonicalize(&dir).expect("canon");
    std::os::unix::fs::symlink(&canon_dir, root.path().join(sid.as_str()))
        .expect("symlink sid -> x");

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean should remove the duplicate once and not fail on the second row");
    drop(ew);

    assert!(!dir.exists(), "the directory should be removed");
    assert!(
        std::fs::symlink_metadata(root.path().join(sid.as_str())).is_err(),
        "the link should be removed"
    );
    let err = drain(stderr_r).await;
    assert!(
        err.contains("will remove 1 session"),
        "previewed once, not twice: {err}"
    );
    assert!(err.contains("cleaned 1 session"), "{err}");
}

/// #326: `clean` batches its removals behind one prompt, so it is the likelier
/// way to lose a directory. It removes the record and keeps the rest, and a
/// kept directory is not a failure.
#[tokio::test]
async fn clean_keeps_files_outrig_did_not_write() {
    let root = tempfile::tempdir().expect("tempdir root");
    let notes = tempfile::tempdir().expect("tempdir notes");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20260501T134412-3f2a".into());
    let target = store
        .create(
            &sid,
            Some(notes.path()),
            &mut session_with_age(&sid, now, days(40), Some(days(31))),
        )
        .expect("create")
        .0;
    write_outrig_entries(&target);
    write_user_files(&target);

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0, "a kept directory is not a failed removal");
    assert_only_user_files_left(&target);
    let err = drain(stderr_r).await;
    assert!(
        err.contains(&format!(
            "[outrig] kept {}, which also holds KEEP_ME.txt, photos\n",
            target.display()
        )),
        "stderr:\n{err}"
    );
    assert!(
        err.contains("[outrig] cleaned 1 session\n"),
        "stderr:\n{err}"
    );
}

/// A record left beside a `logs` file -- a run before 0.2.2 that could not
/// create its log directory there -- is removed like any other, and does not
/// stop the sweep before the sessions after it.
#[tokio::test]
async fn clean_carries_on_past_a_logs_that_is_not_a_directory() {
    let root = tempfile::tempdir().expect("tempdir root");
    let notes = tempfile::tempdir().expect("tempdir notes");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    // Newest first, so the legacy record is the first target.
    let legacy = SessionId("20260502T090000-aaaa".into());
    let target = store
        .create(
            &legacy,
            Some(notes.path()),
            &mut session_with_age(&legacy, now, days(40), Some(days(31))),
        )
        .expect("create legacy")
        .0;
    std::fs::write(target.join("logs"), b"my log\n").expect("write logs file");
    let older = SessionId("20260501T090000-bbbb".into());
    let older_dir = store
        .create(
            &older,
            None,
            &mut session_with_age(&older, now, days(41), Some(days(32))),
        )
        .expect("create older")
        .0;

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0);
    assert_eq!(
        std::fs::read(target.join("logs")).expect("kept"),
        b"my log\n"
    );
    assert!(!older_dir.exists(), "the session after it is removed too");
    let err = drain(stderr_r).await;
    assert!(
        err.contains(&format!(
            "[outrig] kept {}, which also holds logs\n",
            target.display()
        )),
        "stderr:\n{err}"
    );
    assert!(
        err.contains("[outrig] cleaned 2 sessions\n"),
        "stderr:\n{err}"
    );
}

// -------- wiring sanity --------

#[tokio::test]
async fn session_root_flag_overrides_default() {
    // Two roots: A has one session, B has another. Constructing the store
    // with each root (as `ls::execute` would after resolution) yields the
    // expected listing. This validates the resolver downstream wiring without
    // spawning the binary.
    let root_a = tempfile::tempdir().expect("a");
    let root_b = tempfile::tempdir().expect("b");
    let sid_a = SessionId("20260101T000000-aaaa".into());
    let sid_b = SessionId("20260101T000000-bbbb".into());
    SessionStore::new(root_a.path().to_path_buf())
        .create(&sid_a, None, &mut sample_session(&sid_a))
        .expect("a");
    SessionStore::new(root_b.path().to_path_buf())
        .create(&sid_b, None, &mut sample_session(&sid_b))
        .expect("b");

    let store_a = SessionStore::new(root_a.path().to_path_buf());
    let (mut sw, stdout_r) = duplex(4096);
    let (mut ew, _stderr_r) = duplex(4096);
    ls::execute_with(&mut sw, &mut ew, &store_a)
        .await
        .expect("ls a");
    drop(sw);
    drop(ew);
    let out = drain(stdout_r).await;
    assert!(out.contains(sid_a.as_str()), "expected A: {out}");
    assert!(!out.contains(sid_b.as_str()), "should not see B: {out}");
}

// -------- clean: labeled stray containers --------

fn labeled(
    name: &str,
    session_label: &str,
    sidecar: Option<&str>,
    running: bool,
    age: Duration,
    now: SystemTime,
) -> clean::LabeledContainer {
    clean::LabeledContainer {
        name: name.to_string(),
        session_label: session_label.to_string(),
        sidecar_label: sidecar.map(str::to_string),
        running,
        created: Some(now - age),
    }
}

/// A stopped stray `parse_all_containers` could not date: its `Created` was
/// absent, or was Go's zero time.
fn undated(name: &str, session_label: &str) -> clean::LabeledContainer {
    clean::LabeledContainer {
        name: name.to_string(),
        session_label: session_label.to_string(),
        sidecar_label: None,
        running: false,
        created: None,
    }
}

/// A batched `podman rm -f` exits zero having skipped a container another
/// process was tearing down at the same moment -- measured, and
/// self-perpetuating, because the container this claimed to have removed joins
/// the next sweep's batch and is skipped again. So a `removed container` line
/// is a claim about that container, taken from a re-read, and a sweep that
/// left one behind does not exit zero.
#[tokio::test]
async fn clean_reports_a_stray_the_engine_still_has() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let strays = vec![
        labeled("outrig-went-away", "went-away", None, false, days(40), now),
        labeled(
            "outrig-still-here",
            "still-here",
            None,
            false,
            days(40),
            now,
        ),
    ];

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        strays,
        Vec::new(),
        // The batch succeeds, and one of the two is still in the store.
        |_names: Vec<String>| async move {
            Ok(vec![Kept {
                name: "outrig-still-here".to_string(),
                running: false,
                detail: Some("cannot remove container: it has dependent containers".to_string()),
            }])
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(
        rc, 1,
        "a sweep that left a container behind is not a success"
    );
    let err = drain(stderr_r).await;
    assert!(
        err.contains("[outrig] removed container outrig-went-away"),
        "the one that went away is still reported as removed: {err}"
    );
    assert!(
        err.contains(
            "[outrig] could not remove container outrig-still-here: \
             cannot remove container: it has dependent containers"
        ),
        "the one still in the store is reported as not removed, with podman's reason: {err}"
    );
    assert!(
        !err.contains("[outrig] removed container outrig-still-here"),
        "and must not also be claimed as removed: {err}"
    );
}

/// A stray that started (or was started and paused) between `clean`'s listing
/// and its removal is refused
/// by podman (the removal is not forced) and comes back as kept-and-running.
/// That is the "running containers are never removed" promise holding, so it
/// is reported as kept, the rest of the sweep still counts as removed, and the
/// exit status stays zero.
#[tokio::test]
async fn clean_keeps_a_stray_that_started_after_the_listing() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let strays = vec![
        labeled("outrig-went-away", "went-away", None, false, days(40), now),
        labeled("outrig-revived", "revived", None, false, days(40), now),
    ];

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        strays,
        Vec::new(),
        |_names: Vec<String>| async move {
            Ok(vec![Kept {
                name: "outrig-revived".to_string(),
                running: true,
                detail: None,
            }])
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0, "leaving a running container alone is not a failure");
    let err = drain(stderr_r).await;
    assert!(
        err.contains("[outrig] removed container outrig-went-away"),
        "the stopped one is still removed: {err}"
    );
    assert!(
        err.contains("[outrig] kept container outrig-revived: it is running or paused"),
        "the running (or paused) one is reported as kept, and why: {err}"
    );
    assert!(
        !err.contains("removed container outrig-revived")
            && !err.contains("could not remove container outrig-revived"),
        "and is neither claimed as removed nor called a failure: {err}"
    );
    assert!(
        err.contains("[outrig] cleaned 1 stray container"),
        "only the removed one is counted: {err}"
    );
}

/// `--session` narrows the label sweep to containers carrying that session id.
///
/// The sweep is unfiltered otherwise: it removes every `org.outrig.session`
/// container whose id is not a record in the store it was handed. That is what
/// two session roots on one host -- two checkouts, two CI jobs, the e2e suite
/// beside a live session -- need to not do to each other, since neither can see
/// the other's records and so reads all of its containers as strays.
#[tokio::test]
async fn clean_session_scopes_the_stray_sweep_to_one_id() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    // Both are record-less, stopped and old, so an unscoped sweep would take
    // both. Only the first is this invocation's to touch.
    let strays = vec![
        labeled("outrig-mine", "mine", None, false, days(40), now),
        labeled("outrig-theirs", "theirs", None, false, days(40), now),
    ];

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args_for(clean::DEFAULT_OLDER_THAN, true, "mine");
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        strays,
        Vec::new(),
        // The batch is the assertion: a name from another session reaching
        // this hook is the defect, and it has to fail here rather than in a
        // count afterwards.
        |names: Vec<String>| async move {
            assert_eq!(
                names,
                vec!["outrig-mine".to_string()],
                "the scoped sweep must not hand another session's container to podman"
            );
            Ok(Vec::new())
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0, "a scoped sweep that removed its stray is a success");
    let err = drain(stderr_r).await;
    assert!(
        err.contains("[outrig] removed container outrig-mine"),
        "the in-scope stray is removed: {err}"
    );
    assert!(
        !err.contains("outrig-theirs"),
        "the out-of-scope stray is neither previewed nor removed: {err}"
    );
}

#[tokio::test]
async fn clean_removes_old_stopped_stray_containers() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let strays = vec![
        // Record-less, stopped, old: removed.
        labeled("outrig-lost-1", "lost-1", None, false, days(40), now),
        // Record-less sidecar, stopped, old: removed.
        labeled(
            "outrig-lost-1-tools",
            "lost-1",
            Some("tools"),
            false,
            days(40),
            now,
        ),
        // Record-less but too young: kept.
        labeled("outrig-young", "young", None, false, days(1), now),
    ];

    let batches: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
    let batches_ref = batches.clone();
    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        strays,
        Vec::new(),
        move |names: Vec<String>| {
            let batches = batches_ref.clone();
            async move {
                batches.lock().unwrap().push(names);
                Ok(Vec::new())
            }
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);
    assert_eq!(rc, 0);

    let batches = batches.lock().unwrap().clone();
    assert_eq!(
        batches,
        vec![vec![
            "outrig-lost-1".to_string(),
            "outrig-lost-1-tools".to_string()
        ]],
        "both old stopped strays should be removed in a single batched podman rm -f"
    );
    let err = drain(stderr_r).await;
    assert!(
        err.contains("2 stray containers"),
        "preview/summary should count strays: {err}"
    );
    assert!(
        err.contains("sidecar tools"),
        "sidecar strays should show their role: {err}"
    );
    assert!(
        err.contains("cleaned 2 stray containers"),
        "summary should mention strays: {err}"
    );
}

/// The cutoff is what keeps this sweep off a container made a moment ago, and a
/// container whose creation time cannot be read cannot be measured against it.
/// It is reported and left alone even at a one-second cutoff, while an old
/// stray beside it is removed as usual. #276: a `Created` of Go's zero time was
/// dated 1970 and removed.
#[tokio::test]
async fn clean_reports_a_stray_with_no_creation_time_and_leaves_it() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let strays = vec![
        labeled("outrig-old", "old", None, false, days(40), now),
        undated("outrig-undated", "undated"),
    ];

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(Duration::from_secs(1), true);
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        strays,
        Vec::new(),
        // The batch is the assertion: the undated name reaching this hook is
        // the defect, and it has to fail here rather than in a count afterwards.
        |names: Vec<String>| async move {
            assert_eq!(
                names,
                vec!["outrig-old".to_string()],
                "a stray with no creation time must not be handed to podman"
            );
            Ok(Vec::new())
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(rc, 0);
    let err = drain(stderr_r).await;
    assert!(
        err.contains("[outrig] removed container outrig-old"),
        "the datable stray is removed as before: {err}"
    );
    assert!(
        err.contains(
            "[outrig] skipped labeled containers with no creation time (no session record):\n  \
             outrig-undated  session undated\n"
        ),
        "the undated stray is reported: {err}"
    );
    assert_eq!(
        err.matches("outrig-undated").count(),
        1,
        "and only reported, neither previewed nor removed: {err}"
    );
}

#[tokio::test]
async fn clean_with_only_a_stray_of_no_creation_time_removes_nothing() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let args = clean_args(Duration::from_secs(1), true);
    let strays = vec![undated("outrig-undated", "undated")];

    // `no_removals` panics if the container were handed to `podman rm`.
    let err = run_clean(&store, &args, BTreeSet::new(), strays).await;

    assert!(
        err.contains("skipped labeled containers with no creation time"),
        "{err}"
    );
    assert!(
        err.contains("no stopped sessions or stray containers older than 1s"),
        "{err}"
    );
}

#[tokio::test]
/// A record `clean` can't parse still owns its container. Its directory
/// survives the run (nothing can remove it), so treating the container as a
/// record-less stray would `podman rm -f` it out from under a session that is
/// still on disk -- worse than the parse error this listing used to raise.
async fn clean_spares_containers_of_unreadable_records() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let broken = SessionId("20260501T134412-3f2a".into());
    write_raw_session(root.path(), &broken, drop_image_tag);

    // Stopped, older than the cutoff: everything the stray sweep looks for,
    // except that the record it belongs to is merely unreadable, not gone.
    let strays = vec![labeled(
        "outrig-20260501T134412-3f2a",
        broken.as_str(),
        None,
        false,
        days(40),
        now,
    )];

    let batches: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
    let batches_ref = batches.clone();
    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        strays,
        Vec::new(),
        move |names: Vec<String>| {
            let batches = batches_ref.clone();
            async move {
                batches.lock().unwrap().push(names);
                Ok(Vec::new())
            }
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean must survive an unreadable record");
    drop(ew);

    assert!(
        batches.lock().unwrap().is_empty(),
        "the container of an unreadable record is not a stray; removed: {:?}",
        batches.lock().unwrap()
    );
    assert!(
        root.path().join(broken.as_str()).exists(),
        "the unreadable record's directory should still be on disk"
    );
    let _ = drain(stderr_r).await;
}

#[tokio::test]
async fn clean_never_removes_running_or_record_backed_containers() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    // A live record-backed session whose container is running.
    let live_sid = SessionId("20260501T134412-3f2a".into());
    store
        .create(
            &live_sid,
            None,
            &mut session_with_age(&live_sid, now, days(40), None),
        )
        .expect("live create");

    let strays = vec![
        // Backed by the (surviving, running) record: untouched by the sweep.
        labeled(
            "outrig-20260501T134412-3f2a",
            live_sid.as_str(),
            None,
            true,
            days(40),
            now,
        ),
        // Record-less but RUNNING: never removed, reported.
        labeled("outrig-orphan", "orphan-sid", None, true, days(40), now),
    ];

    let batches: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
    let batches_ref = batches.clone();
    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::from([
            "outrig-20260501T134412-3f2a".to_string(),
            "outrig-orphan".to_string(),
        ]),
        strays,
        Vec::new(),
        move |names: Vec<String>| {
            let batches = batches_ref.clone();
            async move {
                batches.lock().unwrap().push(names);
                Ok(Vec::new())
            }
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert!(
        batches.lock().unwrap().is_empty(),
        "no container should be removed"
    );
    let err = drain(stderr_r).await;
    assert!(
        err.contains("skipped running labeled containers"),
        "running strays should be reported: {err}"
    );
    assert!(err.contains("outrig-orphan"), "stderr:\n{err}");
    assert!(
        !err.contains("outrig-20260501T134412-3f2a  session"),
        "record-backed containers do not belong in the stray report: {err}"
    );
}

#[tokio::test]
async fn clean_sweeps_strays_of_records_removed_in_same_run() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    // Old finished session whose record gets removed this run; its leftover
    // container (a failed `--rm`) should be swept in the same pass.
    let old_sid = SessionId("20260501T134412-3f2a".into());
    store
        .create(
            &old_sid,
            None,
            &mut session_with_age(&old_sid, now, days(40), Some(days(31))),
        )
        .expect("old create");

    let strays = vec![labeled(
        "outrig-20260501T134412-3f2a",
        old_sid.as_str(),
        None,
        false,
        days(40),
        now,
    )];

    let batches: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
    let batches_ref = batches.clone();
    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        strays,
        Vec::new(),
        move |names: Vec<String>| {
            let batches = batches_ref.clone();
            async move {
                batches.lock().unwrap().push(names);
                Ok(Vec::new())
            }
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    assert_eq!(
        batches.lock().unwrap().clone(),
        vec![vec!["outrig-20260501T134412-3f2a".to_string()]],
        "the leftover container of a removed record should be swept"
    );
    let err = drain(stderr_r).await;
    assert!(
        err.contains("cleaned 1 session and 1 stray container"),
        "summary should mention both: {err}"
    );
}

fn build_container(id: &str, name: &str, created: Option<SystemTime>) -> BuildContainer {
    BuildContainer {
        id: id.to_string(),
        name: name.to_string(),
        image: "localhost/outrig-cache:d8aa33".to_string(),
        created,
    }
}

/// `--build-containers` removes by id, honors the same cutoff as every other
/// sweep, and reports rather than removes a container whose age it could not
/// establish -- the rule that keeps it away from a build in flight.
#[tokio::test]
async fn clean_removes_old_build_containers_by_id() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let build = vec![
        build_container(
            "213c716fa504aa1f",
            "old-working-container",
            Some(now - days(40)),
        ),
        build_container(
            "00000000beef0000",
            "young-working-container",
            Some(now - days(1)),
        ),
        build_container("ffffffffdead0000", "undated-working-container", None),
    ];

    let removed: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>> = Default::default();
    let removed_ref = removed.clone();
    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let mut args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    args.build_containers = true;
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        build,
        no_removals,
        move |ids: Vec<String>| {
            let removed = removed_ref.clone();
            async move {
                removed.lock().unwrap().push(ids);
                Ok(())
            }
        },
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);
    assert_eq!(rc, 0);

    assert_eq!(
        removed.lock().unwrap().clone(),
        vec![vec!["213c716fa504aa1f".to_string()]],
        "only the container past the cutoff should be removed, and by its id"
    );
    let err = drain(stderr_r).await;
    assert!(
        err.contains("skipped build containers with no creation time"),
        "an undatable container should be reported: {err}"
    );
    assert!(
        err.contains("undated-working-container"),
        "the report should name it: {err}"
    );
    assert!(
        err.contains("cleaned 1 build container"),
        "the summary should count build containers: {err}"
    );
}

/// With the flag off, nothing about `clean` changes -- including the wording
/// of the nothing-to-do line, which existing runs and tests read.
#[tokio::test]
async fn clean_without_the_flag_reads_exactly_as_before() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = clean_args(clean::DEFAULT_OLDER_THAN, true);
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        now,
        BTreeSet::new(),
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);

    let err = drain(stderr_r).await;
    assert!(
        err.contains("no stopped sessions or stray containers older than 30d"),
        "the empty-case wording should be unchanged: {err}"
    );
}

// -------- run --session-dir --------

/// A config-less project, a global config that resolves a model, and a session
/// root, all under one tempdir. `run` against them gets as far as recording the
/// session; the stubbed `podman` stops it at the container start.
fn run_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(&proj).expect("mkdir proj");
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, GLOBAL_WITH_MODEL).expect("write global");
    let sessions = tmp.path().join("sessions");
    (tmp, proj, global, sessions)
}

async fn run_with_session_dir(
    proj: &std::path::Path,
    global: &std::path::Path,
    sessions: &std::path::Path,
    session_dir: &std::path::Path,
) -> (bool, String) {
    let utf8 = |p: &std::path::Path| p.to_str().expect("utf-8").to_string();
    run_outrig(
        proj,
        &[
            "--global-config",
            &utf8(global),
            "--session-root",
            &utf8(sessions),
            "run",
            "--image",
            "localhost/outrig-test-absent:latest",
            "--session-dir",
            &utf8(session_dir),
        ],
    )
    .await
}

/// #326: `outrig run --session-dir` naming a directory that already holds
/// something is refused before any record is written.
#[tokio::test]
async fn run_refuses_a_session_dir_that_is_not_empty() {
    let (tmp, proj, global, sessions) = run_fixture();
    let notes = tmp.path().join("notes");
    std::fs::create_dir_all(&notes).expect("mkdir notes");
    std::fs::write(notes.join("KEEP_ME.txt"), b"my notes\n").expect("write note");

    let (ok, stderr) = run_with_session_dir(&proj, &global, &sessions, &notes).await;

    assert!(!ok, "a non-empty --session-dir is refused:\n{stderr}");
    assert!(
        stderr.contains("is not empty (it holds KEEP_ME.txt)"),
        "the refusal names what is there:\n{stderr}"
    );
    let names: Vec<_> = std::fs::read_dir(&notes)
        .expect("read notes")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(names, ["KEEP_ME.txt"], "nothing is written beside the note");
    let listing = SessionStore::new(sessions).list().expect("list");
    assert!(
        listing.sessions.is_empty(),
        "no session is recorded:\n{stderr}"
    );
}

/// The directory no longer has to exist first: `run` creates it.
#[tokio::test]
async fn run_creates_a_session_dir_that_does_not_exist() {
    let (tmp, proj, global, sessions) = run_fixture();
    let run_dir = tmp.path().join("runs/run-1");

    let (ok, stderr) = run_with_session_dir(&proj, &global, &sessions, &run_dir).await;

    assert!(
        !ok,
        "the stubbed podman cannot start a container:\n{stderr}"
    );
    let recorded = SessionStore::new(sessions).list().expect("list").sessions;
    assert_eq!(recorded.len(), 1, "one session is recorded:\n{stderr}");
    let canon = std::fs::canonicalize(&run_dir).expect("the directory is created");
    assert_eq!(recorded[0].session_dir, canon);
    assert!(canon.join("session.json").exists());
}

/// #260: a `--session-dir` session whose directory was removed by hand.
fn dangling_session(root: &std::path::Path) -> (SessionStore, SessionId, PathBuf) {
    let parent = root.join("scratch");
    let dir = parent.join("run-x");
    let store = SessionStore::new(root.join("sessions"));
    let sid = SessionId("20260501T141907-9b1c".into());
    store
        .create(&sid, Some(&dir), &mut sample_session(&sid))
        .expect("create");
    let canon = std::fs::canonicalize(&dir).expect("canon");
    std::fs::remove_dir_all(&canon).expect("rm session dir");
    (store, sid, canon)
}

fn link_exists(store: &SessionStore, sid: &SessionId) -> bool {
    std::fs::symlink_metadata(store.symlink_path(sid)).is_ok()
}

#[tokio::test]
async fn ls_reports_a_link_whose_directory_is_gone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = dangling_session(tmp.path());

    let (mut sw, _stdout_r) = duplex(4096);
    let (mut ew, stderr_r) = duplex(4096);
    ls::execute_with(&mut sw, &mut ew, &store)
        .await
        .expect("ls");
    drop(sw);
    drop(ew);

    let err = drain(stderr_r).await;
    assert!(
        err.contains(&format!(
            "skipping {sid}: session directory {} no longer exists",
            dir.display()
        )),
        "{err}"
    );
    assert!(err.contains("no readable sessions (1 skipped)"), "{err}");
}

#[tokio::test]
async fn discard_by_id_removes_a_link_whose_directory_is_gone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, _dir) = dangling_session(tmp.path());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    discard::execute_with(&mut ew, stdin, &store, &args, |name| async move {
        assert_eq!(name, format!("outrig-{sid}", sid = "20260501T141907-9b1c"));
        Ok(false)
    })
    .await
    .expect("discard");

    assert!(!link_exists(&store, &sid));
}

#[tokio::test]
async fn discard_refuses_a_gone_directory_session_that_is_running() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, _dir) = dangling_session(tmp.path());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    let err = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(true) })
        .await
        .expect_err("running");
    assert!(err.to_string().contains("still running"), "{err}");
    assert!(link_exists(&store, &sid));
}

#[tokio::test]
async fn discard_session_dir_removes_links_to_a_gone_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = dangling_session(tmp.path());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&dir, true);
    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");

    assert!(!link_exists(&store, &sid));
}

/// #1029: every registration of a missing directory owns a distinct
/// container, even when the newest (first) registration has stopped.
#[tokio::test]
async fn discard_session_dir_checks_all_dangling_containers_before_prompt() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, stopped, dir) = dangling_session(tmp.path());
    let live = SessionId("20260430T141907-9b1c".into());
    std::os::unix::fs::symlink(&dir, store.symlink_path(&live)).expect("second registration");

    let (mut ew, stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(&b"y\n"[..]);
    let args = args_for_dir(&dir, false);
    let mut checked = Vec::new();
    let err = discard::execute_with(&mut ew, stdin, &store, &args, |name| {
        checked.push(name.clone());
        async move { Ok(name == "outrig-20260430T141907-9b1c") }
    })
    .await
    .expect_err("a live registration must prevent unlinking all registrations");
    drop(ew);

    assert!(err.to_string().contains(live.as_str()), "{err}");
    assert_eq!(
        checked,
        [format!("outrig-{stopped}"), format!("outrig-{live}")]
    );
    assert!(
        !drain(stderr_r).await.contains("Discard "),
        "no prompt on refusal"
    );
    assert!(link_exists(&store, &stopped));
    assert!(link_exists(&store, &live));
}

#[tokio::test]
async fn discard_session_dir_rechecks_all_dangling_containers_after_prompt() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, stopped, dir) = dangling_session(tmp.path());
    let live = SessionId("20260430T141907-9b1c".into());
    std::os::unix::fs::symlink(&dir, store.symlink_path(&live)).expect("second registration");

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(&b"y\n"[..]);
    let args = args_for_dir(&dir, false);
    let mut checked = Vec::new();
    let err = discard::execute_with(&mut ew, stdin, &store, &args, |name| {
        checked.push(name.clone());
        let running = checked.len() == 4;
        async move { Ok(running) }
    })
    .await
    .expect_err("a registration started during confirmation must be preserved");

    assert!(err.to_string().contains(live.as_str()), "{err}");
    assert_eq!(
        checked,
        [
            format!("outrig-{stopped}"),
            format!("outrig-{live}"),
            format!("outrig-{stopped}"),
            format!("outrig-{live}"),
        ]
    );
    assert!(link_exists(&store, &stopped));
    assert!(link_exists(&store, &live));
}

/// #1012: the link retains `..` even though the missing argument is normalized.
#[tokio::test]
async fn discard_session_dir_removes_a_relative_link_to_a_gone_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = dangling_session(tmp.path());
    let link = store.symlink_path(&sid);
    std::fs::remove_file(&link).expect("remove absolute registration");
    std::os::unix::fs::symlink("../scratch/run-x", &link).expect("relative registration");

    let (mut ew, stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&dir, true);
    let rc = discard::execute_with(&mut ew, stdin, &store, &args, |name| async move {
        assert_eq!(name, "outrig-20260501T141907-9b1c");
        Ok(false)
    })
    .await
    .expect("discard relative dangling registration");
    drop(ew);

    assert_eq!(rc, 0);
    assert!(!link_exists(&store, &sid));
    assert!(!dir.exists());
    let err = drain(stderr_r).await;
    assert!(
        err.contains(&format!("removed {} (symlink to missing ", link.display())),
        "{err}"
    );
}

#[tokio::test]
async fn discard_session_dir_that_never_existed_is_an_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, _dir) = dangling_session(tmp.path());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&tmp.path().join("typo"), true);
    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect_err("no such dir");
    assert!(link_exists(&store, &sid));
}

#[tokio::test]
async fn logs_names_a_gone_directory_rather_than_denying_the_session() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, _dir) = dangling_session(tmp.path());

    let err = outrig_cli::cli::resolve_session_arg(&store, sid.as_str()).expect_err("no record");
    let msg = err.to_string();
    assert!(msg.contains("no longer exists"), "{msg}");
    assert!(msg.contains("outrig discard"), "{msg}");
}

async fn clean_dangling(
    store: &SessionStore,
    args: &clean::CleanArgs,
    now: SystemTime,
    running: BTreeSet<String>,
) -> (i32, String) {
    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let rc = clean::execute_with(
        &mut ew,
        stdin,
        store,
        args,
        now,
        running,
        Vec::new(),
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);
    (rc, drain(stderr_r).await)
}

#[tokio::test]
async fn clean_removes_an_old_link_whose_directory_is_gone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, _dir) = dangling_session(tmp.path());

    // The link was just made, so it is old only against a far-future `now`.
    let (rc, err) = clean_dangling(
        &store,
        &clean_args(clean::DEFAULT_OLDER_THAN, true),
        clean_now() + days(3650),
        BTreeSet::new(),
    )
    .await;
    assert_eq!(rc, 0);
    assert!(err.contains("(directory gone)"), "{err}");
    assert!(!link_exists(&store, &sid), "{err}");
}

#[tokio::test]
async fn clean_keeps_a_young_link_and_a_running_one() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, _dir) = dangling_session(tmp.path());

    let (_, err) = clean_dangling(
        &store,
        &clean_args(clean::DEFAULT_OLDER_THAN, true),
        SystemTime::now(),
        BTreeSet::new(),
    )
    .await;
    assert!(link_exists(&store, &sid), "{err}");

    let running = BTreeSet::from([format!("outrig-{sid}")]);
    let (_, err) = clean_dangling(
        &store,
        &clean_args(days(1), true),
        clean_now() + days(3650),
        running,
    )
    .await;
    assert!(err.contains("skipped running sessions"), "{err}");
    assert!(link_exists(&store, &sid), "{err}");
}

#[tokio::test]
async fn discard_session_dir_accepts_a_relative_path_to_a_gone_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = dangling_session(tmp.path());
    let relative = pathdiff(&dir);

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&relative, true);
    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    assert!(!link_exists(&store, &sid));
}

/// `dir` spelled relative to the cwd, with `..` steps -- the form a user types.
fn pathdiff(dir: &std::path::Path) -> PathBuf {
    let cwd = std::env::current_dir().expect("cwd");
    let up = cwd.components().count() - 1;
    let mut out = PathBuf::new();
    for _ in 0..up {
        out.push("..");
    }
    out.join(dir.strip_prefix("/").expect("absolute"))
}

#[tokio::test]
async fn discard_session_dir_through_a_symlinked_ancestor_whose_destination_is_gone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let job = tmp.path().join("scratch/job");
    let alias = tmp.path().join("alias");
    std::fs::create_dir_all(&job).expect("job");
    std::os::unix::fs::symlink(&job, &alias).expect("alias");
    let store = SessionStore::new(tmp.path().join("sessions"));
    let sid = SessionId("20260501T141907-9b1c".into());
    store
        .create(&sid, Some(&alias.join("run")), &mut sample_session(&sid))
        .expect("create");
    std::fs::remove_dir_all(tmp.path().join("scratch")).expect("rm tree");

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&alias.join("run"), true);
    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("discard");
    assert!(!link_exists(&store, &sid));
}

// -------- #261: an unreadable session record --------

/// A session whose `session.json` was cut off mid-write, under an id that
/// encodes a start time well before `clean_now()`.
fn unreadable_session(root: &std::path::Path) -> (SessionStore, SessionId, PathBuf) {
    let store = SessionStore::new(root.join("sessions"));
    let sid = SessionId("20260501T141907-9b1c".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;
    let record = dir.join("session.json");
    let len = std::fs::metadata(&record).expect("stat").len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&record)
        .expect("open")
        .set_len(len / 2)
        .expect("truncate");
    (store, sid, dir)
}

/// `unreadable_session`, cut just past `container_name`, with that name set
/// to `container` -- an `outrig mcp --attach` record, which borrows one.
fn unreadable_session_naming(
    root: &std::path::Path,
    container: &str,
) -> (SessionStore, SessionId, PathBuf) {
    let store = SessionStore::new(root.join("sessions"));
    let sid = SessionId("20260501T141907-9b1c".into());
    let mut session = sample_session(&sid);
    session.container_name = container.to_string();
    let dir = store.create(&sid, None, &mut session).expect("create").0;
    let record = dir.join("session.json");
    let text = std::fs::read_to_string(&record).expect("read");
    let cut = text.find("\"image_tag\"").expect("image_tag") - 1;
    std::fs::write(&record, &text[..cut]).expect("truncate");
    (store, sid, dir)
}

#[tokio::test]
async fn discard_by_id_removes_an_unreadable_record_and_says_why() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = unreadable_session(tmp.path());

    let (mut ew, stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(&b"y\n"[..]);
    let args = args_for_id(sid.as_str(), false);
    discard::execute_with(&mut ew, stdin, &store, &args, |name| async move {
        assert_eq!(name, "outrig-20260501T141907-9b1c");
        Ok(false)
    })
    .await
    .expect("discard");
    drop(ew);

    assert!(!dir.exists(), "the unreadable record should be removed");
    let err = drain(stderr_r).await;
    assert!(err.contains("session.json is unreadable"), "{err}");
    assert!(!err.contains("configuration:"), "{err}");
}

#[tokio::test]
async fn discard_by_id_refuses_an_unreadable_record_whose_container_runs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = unreadable_session(tmp.path());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    let err = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(true) })
        .await
        .expect_err("a running container refuses");
    assert!(err.to_string().contains("still running"), "{err}");
    assert!(dir.exists());
}

#[tokio::test]
async fn discard_session_dir_removes_an_unreadable_record() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, _sid, dir) = unreadable_session(tmp.path());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&dir, true);
    discard::execute_with(&mut ew, stdin, &store, &args, |name| async move {
        assert_eq!(name, "outrig-20260501T141907-9b1c");
        Ok(false)
    })
    .await
    .expect("discard");
    assert!(!dir.exists());
}

#[tokio::test]
async fn an_unreadable_record_is_not_blamed_on_the_configuration() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, _dir) = unreadable_session(tmp.path());

    let err = outrig_cli::cli::resolve_session_arg(&store, sid.as_str())
        .expect_err("the record cannot be read");
    let text = err.to_string();
    assert!(text.starts_with("session record "), "{text}");
    assert!(text.contains("is unreadable"), "{text}");
}

async fn run_clean(
    store: &SessionStore,
    args: &clean::CleanArgs,
    running: BTreeSet<String>,
    labeled: Vec<clean::LabeledContainer>,
) -> String {
    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    clean::execute_with(
        &mut ew,
        stdin,
        store,
        args,
        clean_now(),
        running,
        labeled,
        Vec::new(),
        no_removals,
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);
    drain(stderr_r).await
}

#[tokio::test]
async fn clean_yes_alone_leaves_an_unreadable_record_and_names_it() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = unreadable_session(tmp.path());

    let err = run_clean(
        &store,
        &clean_args(days(30), true),
        BTreeSet::new(),
        Vec::new(),
    )
    .await;
    assert!(dir.exists(), "-y must not remove what it cannot show");
    assert!(
        err.contains(sid.as_str()) && err.contains("--unreadable"),
        "{err}"
    );
}

#[tokio::test]
async fn clean_unreadable_removes_the_record_past_the_cutoff() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = unreadable_session(tmp.path());
    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(days(30), true)
    };

    let err = run_clean(&store, &args, BTreeSet::new(), Vec::new()).await;
    assert!(!dir.exists(), "{err}");
    assert!(err.contains("unreadable session record"), "{err}");
    assert!(err.contains(sid.as_str()), "{err}");
}

#[tokio::test]
async fn clean_unreadable_keeps_a_recent_record_and_a_running_one() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, _sid, dir) = unreadable_session(tmp.path());
    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(days(30), true)
    };

    // Younger than the cutoff relative to the encoded start time.
    let young = clean::CleanArgs {
        older_than: days(100_000),
        ..clean_args(days(1), true)
    };
    let young = clean::CleanArgs {
        unreadable: true,
        ..young
    };
    run_clean(&store, &young, BTreeSet::new(), Vec::new()).await;
    assert!(dir.exists(), "a record inside the cutoff stays");

    let running = BTreeSet::from(["outrig-20260501T141907-9b1c".to_string()]);
    let err = run_clean(&store, &args, running, Vec::new()).await;
    assert!(dir.exists(), "a running session's record stays");
    assert!(err.contains("skipped running sessions"), "{err}");
}

#[tokio::test]
async fn clean_never_removes_an_unreadable_entry_that_is_not_a_session_id() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = SessionStore::new(tmp.path().join("sessions"));
    let dir = tmp.path().join("sessions").join("not-a-session");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("session.json"), b"{").expect("write");
    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(days(30), true)
    };

    run_clean(&store, &args, BTreeSet::new(), Vec::new()).await;
    assert!(dir.exists());
}

#[tokio::test]
async fn clean_does_not_sweep_the_container_of_a_record_it_kept() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, _dir) = unreadable_session(tmp.path());
    let stopped = clean::LabeledContainer {
        name: format!("outrig-{sid}"),
        session_label: sid.to_string(),
        sidecar_label: None,
        running: false,
        created: Some(clean_now() - days(40)),
    };

    // `no_removals` panics if the container were handed to `podman rm`.
    run_clean(
        &store,
        &clean_args(days(30), true),
        BTreeSet::new(),
        vec![stopped],
    )
    .await;
}

#[tokio::test]
async fn an_unreadable_attach_record_is_checked_by_its_borrowed_container() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = unreadable_session_naming(tmp.path(), "borrowed-db");

    // discard asks about the container the record named, not outrig-<sid>.
    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    let err = discard::execute_with(&mut ew, stdin, &store, &args, |name| async move {
        Ok(name == "borrowed-db")
    })
    .await
    .expect_err("the borrowed container is running");
    assert!(err.to_string().contains("borrowed-db"), "{err}");
    assert!(dir.exists());

    // clean sees it among the running containers, too.
    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(days(30), true)
    };
    let running = BTreeSet::from(["borrowed-db".to_string()]);
    let err = run_clean(&store, &args, running, Vec::new()).await;
    assert!(dir.exists(), "{err}");
    assert!(err.contains("skipped running sessions"), "{err}");
}

#[tokio::test]
async fn clean_keeps_an_unreadable_record_that_does_not_name_its_container() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, _sid, dir) = unreadable_session(tmp.path());
    // The issue's repro: cut before `container_name` is reached.
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("session.json"))
        .expect("open")
        .set_len(60)
        .expect("truncate");
    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(days(30), true)
    };

    let err = run_clean(&store, &args, BTreeSet::new(), Vec::new()).await;
    assert!(dir.exists(), "{err}");
    assert!(err.contains("does not say which container"), "{err}");
}

#[tokio::test]
async fn clean_does_not_take_a_short_timestamp_for_a_session_id() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = SessionStore::new(tmp.path().join("sessions"));
    let dir = tmp.path().join("sessions").join("20260501T14190-9b1c");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("session.json"), b"{").expect("write");
    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(days(30), true)
    };

    run_clean(&store, &args, BTreeSet::new(), Vec::new()).await;
    assert!(dir.exists());
}

#[tokio::test]
async fn clean_unreadable_sweeps_the_removed_records_stopped_container() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (store, sid, dir) = unreadable_session_naming(tmp.path(), "outrig-20260501T141907-9b1c");
    let stopped = clean::LabeledContainer {
        name: format!("outrig-{sid}"),
        session_label: sid.to_string(),
        sidecar_label: None,
        running: false,
        created: Some(clean_now() - days(40)),
    };
    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(days(30), true)
    };

    let (mut ew, stderr_r) = duplex(8192);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    clean::execute_with(
        &mut ew,
        stdin,
        &store,
        &args,
        clean_now(),
        BTreeSet::new(),
        vec![stopped],
        Vec::new(),
        |names| async move {
            assert_eq!(names, vec!["outrig-20260501T141907-9b1c".to_string()]);
            Ok(Vec::new())
        },
        no_build_removals,
        no_recheck_running,
    )
    .await
    .expect("clean");
    drop(ew);
    assert!(!dir.exists(), "{}", drain(stderr_r).await);
}

#[tokio::test]
async fn discard_yes_still_warns_when_an_unreadable_record_names_no_container() {
    for by_dir in [false, true] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (store, sid, dir) = unreadable_session(tmp.path());
        std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("session.json"))
            .expect("open")
            .set_len(60)
            .expect("truncate");

        let (mut ew, stderr_r) = duplex(4096);
        let stdin = tokio::io::BufReader::new(tokio::io::empty());
        let args = if by_dir {
            args_for_dir(&dir, true)
        } else {
            args_for_id(sid.as_str(), true)
        };
        discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
            .await
            .expect("discard");
        drop(ew);

        let err = drain(stderr_r).await;
        assert!(
            err.contains("does not name its container") && err.contains("outrig-20260501T141907"),
            "by_dir={by_dir}: {err}"
        );
        assert!(!dir.exists());
    }
}

// -------- #366: a session still building its image is protected --------

/// The window the issue describes: the record is on disk with `ended_at:
/// None`, the launch holds its claim, and the container named in the record
/// does not exist yet because the image is still building. `podman inspect`
/// on a container that does not exist reads as "not running", so every
/// `is_running`/`running` hook below says so, exactly as podman would.
fn building_session(root: &std::path::Path, now: SystemTime) -> (SessionStore, SessionId, PathBuf) {
    let store = SessionStore::new(root.to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    // Aged well past any cutoff, so nothing but liveness keeps `clean` off
    // it. The real window is minutes long and the cutoff can be `1m`; this
    // is the same condition without the wait.
    let (dir, lock) = store
        .create(&sid, None, &mut session_with_age(&sid, now, days(40), None))
        .expect("create");
    assert!(
        lock.is_some(),
        "the fixture needs a real claim to be testing anything"
    );
    // Leaked rather than returned: the launch holds it for the whole of the
    // command under test, and the test's assertions are about what that
    // command did. Each case gets a fresh tempdir, which goes away with it.
    std::mem::forget(lock);
    (store, sid, dir)
}

#[tokio::test]
/// `outrig discard <id>` during an image build. Before the fix this passed
/// its only check -- the record's container is not running -- and removed
/// the record of a launch that was still going.
async fn discard_refuses_a_session_whose_image_is_still_building() {
    let root = tempfile::tempdir().expect("tempdir root");
    let (store, sid, dir) = building_session(root.path(), SystemTime::now());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    let err = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect_err("a launch still holding its session must not be discarded");
    drop(ew);

    let msg = format!("{err}");
    assert!(msg.contains("still running"), "{msg}");
    assert!(
        msg.contains(&dir.display().to_string()),
        "the refusal should name what is held: {msg}"
    );
    assert!(dir.exists(), "the record must survive the refusal");
    assert!(
        dir.join("session.json").exists(),
        "and so must the record itself"
    );
}

#[tokio::test]
/// The same window reached through `discard --session-dir <dir>`, which
/// resolves the session by path rather than by id.
async fn discard_by_dir_refuses_a_session_whose_image_is_still_building() {
    let root = tempfile::tempdir().expect("tempdir root");
    let (store, _sid, dir) = building_session(root.path(), SystemTime::now());

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_dir(&dir, true);
    let err = discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect_err("--session-dir must refuse it too");
    drop(ew);

    assert!(format!("{err}").contains("still running"), "{err}");
    assert!(dir.join("session.json").exists());
}

#[tokio::test]
/// `outrig clean --older-than 1m --yes` during a three-minute build. The
/// cutoff is short enough to reach the record, and before the fix only the
/// container check stood between it and removal.
async fn clean_skips_a_session_whose_image_is_still_building() {
    let root = tempfile::tempdir().expect("tempdir root");
    let now = clean_now();
    let (store, sid, dir) = building_session(root.path(), now);

    // No running containers at all: the build has not started one.
    let err = run_clean(
        &store,
        &clean_args(Duration::from_secs(60), true),
        BTreeSet::new(),
        Vec::new(),
    )
    .await;

    assert!(dir.exists(), "the record of a live launch must remain");
    assert!(err.contains("skipped running sessions"), "{err}");
    assert!(err.contains(sid.as_str()), "{err}");
}

#[tokio::test]
/// The claim covers a record too damaged to parse as well -- `clean
/// --unreadable` ages those by the id in the directory name and would
/// otherwise remove one whose launch is still writing it.
async fn clean_unreadable_skips_a_record_with_a_live_owner() {
    let root = tempfile::tempdir().expect("tempdir root");
    let (store, sid, dir) = building_session(root.path(), clean_now());
    let record = dir.join("session.json");
    let len = std::fs::metadata(&record).expect("stat").len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&record)
        .expect("open")
        .set_len(len / 2)
        .expect("truncate");

    let args = clean::CleanArgs {
        unreadable: true,
        ..clean_args(Duration::from_secs(60), true)
    };
    let err = run_clean(&store, &args, BTreeSet::new(), Vec::new()).await;

    assert!(dir.exists(), "a live owner outranks --unreadable");
    assert!(err.contains("skipped running sessions"), "{err}");
    assert!(err.contains(sid.as_str()), "{err}");
}

#[tokio::test]
/// The other side of the same rule: once the launch is gone, its record is
/// removable again -- including the one a killed `outrig run` left with
/// `ended_at: None` and no container, which has no owner to hold it and
/// would otherwise be unremovable forever.
async fn an_unfinalized_record_whose_launch_is_gone_is_still_removable() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let now = clean_now();
    let sid = SessionId("20260501T134412-3f2a".into());
    let (dir, lock) = store
        .create(&sid, None, &mut session_with_age(&sid, now, days(40), None))
        .expect("create");
    // What the kernel does when the launching process dies, by SIGKILL or
    // otherwise: the claim goes with it.
    drop(lock);

    let err = run_clean(
        &store,
        &clean_args(Duration::from_secs(60), true),
        BTreeSet::new(),
        Vec::new(),
    )
    .await;

    assert!(!dir.exists(), "an ownerless record is removable: {err}");
}

#[tokio::test]
/// And the same record through `discard`, which has no cutoff at all.
async fn discard_removes_an_unfinalized_record_whose_launch_is_gone() {
    let root = tempfile::tempdir().expect("tempdir root");
    let store = SessionStore::new(root.path().to_path_buf());
    let sid = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&sid, None, &mut sample_session(&sid))
        .expect("create")
        .0;

    let (mut ew, _stderr_r) = duplex(4096);
    let stdin = tokio::io::BufReader::new(tokio::io::empty());
    let args = args_for_id(sid.as_str(), true);
    discard::execute_with(&mut ew, stdin, &store, &args, |_| async { Ok(false) })
        .await
        .expect("no owner, no container: removable");
    drop(ew);

    assert!(!dir.exists());
}
