//! Checkpoint discovery and inspection need neither a container nor a model.
use std::path::Path;

use clap::Parser;
use outrig_cli::cli::{logs, ls};
use outrig_cli::session::{SessionId, SessionStore};
use serde_json::{Value, json};

mod common;

fn manifest(owner: &str, sequence: u64, status: &str) -> Value {
    let mut publication = json!({"status": status});
    if matches!(status, "failed" | "uncertain") {
        publication["cause"] = json!("test publication problem");
    }
    json!({
        "version": 1, "identity": format!("{owner}-{sequence}"), "sequence": sequence,
        "created_at": "2026-05-01T14:00:00Z", "publication": publication,
        "checkpoint": null
    })
}

fn write_manifest(session: &Path, directory: &str, value: Value) {
    let dir = session.join("continuation").join(directory);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn ls_lists_checkpoint_sequences_numerically_and_reads_times_and_outcomes_from_manifests() {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(root.path().to_path_buf());
    let id = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&id, None, &mut common::sample_session(&id))
        .unwrap()
        .0;
    write_manifest(&dir, "10", manifest(id.as_str(), 10, "committed"));
    write_manifest(&dir, "2", manifest(id.as_str(), 2, "uncertain"));
    write_manifest(
        &dir,
        &format!("staging/{id}-1"),
        manifest(id.as_str(), 1, "failed"),
    );
    write_manifest(
        &dir,
        &format!("staging/{id}-3"),
        manifest(id.as_str(), 3, "staged"),
    );
    // Neither a temporary publication directory nor latest.json is a checkpoint.
    write_manifest(&dir, ".publish-4", manifest(id.as_str(), 4, "committed"));
    std::fs::write(dir.join("continuation/latest.json"), "not JSON").unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        ls::execute_with(&mut out, &mut err, &store).await.unwrap(),
        0
    );
    let out = String::from_utf8(out).unwrap();
    assert!(err.is_empty(), "{err:?}");
    assert!(out.contains(&format!("Checkpoints for {id}:")), "{out}");
    let rows: Vec<Vec<_>> = out
        .lines()
        .filter(|line| line.starts_with("  "))
        .skip(1)
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(
        rows.iter().map(|row| row[0]).collect::<Vec<_>>(),
        ["1", "2", "3", "10"]
    );
    for row in &rows {
        assert_eq!(&row[1..3], ["2026-05-01", "14:00:00"]);
    }
    assert_eq!(
        rows.iter().map(|row| row[3]).collect::<Vec<_>>(),
        ["failed", "uncertain", "staged", "committed"]
    );
}

#[tokio::test]
async fn listings_skip_bad_manifests_but_keep_sessions_logs_and_other_checkpoints() {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(root.path().to_path_buf());
    let id = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&id, None, &mut common::sample_session(&id))
        .unwrap()
        .0;
    write_manifest(&dir, "1", manifest(id.as_str(), 1, "committed"));
    write_manifest(&dir, "2", manifest(id.as_str(), 2, "staged"));
    std::fs::write(dir.join("continuation/2/manifest.json"), "{").unwrap();
    write_manifest(&dir, "3", manifest(id.as_str(), 99, "committed"));
    std::fs::create_dir_all(dir.join("logs")).unwrap();
    std::fs::write(dir.join("logs/fs.stderr"), "hello").unwrap();
    for listing_logs in [false, true] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        if listing_logs {
            logs::execute_with(&mut out, &mut err, &dir.join("logs"), None, false)
                .await
                .unwrap();
        } else {
            ls::execute_with(&mut out, &mut err, &store).await.unwrap();
        }
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        assert!(out.contains("committed"), "{out}");
        assert!(
            out.contains(if listing_logs { "fs" } else { id.as_str() }),
            "{out}"
        );
        assert!(
            err.contains("skipping checkpoint") && err.contains("2/manifest.json"),
            "{err}"
        );
        assert!(err.contains("identity does not match"), "{err}");
    }
}

