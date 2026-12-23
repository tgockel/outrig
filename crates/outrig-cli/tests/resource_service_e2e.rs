//! Gated production-service test, not the backend proof. Requires local rootless Podman,
//! /dev/fuse, and a Python image. No ordinary launch path is enabled by this test.
#![cfg(feature = "e2e")]

use outrig::config::ResourcePolicy;
use outrig::resources::{
    ResourceLauncher, ResourceManager, ResourceServiceConfig, ResourceSpec, SourceAdmission,
};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

async fn output(command: &mut Command) -> std::process::Output {
    timeout(Duration::from_secs(90), command.output())
        .await
        .expect("engine command budget")
        .expect("engine command")
}
async fn line(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected: &str,
) {
    let value = timeout(Duration::from_secs(30), lines.next_line())
        .await
        .expect("consumer reply deadline")
        .unwrap();
    assert_eq!(value.as_deref(), Some(expected));
}

#[tokio::test(flavor = "multi_thread")]
async fn service_live_edits_union_two_binds_and_revoked_private_mapping() {
    let podman = std::env::var_os("OUTRIG_TEST_PODMAN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/bin/podman"));
    let image = std::env::var("OUTRIG_RESOURCE_TEST_IMAGE")
        .unwrap_or_else(|_| "docker.io/library/python:3.13-alpine".into());
    // Keep failure evidence and mounts: never recursively remove a potentially live mount.
    let root = tempfile::Builder::new()
        .prefix("outrig-resource-service-")
        .tempdir()
        .unwrap()
        .keep();
    eprintln!("resource service evidence: {}", root.display());
    for name in [
        "state/resources/docs",
        "state/resources/extra",
        "logs",
        "runtime",
        "low",
        "high",
    ] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    std::fs::write(root.join("low/file"), vec![b'l'; 4096]).unwrap();
    std::fs::write(root.join("high/file"), vec![b'h'; 4096]).unwrap();
    std::fs::write(
        root.join("high/denied"),
        b"not readable by the invoking user",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        root.join("high/denied"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    // Ownership comes from policy, never the backing inode. A namespace-root daemon must
    // also drop its DAC capabilities rather than use them to open this unreadable sibling.
    let changed = output(
        Command::new(&podman)
            .args(["unshare", "chown", "1:1"])
            .arg(root.join("high/file"))
            .arg(root.join("high/denied")),
    )
    .await;
    assert!(
        changed.status.success(),
        "{}",
        String::from_utf8_lossy(&changed.stderr)
    );
    let large = std::fs::File::create(root.join("high/large")).unwrap();
    large.set_len(1 << 30).unwrap();
    use std::os::unix::fs::FileExt;
    large.write_at(b"z", (1 << 30) - 1).unwrap();
    let resources = vec![
        ResourceSpec::new("docs", "/docs", vec![root.join("low")], Path::new("/")).unwrap(),
        ResourceSpec::new("extra", "/extra", vec![], Path::new("/")).unwrap(),
    ];
    let admission = SourceAdmission::new(
        &ResourcePolicy::new(vec![root.join("high")]),
        &root.join("state"),
        &root.join("logs"),
        &root.join("runtime"),
    )
    .unwrap();
    let config = ResourceServiceConfig {
        session_id: "resource-service-e2e".into(),
        resources,
        session_dir: root.join("state"),
        log_dir: root.join("logs"),
        runtime_dir: root.join("runtime"),
        mount_dir: root.join("state/resources"),
    };
    let launcher =
        ResourceLauncher::new(PathBuf::from(env!("CARGO_BIN_EXE_outrig")), podman.clone()).unwrap();
    let mut manager = ResourceManager::prepare(config, admission, &launcher).unwrap();
    let token = manager.identity().nonce.clone();
    let consumer = format!("outrig-resource-{token}-one");
    let second = format!("outrig-resource-{token}-two");
    std::fs::write(root.join("owner.json"), serde_json::to_vec(&serde_json::json!({"nonce":token,"pid":manager.identity().pid,"consumers":[consumer,second],"mountpoints":manager.identity().mountpoints})).unwrap()).unwrap();
    manager.start().unwrap();
    let grant = manager
        .add_agent("test-child", "docs", &root.join("high"))
        .unwrap();
    let bind = format!("{}:/docs:ro", root.join("state/resources/docs").display());
    let mut child = Command::new(&podman)
        .args([
            "run",
            "--rm",
            "-i",
            "--name",
            &consumer,
            "--userns=keep-id",
            "-v",
            &bind,
            &image,
            "python3",
            "-u",
            "-c",
            CONSUMER,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    line(&mut lines, "READY").await;
    std::fs::write(root.join("high/later"), b"live").unwrap();
    input.write_all(b"edit\n").await.unwrap();
    line(&mut lines, "EDITED").await;
    let result = output(Command::new(&podman).args([
        "run",
        "--rm",
        "--name",
        &second,
        "--userns=keep-id",
        "-v",
        &bind,
        &image,
        "python3",
        "-c",
        "assert open('/docs/later').read() == 'live'",
    ]))
    .await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    manager
        .remove_agent("another-child", grant.source_id)
        .unwrap();
    input.write_all(b"revoke\n").await.unwrap();
    line(&mut lines, "REVOKED").await;
    let again = manager
        .add_agent("test-child", "docs", &root.join("high"))
        .unwrap();
    assert_ne!(again.source_id, grant.source_id);
    input.write_all(b"readd\n").await.unwrap();
    assert!(
        timeout(Duration::from_secs(30), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    manager.health().unwrap();
    manager.shutdown().unwrap();
    // Explicitly owned cleanup, only after both --rm consumers have finished. Verify exact
    // filesystem names before unmounting; never infer ownership from a bare pathname.
    let mounts =
        output(Command::new(&podman).args(["unshare", "cat", "/proc/self/mountinfo"])).await;
    assert!(mounts.status.success());
    let mounts = String::from_utf8(mounts.stdout).unwrap();
    for name in ["docs", "extra"] {
        let path = root.join("state/resources").join(name);
        let source = format!("outrig-resource-{token}-{name}");
        assert!(
            mounts
                .lines()
                .any(|row| row.split_whitespace().nth(4) == path.to_str()
                    && row.contains(&format!(" - fuse {source} ")))
        );
        assert!(
            output(
                Command::new(&podman)
                    .args(["unshare", "umount", "--"])
                    .arg(&path)
            )
            .await
            .status
            .success()
        );
    }
    let records = std::fs::read_to_string(root.join("logs/resources.jsonl")).unwrap();
    assert!(records.contains("\"requester_class\":\"seed\""));
    assert!(records.contains("\"outcome\":\"applied\""));
    // Keep audit/evidence for inspection, but all mounts and consumers are gone.
}

const CONSUMER: &str = r#"
import errno, mmap, os, resource, signal, stat, sys
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
assert not os.path.exists('/docs/later')
assert stat.S_IMODE(os.stat('/docs/file').st_mode) == 0o444
assert os.stat('/docs/file').st_uid == os.getuid()
assert os.stat('/docs/file').st_gid == os.getgid()
try:
    open('/docs/denied', 'rb')
    raise AssertionError('namespace root bypassed backing DAC')
except PermissionError:
    pass
try:
    open('/docs/write', 'w')
    raise AssertionError('writable resource')
except OSError as e:
    assert e.errno == errno.EROFS, e
with open('/docs/large', 'rb') as large:
    large.seek((1 << 30) - 1)
    assert large.read() == b'z'
f = open('/docs/file', 'rb')
mapping = mmap.mmap(f.fileno(), 4096, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
ready_r, ready_w = os.pipe()
go_r, go_w = os.pipe()
pid = os.fork()
if pid == 0:
    assert mapping[0] == ord('h')
    os.write(ready_w, b'!')
    os.read(go_r, 1)
    # First filesystem access after revocation: a previously resident PRIVATE page.
    value = mapping[0]
    os._exit(99)
os.read(ready_r, 1)
print('READY')
assert input() == 'edit'
assert open('/docs/later').read() == 'live'
assert 'later' in os.listdir('/docs')
print('EDITED')
assert input() == 'revoke'
os.write(go_w, b'!')
_, status = os.waitpid(pid, 0)
assert os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGBUS, status
try:
    os.pread(f.fileno(), 1, 0)
    raise AssertionError('revoked descriptor was readable')
except OSError as e:
    assert e.errno == errno.ESTALE, e
assert open('/docs/file', 'rb').read(1) == b'l'
print('REVOKED')
assert input() == 'readd'
assert open('/docs/file', 'rb').read(1) == b'h'
try:
    os.pread(f.fileno(), 1, 0)
    raise AssertionError('old descriptor resurrected')
except OSError as e:
    assert e.errno == errno.ESTALE, e
"#;
