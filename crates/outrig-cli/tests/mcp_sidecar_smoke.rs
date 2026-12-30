//! End-to-end smoke for MCP sidecar containers. Gated behind `--features e2e`.
//!
//! Exercises task 0002-02's acceptance criteria against real podman:
//!
//! - A declared sidecar hosts servers visible over `outrig mcp` stdio, with
//!   read-only workspace access, session/sidecar labels, and a session record
//!   listing the sidecar container; clean EOF teardown reaps every container.
//! - `podman kill` of the primary reaps sidecars and ends the session with a
//!   non-zero exit.
//! - `outrig clean` sweeps stopped, record-less labeled containers.
//! - `on-failure = "warn"` serves a reduced tool set; the default `abort`
//!   fails fast without leftovers.
//! - `--network audit` attaches interception to the sidecar (loopback
//!   resolver installed), not just the primary.
//!
//! And task 0002-03's entrypoint-stdio criteria:
//!
//! - An off-the-shelf image whose ENTRYPOINT is the server serves tools with
//!   env baked in at create; the `--rm` container reaps on clean EOF.
//! - In audit mode, the entrypoint's *startup* network touch lands in
//!   `network.jsonl` attributed to the sidecar container -- policy attached
//!   before its first packet.
//! - Stopping the entrypoint container mid-session degrades its tools to
//!   errors while the session and primary-hosted tools survive.
//!
//! And a primary image that sets an `ENTRYPOINT`:
//!
//! - The primary is held until the interceptor is attached, so the
//!   entrypoint's first request lands in `network.jsonl` attributed to it
//!   (#395).
//!
//! And task 0002-11's argument criterion:
//!
//! - A named block whose mcp entry omits `command` is an entrypoint host: its
//!   `args` reach the ENTRYPOINT (the fixture exits 64 on an empty argv, and
//!   the filesystem server denies every path outside the roots that argv
//!   names) and its `workspace` is honored on the create path.
//!
//! Run with:
//!
//! ```sh
//! cargo test -p outrig-cli --features e2e mcp_sidecar_smoke -- --nocapture
//! ```

#![cfg(feature = "e2e")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use outrig_cli::session::{SessionId, SessionStore};
use rmcp::model::CallToolRequestParams;
use rmcp::service::serve_client;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

mod common;
use common::{E2E_TIMEOUT, podman_names, stream_lines, wait_for_stderr_value, wait_until_gone};

fn fixture_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("outrig-cli is under crates/")
        .join("outrig/tests/fixtures")
        .join(name)
}

/// `[images.entry]` block for the entrypoint-stdio fixture, whose ENTRYPOINT
/// touches the network and then serves mcp-server-filesystem over stdio.
fn entry_image_block() -> String {
    let dir = fixture_dir("mcp-entrypoint");
    format!(
        r#"
  [images.entry]
  dockerfile = "{dockerfile}"
  context = "{context}"
"#,
        dockerfile = dir.join("Dockerfile").display(),
        context = dir.display(),
    )
}

/// Repo config: primary `fs` server plus `fs2` in a named sidecar built from
/// the same fixture image (read-only workspace so its filesystem server can
/// see the repo). `extra` is appended inside the `[images.smoke]` scope.
fn write_sidecar_config(repo: &Path, sidecar_blocks: &str) {
    let agents_dir = repo.join(".agents/outrig");
    std::fs::create_dir_all(&agents_dir).expect("mkdir .agents/outrig");

    let dockerfile = fixture_dir("mcp-fs").join("Dockerfile");
    let context = fixture_dir("mcp-fs");
    let config_toml = format!(
        r#"
default-image = "smoke"

[images.smoke]
dockerfile = "{dockerfile}"
context = "{context}"

{sidecar_blocks}

[images.sidekick]
dockerfile = "{dockerfile}"
context = "{context}"
"#,
        dockerfile = dockerfile.display(),
        context = context.display(),
    );
    std::fs::write(agents_dir.join("config.toml"), config_toml).expect("write config");
}

struct McpChild {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr_buf: Arc<Mutex<String>>,
    stderr_task: tokio::task::JoinHandle<()>,
    /// Holds the empty `--global-config` file, removed with the child.
    _global_config: common::EmptyGlobalConfig,
}

/// A host variable every spawned `outrig mcp` has, for a config to reference
/// as `${OUTRIG_E2E_SIDECAR_TOKEN}`. The value is what must never be printed.
const TOKEN_VAR: &str = "OUTRIG_E2E_SIDECAR_TOKEN";
const TOKEN_VALUE: &str = "sidecar-token-value-324";