#[tokio::test]
async fn logs_lists_checkpoints_even_when_no_logs_directory_exists() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), "1", manifest("engine", 1, "committed"));
    let mut out = Vec::new();
    let mut err = Vec::new();
    logs::execute_with(&mut out, &mut err, &dir.path().join("logs"), None, false)
        .await
        .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("committed"));
    assert!(
        String::from_utf8(err)
            .unwrap()
            .contains("no logs directory")
    );
}

#[tokio::test]
async fn ls_uses_the_store_link_not_a_stale_persisted_session_path() {
    let root = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let store = SessionStore::new(root.path().to_path_buf());
    let id = SessionId("20260501T134412-3f2a".into());
    let mut session = common::sample_session(&id);
    store
        .create(&id, Some(target.path()), &mut session)
        .unwrap();
    write_manifest(target.path(), "1", manifest(id.as_str(), 1, "committed"));
    session.session_dir = root.path().join("no-longer-here");
    std::fs::write(
        target.path().join("session.json"),
        serde_json::to_vec(&session).unwrap(),
    )
    .unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    ls::execute_with(&mut out, &mut err, &store).await.unwrap();
    assert!(String::from_utf8(out).unwrap().contains("committed"));
    assert!(err.is_empty());
}

#[tokio::test]
async fn logs_opens_only_the_selected_manifest_by_substring_or_explicit_directory() {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(root.path().to_path_buf());
    let id = SessionId("20260501T134412-3f2a".into());
    let dir = store
        .create(&id, None, &mut common::sample_session(&id))
        .unwrap()
        .0;
    let value = manifest(id.as_str(), 1, "committed");
    write_manifest(&dir, "1", value.clone());
    // Inspection must not open or print the payload at all, even if it is corrupt.
    std::fs::write(
        dir.join("continuation/1/package.json"),
        "PRIVATE FILES AND CONVERSATIONS",
    )
    .unwrap();
    write_manifest(&dir, "2", manifest(id.as_str(), 2, "committed"));
    std::fs::write(dir.join("continuation/2/manifest.json"), "{").unwrap();
    for args in [
        vec![
            "logs",
            "134412",
            "--session-root",
            root.path().to_str().unwrap(),
            "--checkpoint",
            "1",
        ],
        vec![
            "logs",
            "--session-dir",
            dir.to_str().unwrap(),
            "--checkpoint",
            "1",
        ],
    ] {
        let output = common::run_outrig_output(root.path(), &args, &[]).await;
        assert!(output.status.success(), "{:?}", output);
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            value
        );
        assert!(output.stderr.is_empty(), "{:?}", output);
    }
}

#[tokio::test]
async fn old_checkpoints_remain_inspectable_with_unknown_unrecorded_facts() {
    let dir = tempfile::tempdir().unwrap();
    let checkpoint = json!({"session": "engine", "sequence": 7, "since": 222,
        "digest": "abc", "resumed_from": null});
    let published = dir.path().join("continuation/7");
    std::fs::create_dir_all(&published).unwrap();
    std::fs::write(
        published.join("checkpoint.json"),
        serde_json::to_vec(&checkpoint).unwrap(),
    )
    .unwrap();
    let output = common::run_outrig_output(
        dir.path(),
        &[
            "logs",
            "--session-dir",
            dir.path().to_str().unwrap(),
            "--checkpoint",
            "7",
        ],
        &[],
    )
    .await;
    assert!(output.status.success(), "{:?}", output);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["created_at"], Value::Null);
    assert_eq!(value["publication"]["status"], "unknown");
    assert_eq!(value["checkpoint"], checkpoint);
    assert_eq!(value["sequence"], 7); // not event sequence 222
    assert!(!published.join("manifest.json").exists());
}

