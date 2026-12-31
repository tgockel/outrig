//! #639: use an isolated TMPDIR, never the developer's actual fallback root.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::process::Command;

use outrig::config::Config;
use outrig::harness::SessionBuilder;

#[test]
fn unsafe_fallbacks_stop_before_session_launch() {
    for kind in [
        "writable",
        "group-writable",
        "symlink",
        "file",
        "foreign-owner",
    ] {
        if kind == "foreign-owner" && !nix::unistd::geteuid().is_root() {
            // The unit test injects a different effective uid without needing chown.
            continue;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("outrig-sessions");
        match kind {
            "symlink" => symlink(temp.path(), &root).unwrap(),
            "file" => std::fs::write(&root, "keep").unwrap(),
            _ => {
                std::fs::create_dir(&root).unwrap();
                let mode = if kind == "group-writable" {
                    0o770
                } else {
                    0o777
                };
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
                if kind == "foreign-owner" {
                    std::os::unix::fs::chown(&root, Some(1), None).unwrap();
                }
            }
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "refused_session_child",
                "--ignored",
                "--nocapture",
            ])
            .env("TMPDIR", temp.path())
            .env("OUTRIG_TEST_ROOT_KIND", kind)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{kind}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_dir(temp.path()).unwrap().count(),
            1,
            "a refused root starts nothing and creates no sibling files"
        );
    }
}

#[tokio::test]
#[ignore = "run by unsafe_fallbacks_stop_before_session_launch with an isolated TMPDIR"]
async fn refused_session_child() {
    let kind = std::env::var("OUTRIG_TEST_ROOT_KIND").unwrap();
    let mut config = Config::default();
    config.default_image = Some("unused-image".into());
    let error = match SessionBuilder::new(config, None, None)
        .no_primary()
        .record_events()
        .start()
        .await
    {
        Ok(_) => panic!("an unsafe root must not start a session"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("unsafe temporary session root"), "{error}");
    let expected = match kind.as_str() {
        "writable" | "group-writable" => "writable by group or others",
        "foreign-owner" => "owned by uid 1",
        _ => "not a directory",
    };
    assert!(error.contains(expected), "{error}");
    let root = std::env::temp_dir().join("outrig-sessions");
    if root.is_dir() && kind != "symlink" {
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
    }
}