/// Spawns `outrig mcp` against `repo` with an empty `--global-config`, so the developer's own
/// `~/.outrig/config.toml` is never read (#479). A test that passes its own `--global-config`
/// keeps it. The environment is left alone: `XDG_CONFIG_HOME` also moves Podman's
/// `storage.conf`, which would put outrig's containers in a different store than the one the
/// harness's own `podman` calls query.
fn spawn_mcp(repo: &Path, session_root: &Path, extra_args: &[&str]) -> McpChild {
    let global = common::EmptyGlobalConfig::new();
    let own_global = extra_args.contains(&"--global-config");
    let bin = env!("CARGO_BIN_EXE_outrig");
    let mut command = Command::new(bin);
    command
        .arg("--session-root")
        .arg(session_root)
        .arg("mcp")
        .args(extra_args);
    if !own_global {
        command.arg("--global-config").arg(global.path());
    }
    let mut child = command
        .current_dir(repo)
        .env("OUTRIG_LOG", "info")
        .env(TOKEN_VAR, TOKEN_VALUE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn outrig mcp");

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take().expect("stderr piped");
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let stderr_task = tokio::spawn(stream_lines(stderr, stderr_buf.clone(), "stderr"));
    McpChild {
        child,
        stdin,
        stdout,
        stderr_buf,
        stderr_task,
        _global_config: global,
    }
}

/// Every process on the host whose command line contains `needle`, as
/// `(pid, cmdline)`. `/proc/<pid>/cmdline` is what `ps` reads, and what any
/// local user can.
fn cmdlines_containing(needle: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").expect("read /proc").flatten() {
        let pid = entry.file_name().to_string_lossy().into_owned();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // A process can exit between the listing and the read.
        let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let cmdline = String::from_utf8_lossy(&raw).replace('\0', " ");
        if cmdline.contains(needle) {
            found.push((pid, cmdline));
        }
    }
    found
}