#[tokio::test]
async fn logs_can_inspect_retained_staged_packages_including_legacy_ones() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(
        dir.path(),
        "staging/engine-1",
        manifest("engine", 1, "failed"),
    );
    let legacy = dir.path().join("continuation/staging/engine-2");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(
        legacy.join("package.json"),
        serde_json::to_vec(&json!({
            "manifest": {"identity": "engine-2", "sequence": 999},
            "files": {"secret": "DO NOT PRINT"}, "histories": {"private": "DO NOT PRINT"}
        }))
        .unwrap(),
    )
    .unwrap();
    for (sequence, status) in [("1", "failed"), ("2", "unknown")] {
        let output = common::run_outrig_output(
            dir.path(),
            &[
                "logs",
                "--session-dir",
                dir.path().to_str().unwrap(),
                "--checkpoint",
                sequence,
            ],
            &[],
        )
        .await;
        assert!(output.status.success(), "{:?}", output);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["publication"]["status"], status);
        assert!(
            !String::from_utf8(output.stdout)
                .unwrap()
                .contains("DO NOT PRINT")
        );
    }
}

#[tokio::test]
async fn selected_missing_corrupt_or_unsupported_checkpoints_are_actionable_errors() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), "1", manifest("engine", 1, "committed"));
    std::fs::write(dir.path().join("continuation/1/manifest.json"), "{").unwrap();
    let mut unsupported = manifest("engine", 3, "committed");
    unsupported["version"] = json!(99);
    write_manifest(dir.path(), "3", unsupported);
    for (sequence, diagnostic) in [
        ("1", "manifest.json"),
        ("2", "checkpoint 2 not found"),
        ("3", "unsupported inspection manifest version 99"),
    ] {
        let output = common::run_outrig_output(
            dir.path(),
            &[
                "logs",
                "--session-dir",
                dir.path().to_str().unwrap(),
                "--checkpoint",
                sequence,
            ],
            &[],
        )
        .await;
        assert!(!output.status.success(), "{:?}", output);
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{:?}",
            output
        );
    }
}

#[test]
fn checkpoint_selector_rejects_servers_follow_and_path_fragments() {
    for args in [
        vec!["logs", "session", "fs", "--checkpoint", "1"],
        vec!["logs", "session", "--follow", "--checkpoint", "1"],
        vec!["logs", "session", "--checkpoint", "../1"],
        vec!["logs", "session", "--checkpoint", "-1"],
    ] {
        assert!(logs::LogsArgs::try_parse_from(args).is_err());
    }
    assert!(logs::LogsArgs::try_parse_from(["logs", "session", "--checkpoint", "1"]).is_ok());
}

