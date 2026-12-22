//! Image architecture checks must not add build history to verbose session logs.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use outrig::Transcript;
use outrig::image::{ImageTag, read_image_entrypoint_cmd};
use serde_json::json;

const CHILD: &str = "OUTRIG_TEST_IMAGE_HISTORY_LOG";
const TEST: &str = "launch_metadata_excludes_history_from_transcript_and_verbose_stderr";
const HISTORY_SECRET: &str = "history-only-build-argument-sentinel";

// Implement the old full-image template as well as the restricted projection:
// the regression must fail on leaked output, not just on an unexpected argv.
const PODMAN: &str = r#"#!/bin/sh
set -eu
[ "$#" -eq 5 ]
[ "$1 $2 $3 $4" = 'image inspect cached-server:latest --format' ]
printf 'inspect\n' >> "$OUTRIG_TEST_IMAGE_HISTORY_LOG/calls"
case "$5" in
  '{"Architecture":{{json .Architecture}},"Config":{{json .Config}}}')
    /bin/cat "$OUTRIG_TEST_IMAGE_HISTORY_LOG/projected.json" ;;
  '{{json .}}')
    /bin/cat "$OUTRIG_TEST_IMAGE_HISTORY_LOG/image.json" ;;
  *) echo 'unexpected inspection template' >&2; exit 42 ;;
esac
"#;

#[tokio::test(flavor = "current_thread")]
async fn launch_metadata_excludes_history_from_transcript_and_verbose_stderr() {
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        // Mirror to real stderr, as CLI -v does. The parent captures that fd;
        // libtest's print capture and a tracing subscriber would not see it.
        let transcript = Transcript::create(&root.join("container.log"), true)
            .await
            .unwrap();
        let (entrypoint, cmd) =
            read_image_entrypoint_cmd(&ImageTag::new("cached-server:latest"), Some(&transcript))
                .await
                .unwrap();
        assert_eq!(entrypoint, ["node"]);
        assert_eq!(cmd, ["/app/server.js"]);
        return;
    }

    let root = tempfile::tempdir().unwrap();
    // Build arguments can survive only in History.created_by, even when RUN
    // prints nothing and Config.Env carries no secret. Derive both fake
    // responses from the same image to keep that distinction explicit.
    let image = json!({
        "Architecture": "amd64",
        "Config": {
            "Entrypoint": ["node"],
            "Cmd": ["/app/server.js"],
            "Env": ["PATH=/usr/bin"]
        },
        "History": [{"created_by": format!("/bin/sh -c TOKEN={HISTORY_SECRET} true")}]
    });
    let projected = json!({"Architecture": image["Architecture"], "Config": image["Config"]});
    std::fs::write(root.path().join("image.json"), image.to_string()).unwrap();
    std::fs::write(root.path().join("projected.json"), projected.to_string()).unwrap();
    let podman = root.path().join("podman");
    std::fs::write(&podman, PODMAN).unwrap();
    std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Set PATH only on the child, without mutating the test process's env.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env(CHILD, root.path())
        .env("PATH", root.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "{}\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    let log = std::fs::read_to_string(root.path().join("container.log")).unwrap();
    for (name, text) in [("transcript", &log), ("verbose stderr", &stderr)] {
        assert!(
            text.contains("[podman] $ podman image inspect"),
            "{name}: {text}"
        );
        assert!(text.contains(r#""Architecture":"amd64""#), "{name}: {text}");
        assert!(text.contains(r#""Entrypoint":["node"]"#), "{name}: {text}");
        assert!(
            !text.contains(HISTORY_SECRET),
            "history leaked to {name}: {text}"
        );
        assert!(
            !text.contains("created_by"),
            "history leaked to {name}: {text}"
        );
    }
    assert_eq!(stderr, log, "-v must mirror the recorded output");
    assert_eq!(
        std::fs::read_to_string(root.path().join("calls")).unwrap(),
        "inspect\n"
    );
}