fn tool_names(listing: &rmcp::model::ListToolsResult) -> Vec<String> {
    listing
        .tools
        .iter()
        .map(|t| t.name.as_ref().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sidecar_hosts_servers_with_labels_record_and_clean_reap() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        r#"
  [images.smoke.mcp]
  fs  = ["mcp-server-filesystem", "/workspace"]
  fs2 = { command = ["mcp-server-filesystem", "/workspace"], sidecar = "tools" }

  [sidecars.tools]
  image     = "sidekick"
  workspace = "ro"
"#,
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &[]);
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");

    let work = async {
        let service = serve_client((), (child_stdout, child_stdin))
            .await
            .expect("serve_client handshake");

        let names = tool_names(
            &service
                .list_tools(Default::default())
                .await
                .expect("tools/list"),
        );
        assert!(
            names.iter().any(|n| n == "fs__list_directory"),
            "primary server tools missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "fs2__list_directory"),
            "sidecar server tools missing: {names:?}"
        );

        // The sidecar's read-only workspace shows the same repo content.
        let call_args = serde_json::json!({"path": "/workspace"})
            .as_object()
            .unwrap()
            .clone();
        let call = service
            .call_tool(
                CallToolRequestParams::new("fs2__list_directory".to_string())
                    .with_arguments(call_args),
            )
            .await
            .expect("tools/call fs2__list_directory");
        assert!(
            call.is_error != Some(true),
            "sidecar-hosted tool call failed: {call:?}"
        );
        let body = call
            .content
            .iter()
            .filter_map(|c| match c {
                rmcp::model::ContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            body.contains("HELLO.txt"),
            "sidecar workspace should show HELLO.txt: {body}"
        );

        // While serving: both containers alive with the session label; the
        // sidecar carries the sidecar label.
        let sid = wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] session id:").await;
        let labeled = podman_names(&format!("label=org.outrig.session={sid}")).await;
        assert_eq!(
            labeled.len(),
            2,
            "expected primary + sidecar with session label, got {labeled:?}"
        );
        assert!(
            labeled.contains(&format!("outrig-{sid}-tools")),
            "sidecar name should be outrig-<sid>-tools: {labeled:?}"
        );
        let sidecar_labeled = podman_names("label=org.outrig.sidecar=tools").await;
        assert!(
            sidecar_labeled.contains(&format!("outrig-{sid}-tools")),
            "sidecar label missing: {sidecar_labeled:?}"
        );

        // The session record lists the sidecar container.
        let store = SessionStore::new(sessions.path().to_path_buf());
        let (_, session) = store
            .get_by_id(&SessionId(sid.clone()))
            .expect("session record");
        assert_eq!(
            session.sidecar_container_names,
            vec![format!("outrig-{sid}-tools")],
            "session.json should list the sidecar container"
        );

        let _ = service.cancel().await;
        sid
    };
    let sid = timeout(E2E_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| panic!("MCP work did not finish within {E2E_TIMEOUT:?}"));

    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("subprocess did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");

    assert!(status.success(), "clean EOF exit expected: {stderr}");
    assert!(
        stderr.contains("[outrig] ensuring sidecar image ")
            && stderr.contains("[outrig] sidecar image ready: "),
        "a sidecar image reports its progress pair: {stderr}"
    );
    let leftovers = podman_names(&format!("label=org.outrig.session={sid}")).await;
    assert!(
        leftovers.is_empty(),
        "teardown should reap primary and sidecar: {leftovers:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_kill_of_primary_reaps_sidecars_and_exits_nonzero() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        r#"
  [images.smoke.mcp]
  fs  = ["mcp-server-filesystem", "/workspace"]
  fs2 = { command = ["mcp-server-filesystem", "/workspace"], sidecar = "tools" }

  [sidecars.tools]
  image     = "sidekick"
  workspace = "ro"
"#,
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &[]);
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");

    // The stdio server only reports ready once a client completes the
    // initialize handshake; keep the service alive across the kill.
    let service = timeout(E2E_TIMEOUT, serve_client((), (child_stdout, child_stdin)))
        .await
        .expect("handshake within timeout")
        .expect("serve_client handshake");
    wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] mcp server ready").await;
    let sid = wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] session id:").await;
    let primary = format!("outrig-{sid}");
    let sidecar = format!("outrig-{sid}-tools");

    let kill = Command::new("podman")
        .args(["kill", &primary])
        .status()
        .await
        .expect("podman kill");
    assert!(kill.success(), "podman kill failed: {kill}");

    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("child did not exit within {E2E_TIMEOUT:?} after kill"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");

    assert!(
        !status.success(),
        "external primary death must end the session with an error: {stderr}"
    );
    assert!(
        stderr.contains("exited unexpectedly"),
        "stderr should explain the primary death: {stderr}"
    );
    wait_until_gone(&[primary, sidecar]).await;
    drop(service);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_sweeps_stopped_recordless_labeled_containers() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();

    // Plant a stray: labeled, stopped, no --rm, no session record.
    let suffix = format!("{:08x}", rand_u32());
    let stray = format!("outrig-straytest-{suffix}");
    let sid_label = format!("straytest-{suffix}");
    let create = Command::new("podman")
        .args([
            "run",
            "-d",
            "--name",
            &stray,
            "--label",
            &format!("org.outrig.session={sid_label}"),
            "--pull=never",
            "docker.io/library/alpine:3.20",
            "sleep",
            "infinity",
        ])
        .output()
        .await
        .expect("podman run stray");
    if !create.status.success() {
        // Pull alpine once if absent, then retry.
        let pull = Command::new("podman")
            .args(["pull", "docker.io/library/alpine:3.20"])
            .status()
            .await
            .expect("podman pull alpine");
        assert!(pull.success(), "podman pull alpine failed");
        let retry = Command::new("podman")
            .args([
                "run",
                "-d",
                "--name",
                &stray,
                "--label",
                &format!("org.outrig.session={sid_label}"),
                "--pull=never",
                "docker.io/library/alpine:3.20",
                "sleep",
                "infinity",
            ])
            .status()
            .await
            .expect("podman run stray retry");
        assert!(retry.success(), "planting stray container failed");
    }
    let stop = Command::new("podman")
        .args(["stop", "-t", "0", &stray])
        .status()
        .await
        .expect("podman stop stray");
    assert!(stop.success(), "podman stop stray failed");

    // Age past the 2s cutoff (podman Created has second resolution).
    sleep(Duration::from_secs(3)).await;

    let sessions = tempfile::tempdir().expect("tempdir sessions");
    let bin = env!("CARGO_BIN_EXE_outrig");
    let out = Command::new(bin)
        .args([
            "--session-root",
            sessions.path().to_str().expect("utf-8 root"),
            "clean",
            "-y",
            "--older-than",
            "2s",
            // Without this the sweep is machine-wide: the session root above
            // is empty, so every `org.outrig.session` container belonging to
            // a test running beside this one reads as a stray and is removed.
            // One sweep was measured taking nine containers, five of them a
            // neighbour's. The assertions below are also order-dependent
            // without it -- another sweep can remove this stray first, and
            // then this one has nothing to report.
            "--session",
            &sid_label,
        ])
        .output()
        .await
        .expect("outrig clean");
    let stderr = String::from_utf8_lossy(&out.stderr);
    eprintln!("--- outrig clean stderr ---\n{stderr}");
    assert!(out.status.success(), "outrig clean failed: {stderr}");
    assert!(
        stderr.contains(&stray),
        "clean should report removing the stray: {stderr}"
    );
    assert!(
        !stderr.contains("outrig-e2e-") && !stderr.contains("outrig-cancel-"),
        "the scoped sweep must not reach another test's containers: {stderr}"
    );

    let leftovers = podman_names(&format!("name={stray}")).await;
    assert!(
        leftovers.is_empty(),
        "stray container should be removed: {leftovers:?}"
    );
}