#[tokio::test]
async fn ls_rejects_record_ids_that_redirect_checkpoint_reads() {
    for linked in [false, true] {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("sessions");
        let store = SessionStore::new(root.clone());
        let victim = SessionId("victim".into());
        let victim_dir = store
            .create(&victim, None, &mut common::sample_session(&victim))
            .unwrap()
            .0;
        write_manifest(&victim_dir, "1", manifest(victim.as_str(), 1, "committed"));
        let outside = scratch.path().join("outside");
        write_manifest(&outside, "99", manifest("engine", 99, "failed"));
        for claimed in [
            "victim".to_string(),
            "../outside".into(),
            outside.display().to_string(),
        ] {
            let copied = SessionId("copied".into());
            let dir = if linked {
                let target = scratch.path().join("explicit-directory");
                std::fs::create_dir_all(&target).unwrap();
                std::os::unix::fs::symlink(&target, root.join("copied")).unwrap();
                target
            } else {
                let dir = root.join("copied");
                std::fs::create_dir(&dir).unwrap();
                dir
            };
            let mut session = common::sample_session(&copied);
            session.id = SessionId(claimed);
            std::fs::write(
                dir.join("session.json"),
                serde_json::to_vec(&session).unwrap(),
            )
            .unwrap();
            let listing = store.list().unwrap();
            assert_eq!(listing.sessions.len(), 1);
            assert_eq!(listing.sessions[0].id, victim);
            assert_eq!(listing.skipped.len(), 1);
            assert_eq!(listing.skipped[0].entry, "copied");
            assert_eq!(listing.skipped[0].linked, linked);
            let mut out = Vec::new();
            let mut err = Vec::new();
            ls::execute_with(&mut out, &mut err, &store).await.unwrap();
            let out = String::from_utf8(out).unwrap();
            let err = String::from_utf8(err).unwrap();
            assert_eq!(out.matches("Checkpoints for victim:").count(), 1, "{out}");
            assert!(!out.contains("failed") && !out.contains("copied"), "{out}");
            assert!(
                err.contains("skipping copied") && err.contains("does not match store entry"),
                "{err}"
            );
            if linked {
                std::fs::remove_file(root.join("copied")).unwrap();
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

fn checkpoint(owner: &str, sequence: u64) -> Value {
    json!({"session": owner, "sequence": sequence, "since": 17,
        "digest": "test-digest", "resumed_from": null})
}

#[tokio::test]
async fn copied_checkpoints_are_not_attributed_to_the_destination_session() {
    for kind in [
        "published",
        "staged",
        "legacy",
        "legacy-partial",
        "legacy-staged",
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("sessions");
        let store = SessionStore::new(root.clone());
        let id = SessionId("session-target".into());
        let target = store
            .create(&id, None, &mut common::sample_session(&id))
            .unwrap()
            .0;
        let source = scratch.path().join("record-free-copy");
        let directory = if kind.ends_with("staged") {
            "staging/session-source-1"
        } else {
            "1"
        };
        let from = source.join("continuation").join(directory);
        std::fs::create_dir_all(&from).unwrap();
        let (file, value) = match kind {
            "published" => {
                let mut value = manifest("session-source", 1, "failed");
                value["checkpoint"] = checkpoint("session-source", 1);
                ("manifest.json", value)
            }
            "staged" => ("manifest.json", manifest("session-source", 1, "staged")),
            "legacy" => ("checkpoint.json", checkpoint("session-source", 1)),
            _ => (
                "package.json",
                json!({"manifest": {"identity": "session-source-1"},
                "histories": {}, "files": {}}),
            ),
        };
        std::fs::write(from.join(file), serde_json::to_vec(&value).unwrap()).unwrap();
        let copied = target.join("continuation").join(directory);
        std::fs::create_dir_all(&copied).unwrap();
        std::fs::copy(from.join(file), copied.join(file)).unwrap();

        // A checkpoint from this session may still have an ancestor from another one.
        let mut local = manifest(id.as_str(), 2, "committed");
        local["checkpoint"] = checkpoint(id.as_str(), 2);
        let mut ancestor = checkpoint("session-source", 1);
        ancestor.as_object_mut().unwrap().remove("resumed_from");
        local["checkpoint"]["resumed_from"] = json!([ancestor]);
        write_manifest(&target, "2", local.clone());

        let mut out = Vec::new();
        let mut err = Vec::new();
        ls::execute_with(&mut out, &mut err, &store).await.unwrap();
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        assert!(
            out.contains("committed") && !out.contains("failed") && !out.contains("staged"),
            "{kind}: {out}"
        );
        assert!(
            err.contains("does not belong to session") && err.contains(id.as_str()),
            "{kind}: {err}"
        );

        // Substring lookup and explicit directories with a record enforce the same owner.
        for mut args in [
            vec!["logs", "target", "--session-root", root.to_str().unwrap()],
            vec!["logs", "--session-dir", target.to_str().unwrap()],
        ] {
            let listed = common::run_outrig_output(scratch.path(), &args, &[]).await;
            assert!(listed.status.success(), "{kind}: {listed:?}");
            let out = String::from_utf8_lossy(&listed.stdout);
            assert!(
                out.contains("committed") && !out.contains("failed") && !out.contains("staged"),
                "{kind}: {out}"
            );
            assert!(
                String::from_utf8_lossy(&listed.stderr).contains("does not belong to session"),
                "{kind}: {listed:?}"
            );
            args.extend(["--checkpoint", "1"]);
            let selected = common::run_outrig_output(scratch.path(), &args, &[]).await;
            assert!(!selected.status.success(), "{kind}: {selected:?}");
            assert!(selected.stdout.is_empty(), "{kind}: {selected:?}");
            let diagnostic = if kind.ends_with("staged") {
                "checkpoint 1 not found"
            } else {
                "does not belong to session"
            };
            assert!(
                String::from_utf8_lossy(&selected.stderr).contains(diagnostic),
                "{kind}: {selected:?}"
            );
            *args.last_mut().unwrap() = "2";
            let selected = common::run_outrig_output(scratch.path(), &args, &[]).await;
            assert!(selected.status.success(), "{kind}: {selected:?}");
            assert_eq!(
                serde_json::from_slice::<Value>(&selected.stdout).unwrap(),
                local
            );
        }

        // A record-free directory remains inspectable; its basename is not an owner.
        // Supplying the correct owner record also keeps every legacy form readable.
        for recorded in [false, true] {
            if recorded {
                std::fs::write(source.join("session.json"), br#"{"id":"session-source"}"#).unwrap();
            }
            let selected = common::run_outrig_output(
                scratch.path(),
                &[
                    "logs",
                    "--session-dir",
                    source.to_str().unwrap(),
                    "--checkpoint",
                    "1",
                ],
                &[],
            )
            .await;
            assert!(selected.status.success(), "{kind}: {selected:?}");
            let output: Value = serde_json::from_slice(&selected.stdout).unwrap();
            assert_eq!(output["identity"], "session-source-1");
        }
    }
}

#[tokio::test]
async fn an_embedded_checkpoint_cannot_claim_a_different_session() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("session.json"), br#"{"id":"local"}"#).unwrap();
    let mut value = manifest("local", 1, "committed");
    value["checkpoint"] = checkpoint("foreign", 1);
    write_manifest(dir.path(), "1", value);
    let selected = common::run_outrig_output(
        dir.path(),
        &[
            "logs",
            "--session-dir",
            dir.path().to_str().unwrap(),
            "--checkpoint",
            "1",
        ],
        &[],
    )
    .await;
    assert!(!selected.status.success(), "{selected:?}");
    assert!(selected.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&selected.stderr).contains("checkpoint identity does not match"),
        "{selected:?}"
    );
}

#[tokio::test]
async fn an_unreadable_owner_record_is_not_treated_as_a_record_free_directory() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), "1", manifest("foreign", 1, "committed"));
    std::fs::create_dir(dir.path().join("logs")).unwrap();
    std::fs::write(dir.path().join("logs/fs.stderr"), "server log").unwrap();
    for record in ["{", "{}"] {
        std::fs::write(dir.path().join("session.json"), record).unwrap();
        let mut args = vec!["logs", "--session-dir", dir.path().to_str().unwrap()];
        let listed = common::run_outrig_output(dir.path(), &args, &[]).await;
        assert!(listed.status.success(), "{listed:?}");
        assert!(String::from_utf8_lossy(&listed.stdout).contains("fs"));
        assert!(!String::from_utf8_lossy(&listed.stdout).contains("committed"));
        assert!(String::from_utf8_lossy(&listed.stderr).contains("skipping checkpoints"));
        assert!(
            String::from_utf8_lossy(&listed.stderr).contains("cannot read checkpoint owner"),
            "{listed:?}"
        );
        args.extend(["--checkpoint", "1"]);
        let selected = common::run_outrig_output(dir.path(), &args, &[]).await;
        assert!(!selected.status.success(), "{selected:?}");
        assert!(selected.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&selected.stderr).contains("cannot read checkpoint owner"),
            "{selected:?}"
        );
    }
    std::fs::remove_file(dir.path().join("session.json")).unwrap();
    std::os::unix::fs::symlink("missing-record", dir.path().join("session.json")).unwrap();
    let selected = common::run_outrig_output(
        dir.path(),
        &[
            "logs",
            "--session-dir",
            dir.path().to_str().unwrap(),
            "--checkpoint",
            "1",
        ],
        &[],
    )
    .await;
    assert!(!selected.status.success(), "{selected:?}");
    assert!(selected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&selected.stderr).contains("session.json"));

    // Server stderr is not checkpoint inspection and still needs no readable record.
    let mut out = Vec::new();
    let mut err = Vec::new();
    logs::execute_with(
        &mut out,
        &mut err,
        &dir.path().join("logs"),
        Some("fs"),
        false,
    )
    .await
    .unwrap();
    assert_eq!(out, b"server log");
}

