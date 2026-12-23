//! The proof launcher must do no engine work before its creator is durably recorded.
//! No real Podman or FUSE: a fake engine records any premature startup attempt.
#![cfg(feature = "resource-proof")]

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const NONCE: &str = "0123456789abcdef0123456789abcdef";

struct Helper(Child);

impl Helper {
    fn start(root: &Path) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_outrig"))
                .args(["__resource-proof-session", NONCE])
                .arg(root.join("mount"))
                .arg(root.join("logs"))
                .args(["proof-primary", "proof-sidecar", "await-start"])
                .env("PATH", root)
                .env("OUTRIG_PROOF_TEST_CALLS", root.join("engine-called"))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("start proof helper"),
        )
    }

    fn finish(&mut self, input: &[u8]) -> ExitStatus {
        let mut stdin = self.0.stdin.take().unwrap();
        stdin.write_all(input).expect("send bootstrap");
        drop(stdin);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.0.try_wait().expect("poll helper") {
                return status;
            }
            assert!(Instant::now() < deadline, "helper did not exit after EOF");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("mount")).unwrap();
    let podman = root.path().join("podman");
    std::fs::write(
        &podman,
        "#!/bin/sh\nprintf invoked > \"$OUTRIG_PROOF_TEST_CALLS\"\nexit 42\n",
    )
    .unwrap();
    std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
    root
}

fn frame(version: u32, nonce: &str, op: &str) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&serde_json::json!({
        "version": version, "nonce": nonce, "op": op,
    }))
    .unwrap();
    bytes.push(b'\n');
    bytes
}

#[test]
fn pre_authorization_eof_exits_without_starting_a_session() {
    let root = fixture();
    let mut helper = Helper::start(root.path());
    assert!(helper.finish(b"").success());
    assert!(!root.path().join("engine-called").exists());
    assert!(!root.path().join("logs").exists());
}

#[test]
fn invalid_authorization_cannot_reach_the_engine() {
    for input in [
        frame(99, NONCE, "start"),
        frame(1, "wrong-session", "start"),
        frame(1, NONCE, "stop"),
        b"not a frame\n".to_vec(),
    ] {
        let root = fixture();
        let mut helper = Helper::start(root.path());
        assert!(!helper.finish(&input).success());
        assert!(!root.path().join("engine-called").exists());
        assert!(!root.path().join("logs").exists());
    }
}

#[test]
fn matching_start_authorization_reaches_the_engine() {
    let root = fixture();
    let mut helper = Helper::start(root.path());
    // The fake engine refuses startup. Reaching it, rather than succeeding, proves the grant.
    assert!(!helper.finish(&frame(1, NONCE, "start")).success());
    assert!(root.path().join("engine-called").exists());
}