fn rand_u32() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .subsec_nanos();
    nanos ^ std::process::id()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warn_on_failure_serves_reduced_toolset() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        r#"
  [images.smoke.mcp]
  fs  = ["mcp-server-filesystem", "/workspace"]
  fs2 = { command = ["mcp-server-filesystem", "/workspace"], sidecar = "broken" }

  [sidecars.broken]
  image      = "no-such-image-outrig-e2e:1"
  on-failure = "warn"
"#,
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &[]);
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");

    let work = async {
        let service = serve_client((), (child_stdout, child_stdin))
            .await
            .expect("serve_client handshake");
        let names = tool_names(
            &service
                .list_tools(Default::default())
                .await
                .expect("tools/list"),
        );
        assert!(
            names.iter().any(|n| n.starts_with("fs__")),
            "primary tools should survive: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("fs2__")),
            "warn'd sidecar's tools must be skipped: {names:?}"
        );
        let _ = service.cancel().await;
    };
    timeout(E2E_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| panic!("MCP work did not finish within {E2E_TIMEOUT:?}"));

    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("child did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");

    assert!(
        status.success(),
        "warn on-failure should keep the session usable: {stderr}"
    );
    assert!(
        stderr.contains("warning: sidecar broken"),
        "stderr should carry the sidecar warning: {stderr}"
    );
    assert!(
        stderr.contains("(from [sidecars.broken]) is not an [images.<name>]")
            && !stderr.contains("--image"),
        "the warning should name the declaring block, not a flag: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_on_failure_fails_fast_without_leftovers() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        r#"
  [images.smoke.mcp]
  fs  = ["mcp-server-filesystem", "/workspace"]
  fs2 = { command = ["mcp-server-filesystem", "/workspace"], sidecar = "broken" }

  [sidecars.broken]
  image = "no-such-image-outrig-e2e:1"
"#,
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &[]);
    drop(run.stdin.take());
    drop(run.stdout.take());

    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("child did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");

    assert!(
        !status.success(),
        "abort on-failure must fail the session: {stderr}"
    );
    assert!(
        stderr.contains(
            "image \"no-such-image-outrig-e2e:1\" (from [sidecars.broken]) is not an \
             [images.<name>]"
        ),
        "stderr should name the failing image and the block that declared it: {stderr}"
    );
    assert!(
        stderr.contains("`podman pull no-such-image-outrig-e2e:1`") && !stderr.contains("--image"),
        "stderr should say how to fix it, without blaming a flag nobody passed: {stderr}"
    );

    // The primary was started (its progress line names it) and must be gone.
    let primary = stderr
        .lines()
        .find_map(|l| l.strip_prefix("[outrig] starting container "))
        .map(str::to_string);
    if let Some(primary) = primary {
        wait_until_gone(&[primary]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entrypoint_stdio_server_serves_tools_and_reaps() {
    common::init_tracing();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        &format!(
            r#"
  [images.smoke.mcp]
  fs    = ["mcp-server-filesystem", "/workspace"]
  fetch = {{ image = "entry", args = ["/tmp"], env = {{ MARKER = "smoke-value", TOKEN = "${{{TOKEN_VAR}}}" }} }}
{}"#,
            entry_image_block()
        ),
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");
    // The repo config names the token, and a repo file may reference only the
    // variables the global config lists (#444). A global config of its own also
    // keeps this off the developer's real one.
    let global_dir = tempfile::tempdir().expect("tempdir global");
    let global = global_dir.path().join("config.toml");
    std::fs::write(&global, format!("[repo]\nenv-allow = [\"{TOKEN_VAR}\"]\n"))
        .expect("write global config");

    // `-v` mirrors every podman command line to stderr and `container.log`.
    // The `--env` reference is passed as text: no shell expands it, so the
    // value is not on outrig's own command line either.
    let exec_env = format!("fs:FS_TOKEN=${{{TOKEN_VAR}}}");
    let mut run = spawn_mcp(
        repo_dir.path(),
        sessions.path(),
        &[
            "--global-config",
            global.to_str().expect("utf-8 path"),
            "-v",
            "--env",
            &exec_env,
        ],
    );
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");

    let work = async {
        let service = serve_client((), (child_stdout, child_stdin))
            .await
            .expect("serve_client handshake");

        let names = tool_names(
            &service
                .list_tools(Default::default())
                .await
                .expect("tools/list"),
        );
        assert!(
            names.iter().any(|n| n == "fs__list_directory"),
            "primary server tools missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "fetch__list_directory"),
            "entrypoint server tools missing: {names:?}"
        );

        // The entrypoint server works: it serves /tmp inside its container.
        let call_args = serde_json::json!({"path": "/tmp"})
            .as_object()
            .unwrap()
            .clone();
        let call = service
            .call_tool(
                CallToolRequestParams::new("fetch__list_directory".to_string())
                    .with_arguments(call_args),
            )
            .await
            .expect("tools/call fetch__list_directory");
        assert!(
            call.is_error != Some(true),
            "entrypoint-hosted tool call failed: {call:?}"
        );

        let sid = wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] session id:").await;
        let sidecar = format!("outrig-{sid}-fetch");

        // Labels + session record, exactly as exec-stdio sidecars get.
        let labeled = podman_names(&format!("label=org.outrig.session={sid}")).await;
        assert_eq!(
            labeled.len(),
            2,
            "expected primary + entrypoint sidecar with session label, got {labeled:?}"
        );
        assert!(labeled.contains(&sidecar), "sidecar missing: {labeled:?}");
        let store = SessionStore::new(sessions.path().to_path_buf());
        let (session_dir, session) = store
            .get_by_id(&SessionId(sid.clone()))
            .expect("session record");
        assert_eq!(
            session.sidecar_container_names,
            vec![sidecar.clone()],
            "session.json should list the entrypoint sidecar"
        );

        // env from the MCP entry was baked in at `podman create --env`.
        let inspect = Command::new("podman")
            .args(["inspect", "--format", "{{.Config.Env}}", &sidecar])
            .output()
            .await
            .expect("podman inspect env");
        let env = String::from_utf8_lossy(&inspect.stdout);
        assert!(
            env.contains("MARKER=smoke-value"),
            "container env should carry the config entry env: {env}"
        );
        // A `${VAR}` entry reaches the container by name, from podman's own
        // environment.
        assert!(
            env.contains(&format!("TOKEN={TOKEN_VALUE}")),
            "container env should carry the referenced value: {env}"
        );

        // While the session is live, its `podman exec -i` client is running,
        // and no command line on the host holds the value.
        let holders = cmdlines_containing(TOKEN_VALUE);
        assert!(
            holders.is_empty(),
            "the value is on a command line: {holders:?}"
        );

        let _ = service.cancel().await;
        (sid, session_dir)
    };
    let (sid, session_dir) = timeout(E2E_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| panic!("MCP work did not finish within {E2E_TIMEOUT:?}"));

    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("subprocess did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");

    assert!(status.success(), "clean EOF exit expected: {stderr}");
    // Both podman commands that carry a reference show it as the reference,
    // on the terminal and in the session's log.
    let log = std::fs::read_to_string(session_dir.join("logs/container.log"))
        .expect("-v writes container.log");
    for (what, text) in [("stderr", &stderr), ("container.log", &log)] {
        for shown in [
            format!("--env 'TOKEN=${{{TOKEN_VAR}}}'"),
            format!("--env 'FS_TOKEN=${{{TOKEN_VAR}}}'"),
        ] {
            assert!(text.contains(&shown), "{what} should show {shown}:\n{text}");
        }
        assert!(
            !text.contains(TOKEN_VALUE),
            "{what} shows the value:\n{text}"
        );
    }
    // Lifetime equals server lifetime: EOF closed the server, `--rm` reaped
    // the container, and teardown tolerated it already being gone.
    let leftovers = podman_names(&format!("label=org.outrig.session={sid}")).await;
    assert!(
        leftovers.is_empty(),
        "teardown should reap primary and entrypoint sidecar: {leftovers:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entrypoint_stdio_audit_covers_first_packet() {
    common::init_tracing();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        &format!(
            r#"
  [images.smoke.mcp]
  fetch = {{ image = "entry", args = ["/tmp"] }}
{}"#,
            entry_image_block()
        ),
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &["--network", "audit"]);
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");
    let service = timeout(E2E_TIMEOUT, serve_client((), (child_stdout, child_stdin)))
        .await
        .expect("handshake within timeout")
        .expect("serve_client handshake");
    wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] mcp server ready").await;
    let sid = wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] session id:").await;
    let sidecar = format!("outrig-{sid}-fetch");

    // The loopback resolver was baked in via `--dns` at create time -- the
    // exec-based install can't reach a container that starts as the server.
    let resolv = Command::new("podman")
        .args(["exec", &sidecar, "cat", "/etc/resolv.conf"])
        .output()
        .await
        .expect("podman exec cat resolv.conf");
    assert!(
        resolv.status.success(),
        "podman exec into entrypoint sidecar failed: {}",
        String::from_utf8_lossy(&resolv.stderr)
    );
    let resolv = String::from_utf8_lossy(&resolv.stdout);
    assert!(
        resolv.contains("nameserver 127.0.0.1"),
        "entrypoint sidecar resolv.conf should point at the interceptor: {resolv}"
    );

    let (session_dir, _) = SessionStore::new(sessions.path().to_path_buf())
        .get_by_id(&SessionId(sid.clone()))
        .expect("session record");

    let _ = service.cancel().await;
    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("child did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");
    assert!(status.success(), "clean shutdown expected: {stderr}");

    // The entrypoint touched example.com *before* serving MCP; an audit
    // record attributed to the sidecar proves interception was live ahead of
    // the entrypoint's first packet. A connection's, not its lookup's: the
    // lookup is recorded too, and says nothing of the proxy.
    let log = std::fs::read_to_string(session_dir.join("logs/network.jsonl"))
        .expect("network.jsonl exists");
    assert!(
        log.lines().any(|l| l.contains(&sidecar)
            && l.contains("example.com")
            && l.contains(r#""proto":"tcp""#)),
        "audit log should attribute the entrypoint's startup traffic to the \
         sidecar container:\n{log}"
    );
    wait_until_gone(&[format!("outrig-{sid}"), sidecar]).await;
}

/// A primary whose image sets an `ENTRYPOINT` -- which podman hands `sleep
/// infinity` -- runs it the moment the primary starts, and in a session that
/// ran it before the interceptor attached, its first request went out
/// unrecorded for as long as the primary's bootstrap and every sidecar's image
/// build and start took (#395). The primary is held until the interceptor is
/// attached, so the request is in `network.jsonl`, attributed to the primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_primary_entrypoints_first_request_is_audited() {
    common::init_tracing();

    // The listener the entrypoint reaches for, answering the one request it
    // gets. Not joined: if nothing ever arrives, nothing ends it, and the
    // assertions below are what fail.
    let listener = std::net::TcpListener::bind(("0.0.0.0", 0)).expect("bind fixture listener");
    let port = listener.local_addr().expect("fixture listener addr").port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.read(&mut buf);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    let agents_dir = repo_dir.path().join(".agents/outrig");
    std::fs::create_dir_all(&agents_dir).expect("mkdir .agents/outrig");
    // The context is the one holding this test's `entry.sh`; the Dockerfile is
    // the entrypoint-stdio fixture's, which installs the same filesystem server
    // and copies whatever `entry.sh` is in the context to its `ENTRYPOINT`.
    let image_dir = fixture_dir("primary-entrypoint");
    let dockerfile = fixture_dir("mcp-entrypoint").join("Dockerfile");
    std::fs::write(
        agents_dir.join("config.toml"),
        format!(
            r#"
default-image = "smoke"

[images.smoke]
dockerfile = "{dockerfile}"
context = "{context}"

[images.smoke.mcp]
fs = ["mcp-server-filesystem", "/workspace"]
"#,
            dockerfile = dockerfile.display(),
            context = image_dir.display(),
        ),
    )
    .expect("write config");
    // How the entrypoint learns where to connect: it is given nothing else.
    std::fs::write(repo_dir.path().join("port"), port.to_string()).expect("write port");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &["--network", "audit"]);
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");
    let service = timeout(E2E_TIMEOUT, serve_client((), (child_stdout, child_stdin)))
        .await
        .expect("handshake within timeout")
        .expect("serve_client handshake");
    wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] mcp server ready").await;
    let sid = wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] session id:").await;
    let primary = format!("outrig-{sid}");

    let (session_dir, _) = SessionStore::new(sessions.path().to_path_buf())
        .get_by_id(&SessionId(sid.clone()))
        .expect("session record");

    let _ = service.cancel().await;
    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("child did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");
    assert!(status.success(), "clean shutdown expected: {stderr}");

    // The request is the entrypoint's own: nothing else in this session knows
    // the port. A connection's record, not a lookup's, because the name it used
    // came from the hosts file and was never asked of the interceptor.
    let log = std::fs::read_to_string(session_dir.join("logs/network.jsonl"))
        .expect("network.jsonl exists");
    assert!(
        log.lines().any(|line| {
            serde_json::from_str::<serde_json::Value>(line).is_ok_and(|record| {
                record["outrig.container"].as_str() == Some(primary.as_str())
                    && record["id.resp_p"].as_u64() == Some(u64::from(port))
            })
        }),
        "audit log should attribute the primary entrypoint's request to port {port} to \
         {primary}:\n{log}"
    );
    wait_until_gone(&[primary]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entrypoint_server_exit_surfaces_as_tool_errors_session_survives() {
    common::init_tracing();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        &format!(
            r#"
  [images.smoke.mcp]
  fs    = ["mcp-server-filesystem", "/workspace"]
  fetch = {{ image = "entry", args = ["/tmp"] }}
{}"#,
            entry_image_block()
        ),
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &[]);
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");
    let service = timeout(E2E_TIMEOUT, serve_client((), (child_stdout, child_stdin)))
        .await
        .expect("handshake within timeout")
        .expect("serve_client handshake");
    wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] mcp server ready").await;
    let sid = wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] session id:").await;
    let sidecar = format!("outrig-{sid}-fetch");

    // Kill the entrypoint server's container out from under the session.
    let stop = Command::new("podman")
        .args(["stop", "-t", "1", &sidecar])
        .status()
        .await
        .expect("podman stop");
    assert!(stop.success(), "podman stop failed: {stop}");
    wait_for_stderr_value(
        run.stderr_buf.clone(),
        &format!("[outrig] sidecar container {sidecar} exited"),
    )
    .await;

    // Its tools now error; the session and primary-hosted tools survive.
    let call_args = serde_json::json!({"path": "/tmp"})
        .as_object()
        .unwrap()
        .clone();
    let dead = timeout(
        E2E_TIMEOUT,
        service.call_tool(
            CallToolRequestParams::new("fetch__list_directory".to_string())
                .with_arguments(call_args),
        ),
    )
    .await
    .expect("dead-server call returned")
    .expect("dead-server call is an in-band tool error, not a protocol error");
    assert_eq!(
        dead.is_error,
        Some(true),
        "call against the dead entrypoint server must surface as a tool \
         error: {dead:?}"
    );

    let alive_args = serde_json::json!({"path": "/workspace"})
        .as_object()
        .unwrap()
        .clone();
    let alive = service
        .call_tool(
            CallToolRequestParams::new("fs__list_directory".to_string()).with_arguments(alive_args),
        )
        .await
        .expect("primary-hosted call");
    assert!(
        alive.is_error != Some(true),
        "primary-hosted tools must keep working: {alive:?}"
    );

    let _ = service.cancel().await;
    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("child did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");
    assert!(
        status.success(),
        "session must end cleanly despite the dead sidecar: {stderr}"
    );
    wait_until_gone(&[format!("outrig-{sid}")]).await;
}