#[tokio::test]
async fn known_owner_selection_ignores_foreign_and_corrupt_staged_siblings() {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(root.path().to_path_buf());
    let id = SessionId("session-owner".into());
    let dir = store
        .create(&id, None, &mut common::sample_session(&id))
        .unwrap()
        .0;
    let own = manifest(id.as_str(), 1, "staged");
    write_manifest(&dir, "staging/session-owner-1", own.clone());
    write_manifest(&dir, "staging/other-1", manifest("other", 1, "failed"));
    write_manifest(&dir, "staging/broken-1", manifest("broken", 1, "failed"));
    std::fs::write(dir.join("continuation/staging/broken-1/manifest.json"), "{").unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    ls::execute_with(&mut out, &mut err, &store).await.unwrap();
    assert!(String::from_utf8(out).unwrap().contains("staged"));
    assert_eq!(
        String::from_utf8(err)
            .unwrap()
            .matches("skipping checkpoint")
            .count(),
        2
    );
    for args in [
        vec![
            "logs",
            id.as_str(),
            "--session-root",
            root.path().to_str().unwrap(),
            "--checkpoint",
            "1",
        ],
        vec![
            "logs",
            "owner",
            "--session-root",
            root.path().to_str().unwrap(),
            "--checkpoint",
            "1",
        ],
        vec![
            "logs",
            "--session-dir",
            dir.to_str().unwrap(),
            "--checkpoint",
            "1",
        ],
    ] {
        let output = common::run_outrig_output(root.path(), &args, &[]).await;
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            own
        );
    }
    // Failure in the owner's own directory is not replaced by a sibling's metadata.
    std::fs::write(
        dir.join("continuation/staging/session-owner-1/manifest.json"),
        "{",
    )
    .unwrap();
    let args = [
        "logs",
        "--session-dir",
        dir.to_str().unwrap(),
        "--checkpoint",
        "1",
    ];
    let damaged = common::run_outrig_output(root.path(), &args, &[]).await;
    assert!(!damaged.status.success(), "{damaged:?}");
    assert!(String::from_utf8_lossy(&damaged.stderr).contains("session-owner-1/manifest.json"));
    std::fs::remove_dir_all(dir.join("continuation/staging/session-owner-1")).unwrap();
    let missing = common::run_outrig_output(root.path(), &args, &[]).await;
    assert!(!missing.status.success(), "{missing:?}");
    assert!(String::from_utf8_lossy(&missing.stderr).contains("checkpoint 1 not found"));
}