/// A *named* block whose one MCP entry omits `command` is an entrypoint host.
/// Two independent things fail if the block's `args` do not reach it: the
/// fixture's ENTRYPOINT exits 64 on an empty argv, and the filesystem server
/// denies any path outside the roots that argv named. So a successful listing
/// of the workspace -- which only a named block can mount -- proves both the
/// argument and the mount arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_sidecar_entrypoint_host_serves_workspace_from_args() {
    common::init_tracing();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        &format!(
            r#"
  [sidecars.served]
  image     = "entry"
  workspace = "ro"
  args      = ["/workspace"]

  [images.smoke.mcp]
  ws = {{ sidecar = "served" }}
{}"#,
            entry_image_block()
        ),
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &[]);
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");

    let work = async {
        let service = serve_client((), (child_stdout, child_stdin))
            .await
            .expect("serve_client handshake");

        let names = tool_names(
            &service
                .list_tools(Default::default())
                .await
                .expect("tools/list"),
        );
        assert!(
            names.iter().any(|n| n == "ws__list_directory"),
            "named entrypoint host's tools missing: {names:?}"
        );

        // The server's one allowed root is /workspace, which it has only
        // because the block's `args` named it and the block mounted it.
        let call_args = serde_json::json!({"path": "/workspace"})
            .as_object()
            .unwrap()
            .clone();
        let call = service
            .call_tool(
                CallToolRequestParams::new("ws__list_directory".to_string())
                    .with_arguments(call_args),
            )
            .await
            .expect("tools/call ws__list_directory");
        assert!(
            call.is_error != Some(true),
            "workspace listing through the entrypoint host failed: {call:?}"
        );
        let listing = format!("{call:?}");
        assert!(
            listing.contains("HELLO.txt"),
            "listing should show the repo file: {listing}"
        );

        let sid = wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] session id:").await;
        let sidecar = format!("outrig-{sid}-served");
        let labeled = podman_names(&format!("label=org.outrig.session={sid}")).await;
        assert!(labeled.contains(&sidecar), "sidecar missing: {labeled:?}");

        let _ = service.cancel().await;
        sid
    };
    let sid = timeout(E2E_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| panic!("MCP work did not finish within {E2E_TIMEOUT:?}"));

    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("subprocess did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");
    assert!(status.success(), "clean EOF exit expected: {stderr}");

    let leftovers = podman_names(&format!("label=org.outrig.session={sid}")).await;
    assert!(
        leftovers.is_empty(),
        "teardown should reap primary and entrypoint sidecar: {leftovers:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_audit_attaches_interceptor_to_sidecar() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();

    let repo_dir = tempfile::tempdir().expect("tempdir repo");
    write_sidecar_config(
        repo_dir.path(),
        r#"
  [images.smoke.mcp]
  fs  = ["mcp-server-filesystem", "/workspace"]
  fs2 = { command = ["mcp-server-filesystem", "/workspace"], sidecar = "tools" }

  [sidecars.tools]
  image     = "sidekick"
  workspace = "ro"
"#,
    );
    std::fs::write(repo_dir.path().join("HELLO.txt"), "hi\n").expect("write HELLO.txt");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let mut run = spawn_mcp(repo_dir.path(), sessions.path(), &["--network", "audit"]);
    let child_stdin = run.stdin.take().expect("stdin piped");
    let child_stdout = run.stdout.take().expect("stdout piped");
    let service = timeout(E2E_TIMEOUT, serve_client((), (child_stdout, child_stdin)))
        .await
        .expect("handshake within timeout")
        .expect("serve_client handshake");
    wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] mcp server ready").await;
    let sid = wait_for_stderr_value(run.stderr_buf.clone(), "[outrig] session id:").await;
    let sidecar = format!("outrig-{sid}-tools");

    // The interceptor's audit resolver must be installed in the *sidecar*,
    // proving per-container attachment (0002-01 covers the mechanics; this
    // covers the session wiring).
    let resolv = Command::new("podman")
        .args(["exec", &sidecar, "cat", "/etc/resolv.conf"])
        .output()
        .await
        .expect("podman exec cat resolv.conf");
    assert!(
        resolv.status.success(),
        "podman exec into sidecar failed: {}",
        String::from_utf8_lossy(&resolv.stderr)
    );
    let resolv = String::from_utf8_lossy(&resolv.stdout);
    assert!(
        resolv.contains("nameserver 127.0.0.1"),
        "sidecar resolv.conf should point at the interceptor: {resolv}"
    );

    // Orderly shutdown: cancel the client so the server sees EOF.
    let _ = service.cancel().await;
    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap_or_else(|_| panic!("child did not exit within {E2E_TIMEOUT:?}"))
        .expect("child.wait");
    let _ = run.stderr_task.await;
    let stderr = run.stderr_buf.lock().unwrap().clone();
    eprintln!("--- subprocess stderr ---\n{stderr}");
    assert!(
        status.success(),
        "SIGTERM shutdown should be clean: {stderr}"
    );
    wait_until_gone(&[format!("outrig-{sid}"), sidecar]).await;
}

/// #288: exercise the exact recipes image add writes, including pulling the
/// named filesystem image and building the interpreter-naming git wrapper.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_add_curated_primary_view_sidecars_start_and_serve() {
    common::init_tracing();
    if !common::has_enter() {
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    let init = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(repo.path())
        .output()
        .await
        .unwrap();
    assert!(init.status.success(), "git init: {init:?}");
    std::fs::write(
        repo.path().join("HELLO.txt"),
        "hello from the generated workspace\n",
    )
    .unwrap();
    let (mut prompt, _stderr) = common::scripted_prompt(b"\n\nfs,git\n").await;
    outrig_cli::image_setup::add::run_with(
        repo.path(),
        Some(Path::new("/dev/null")),
        Some("coding".into()),
        false,
        &mut prompt,
    )
    .await
    .unwrap();

    let mut run = spawn_mcp(repo.path(), sessions.path(), &[]);
    let stdin = run.stdin.take().unwrap();
    let stdout = run.stdout.take().unwrap();
    // The first run builds/pulls three images and may remap their layers.
    let work = async {
        let service = serve_client((), (stdout, stdin)).await.expect("handshake");
        let names = tool_names(&service.list_tools(Default::default()).await.unwrap());
        assert!(names.iter().any(|n| n == "fs__list_directory"), "{names:?}");
        assert!(names.iter().any(|n| n == "git__git_status"), "{names:?}");
        for (tool, args, expected) in [
            (
                "fs__list_directory",
                serde_json::json!({"path": "/workspace"}),
                "HELLO.txt",
            ),
            (
                "git__git_status",
                serde_json::json!({"repo_path": "/workspace"}),
                "HELLO.txt",
            ),
        ] {
            let result = service
                .call_tool(
                    CallToolRequestParams::new(tool)
                        .with_arguments(args.as_object().unwrap().clone()),
                )
                .await
                .unwrap();
            assert_ne!(result.is_error, Some(true), "{tool}: {result:?}");
            assert!(
                serde_json::to_string(&result).unwrap().contains(expected),
                "{tool}: {result:?}"
            );
        }
        service.cancel().await.unwrap();
    };
    timeout(Duration::from_secs(900), work)
        .await
        .expect("generated sidecars must start and serve");
    let status = timeout(E2E_TIMEOUT, run.child.wait())
        .await
        .unwrap()
        .unwrap();
    run.stderr_task.await.unwrap();
    assert!(status.success(), "{}", run.stderr_buf.lock().unwrap());
}