#[tokio::test]
async fn record_free_staged_selection_still_requires_an_unambiguous_sequence() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(
        dir.path(),
        "staging/first-1",
        manifest("first", 1, "staged"),
    );
    let second = manifest("second", 1, "failed");
    write_manifest(dir.path(), "staging/second-1", second.clone());
    let args = [
        "logs",
        "--session-dir",
        dir.path().to_str().unwrap(),
        "--checkpoint",
        "1",
    ];
    let ambiguous = common::run_outrig_output(dir.path(), &args, &[]).await;
    assert!(!ambiguous.status.success(), "{ambiguous:?}");
    assert!(ambiguous.stdout.is_empty());
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("multiple staged checkpoints"));
    std::fs::remove_dir_all(dir.path().join("continuation/staging/first-1")).unwrap();
    let selected = common::run_outrig_output(dir.path(), &args, &[]).await;
    assert!(selected.status.success(), "{selected:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&selected.stdout).unwrap(),
        second
    );
}

#[tokio::test]
async fn exact_lookup_rejects_a_copied_record_before_trusting_its_checkpoint_owner() {
    for placement in ["directory", "link", "alias"] {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("sessions");
        let store = SessionStore::new(root.clone());
        let source = SessionId("session-source".into());
        let source_dir = store
            .create(&source, None, &mut common::sample_session(&source))
            .unwrap()
            .0;
        let saved = manifest(source.as_str(), 1, "committed");
        write_manifest(&source_dir, "1", saved);
        let copied = SessionId("session-target".into());
        let target = if placement == "alias" {
            std::os::unix::fs::symlink(&source_dir, root.join(copied.as_str())).unwrap();
            source_dir.clone()
        } else if placement == "link" {
            let dir = scratch.path().join("copied-directory");
            std::fs::create_dir(&dir).unwrap();
            std::os::unix::fs::symlink(&dir, root.join(copied.as_str())).unwrap();
            dir
        } else {
            let dir = root.join(copied.as_str());
            std::fs::create_dir(&dir).unwrap();
            dir
        };
        if placement != "alias" {
            std::fs::copy(source_dir.join("session.json"), target.join("session.json")).unwrap();
            std::fs::create_dir_all(target.join("continuation/1")).unwrap();
            std::fs::copy(
                source_dir.join("continuation/1/manifest.json"),
                target.join("continuation/1/manifest.json"),
            )
            .unwrap();
        }
        let error = store.get_by_id(&copied).unwrap_err().to_string();
        assert!(error.contains("does not match store entry"), "{error}");
        let listing = store.list().unwrap();
        assert_eq!(listing.sessions.len(), 1);
        assert_eq!(listing.sessions[0].id, source);
        assert_eq!(listing.skipped.len(), 1);
        assert_eq!(listing.skipped[0].entry, copied.as_str());
        for query in [copied.as_str(), "target"] {
            let output = common::run_outrig_output(
                scratch.path(),
                &[
                    "logs",
                    query,
                    "--session-root",
                    root.to_str().unwrap(),
                    "--checkpoint",
                    "1",
                ],
                &[],
            )
            .await;
            assert!(!output.status.success(), "{output:?}");
            assert!(output.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("does not match store entry"),
                "{output:?}"
            );
        }
        // The real source remains addressable; no validation relies on the target basename.
        assert_eq!(store.get_by_id(&source).unwrap().1.id, source);
    }
}

#[tokio::test]
async fn an_explicit_owner_id_cannot_escape_the_staging_directory() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().join("session");
    std::fs::create_dir_all(dir.join("continuation/staging")).unwrap();
    for owner in [
        "../outside".to_string(),
        ".stage".to_string(),
        scratch.path().join("absolute").display().to_string(),
    ] {
        // Without the directory-name check, this path would be read successfully.
        let escaped = dir.join("continuation/staging").join(format!("{owner}-1"));
        std::fs::create_dir_all(&escaped).unwrap();
        std::fs::write(
            escaped.join("manifest.json"),
            serde_json::to_vec(&manifest(&owner, 1, "committed")).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_vec(&json!({"id": owner})).unwrap(),
        )
        .unwrap();
        let output = common::run_outrig_output(
            scratch.path(),
            &[
                "logs",
                "--session-dir",
                dir.to_str().unwrap(),
                "--checkpoint",
                "1",
            ],
            &[],
        )
        .await;
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("not a safe checkpoint directory name"),
            "{output:?}"
        );
    }
}
