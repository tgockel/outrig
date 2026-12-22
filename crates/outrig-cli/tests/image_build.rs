//! End-to-end coverage for `outrig image build`. Gated behind `--features e2e`
//! because it shells out to real `buildah`/`podman`, pulls base images, and
//! starts containers.
//!
//! Run with:
//!
//! ```sh
//! cargo test --features e2e image_build -- --nocapture
//! ```
//!
//! The scaffold case builds the real `outrig image init rust-dev` Dockerfile
//! (debian-slim + npm), so it gets the e2e_quickstart-sized 600s budget. The
//! validation / `--no-test` cases use tiny alpine hand-fixtures that fail (or
//! succeed) before any heavyweight install, keeping total wall-clock sane.

#![cfg(feature = "e2e")]

use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::timeout;

use outrig_cli::image_setup::init;

mod common;
use common::{podman_names, stream_lines, wait_until_gone};

// Serialize the cases: they share the host podman/buildah image store, and a
// single heavyweight build at a time keeps resource use predictable.
static E2E_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const SCAFFOLD_TIMEOUT: Duration = Duration::from_secs(600);
const LIGHT_TIMEOUT: Duration = Duration::from_secs(300);

/// Drive `outrig image build <extra...>` as a child process and capture it.
/// `image build` resolves no repo config, so it runs fine from any cwd; we pass
/// an absolute project dir.
async fn outrig_image_build(extra: &[&str], budget: Duration) -> Output {
    let bin = env!("CARGO_BIN_EXE_outrig");
    let mut cmd = Command::new(bin);
    cmd.args(["image", "build"])
        .args(extra)
        .stdin(Stdio::null());
    timeout(budget, cmd.output())
        .await
        .expect("outrig image build timed out")
        .expect("spawn outrig image build")
}

async fn outrig_image_inspect(image_ref: &str, budget: Duration) -> Output {
    let bin = env!("CARGO_BIN_EXE_outrig");
    let mut cmd = Command::new(bin);
    cmd.args(["image", "inspect", image_ref])
        .stdin(Stdio::null());
    timeout(budget, cmd.output())
        .await
        .expect("outrig image inspect timed out")
        .expect("spawn outrig image inspect")
}

fn write_project(dir: &Path, dockerfile: &str, image_toml: &str) {
    std::fs::create_dir_all(dir).expect("mkdir project");
    std::fs::write(dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    std::fs::write(dir.join("image.toml"), image_toml).expect("write image.toml");
}

/// Read the OCI labels off a built image as a JSON string (or `null` when the
/// image carries none).
async fn podman_image_labels(tag: &str) -> String {
    let out = Command::new("podman")
        .args([
            "image",
            "inspect",
            tag,
            "--format",
            "{{json .Config.Labels}}",
        ])
        .stdin(Stdio::null())
        .output()
        .await
        .expect("spawn podman image inspect");
    assert!(
        out.status.success(),
        "podman image inspect {tag} failed: {}",
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn mcp_label_json(labels: &str) -> Value {
    let labels: Value = serde_json::from_str(labels).expect("podman labels JSON");
    let mcp = labels
        .get("org.outrig.mcp")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("built image should carry org.outrig.mcp: {labels}"));
    serde_json::from_str(mcp).expect("org.outrig.mcp label JSON")
}

/// Acceptance: building the `outrig image init rust-dev` scaffold succeeds, and
/// its declared MCP server is live-tested (initialize + tools/list).
#[tokio::test]
async fn generated_scaffold_builds_and_mcp_boots() {
    let _guard = E2E_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    init::run(tmp.path(), Some(Path::new("rust-dev")), false).expect("init scaffold");
    let proj = tmp.path().join("rust-dev");

    let out = outrig_image_build(&[proj.to_str().unwrap()], SCAFFOLD_TIMEOUT).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "build should succeed:\n{stderr}");
    assert!(stderr.contains("[outrig] image ready"), "{stderr}");
    assert!(
        stderr.contains("[outrig] mcp fs: initialized ("),
        "live fs server should be tested:\n{stderr}"
    );
    assert!(stderr.contains("[outrig] image ok"), "{stderr}");

    // The build stamps the config into OCI labels; confirm they read back off
    // the built image (acceptance: "reads them back off the built image").
    let labels = podman_image_labels("rust-dev").await;
    let mcp = mcp_label_json(&labels);
    assert_eq!(
        mcp["fs"]["command"],
        json!(["mcp-server-filesystem", "/workspace"]),
        "org.outrig.mcp should declare the fs server: {labels}",
    );

    let inspect = outrig_image_inspect("rust-dev", LIGHT_TIMEOUT).await;
    let stdout = String::from_utf8_lossy(&inspect.stdout);
    let stderr = String::from_utf8_lossy(&inspect.stderr);
    assert!(
        inspect.status.success(),
        "inspect should succeed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("image: rust-dev"), "{stdout}");
    assert!(
        stdout.contains("command: [\"mcp-server-filesystem\",\"/workspace\"]"),
        "{stdout}"
    );
}

/// Acceptance: `--no-test` succeeds without running the live probe, and a
/// `--tag` override does not rewrite the project's `image.toml`.
#[tokio::test]
async fn no_test_succeeds_and_tag_override_preserves_image_toml() {
    let _guard = E2E_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let proj = tmp.path().join("label-stamped");
    write_project(
        &proj,
        "FROM docker.io/library/alpine:latest\n\
         CMD [\"sleep\", \"infinity\"]\n",
        "[image]\nref = \"outrig-e2e-label-stamped\"\n\
         description = \"Label stamped test image\"\n\
         version = \"0.2.0\"\n\
         tags = [\"test\", \"inspect\"]\n\
         [mcp]\nfs = [\"mcp-server-filesystem\", \"/workspace\"]\n",
    );
    let before = std::fs::read(proj.join("image.toml")).expect("read image.toml");

    let out = outrig_image_build(
        &[
            proj.to_str().unwrap(),
            "--no-test",
            "--tag",
            "outrig-e2e-custom-ref",
        ],
        LIGHT_TIMEOUT,
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "expected success:\n{stderr}");
    assert!(
        !stderr.contains("[outrig] mcp "),
        "--no-test must not run the live probe:\n{stderr}"
    );
    assert!(stderr.contains("skipping live mcp test"), "{stderr}");

    let after = std::fs::read(proj.join("image.toml")).expect("read image.toml");
    assert_eq!(before, after, "--tag must not rewrite image.toml");

    let inspect = outrig_image_inspect("outrig-e2e-custom-ref", LIGHT_TIMEOUT).await;
    let stdout = String::from_utf8_lossy(&inspect.stdout);
    let stderr = String::from_utf8_lossy(&inspect.stderr);
    assert!(
        inspect.status.success(),
        "inspect should report stamped metadata:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("image: outrig-e2e-custom-ref"), "{stdout}");
    assert!(
        stdout.contains("description: Label stamped test image"),
        "{stdout}"
    );
    assert!(stdout.contains("version: 0.2.0"), "{stdout}");
    assert!(stdout.contains("tags: [\"test\",\"inspect\"]"), "{stdout}");
}

#[tokio::test]
async fn inspect_missing_local_image_is_clear_and_does_not_pull() {
    let _guard = E2E_LOCK.lock().await;
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_nanos();
    let image_ref = format!("outrig-e2e-missing-inspect-{suffix}");

    let out = outrig_image_inspect(&image_ref, LIGHT_TIMEOUT).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        !out.status.success(),
        "missing local image must fail:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.is_empty(),
        "stdout should stay scriptable: {stdout:?}"
    );
    assert!(stderr.contains("local image"), "{stderr}");
    assert!(stderr.contains("not found"), "{stderr}");
    assert!(stderr.contains("local-only"), "{stderr}");
    assert!(stderr.contains("does not pull"), "{stderr}");
}

/// Acceptance: a declared MCP server that cannot start fails the build (this is
/// the failure `--no-test` exists to skip). The stamped label declares a server
/// whose command does not exist, so the live probe cannot initialize it.
/// `shadow` is installed so the UID/GID bootstrap (which precedes the probe)
/// succeeds and the failure is squarely the server, not the container.
#[tokio::test]
async fn build_fails_when_mcp_server_cannot_start() {
    let _guard = E2E_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let proj = tmp.path().join("broken-mcp");
    write_project(
        &proj,
        "FROM docker.io/library/alpine:latest\n\
         RUN apk add --no-cache shadow\n\
         CMD [\"sleep\", \"infinity\"]\n",
        "[image]\nref = \"outrig-e2e-broken-mcp\"\n\
         [mcp]\nbroken = [\"outrig-no-such-mcp-binary\"]\n",
    );

    let inspectable = outrig_image_build(
        &[
            proj.to_str().unwrap(),
            "--no-test",
            "--tag",
            "outrig-e2e-broken-mcp-inspect",
        ],
        LIGHT_TIMEOUT,
    )
    .await;
    let stderr = String::from_utf8_lossy(&inspectable.stderr);
    assert!(
        inspectable.status.success(),
        "--no-test should produce an inspectable broken declaration:\n{stderr}"
    );

    let inspect = outrig_image_inspect("outrig-e2e-broken-mcp-inspect", LIGHT_TIMEOUT).await;
    let stdout = String::from_utf8_lossy(&inspect.stdout);
    let stderr = String::from_utf8_lossy(&inspect.stderr);
    assert!(
        inspect.status.success(),
        "inspect must not start the broken MCP server:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("command: [\"outrig-no-such-mcp-binary\"]"),
        "{stdout}"
    );

    let out = outrig_image_build(&[proj.to_str().unwrap()], LIGHT_TIMEOUT).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a server that cannot start must fail the build:\n{stderr}"
    );
    assert!(
        stderr.contains("broken"),
        "the error should name the failing server:\n{stderr}"
    );
}

/// A Ctrl-C while the live probe waits on a server stops and removes the
/// validation container (#475). It used to kill outrig at SIGINT's default
/// disposition, before any `Drop` ran, and the container went on running
/// `sleep infinity` until someone removed it by hand. The signal goes to the
/// whole process group, as a terminal sends it.
#[tokio::test]
async fn sigint_during_the_probe_removes_the_validation_container() {
    let _guard = E2E_LOCK.lock().await;
    let tag = "outrig-e2e-stuck-mcp";
    let tmp = tempfile::tempdir().expect("tempdir");
    let proj = tmp.path().join("stuck-mcp");
    write_project(
        &proj,
        "FROM docker.io/library/alpine:latest\n\
         RUN apk add --no-cache shadow\n\
         CMD [\"sleep\", \"infinity\"]\n",
        // Never answers `initialize`, and ignores EOF on its stdin.
        &format!("[image]\nref = \"{tag}\"\n[mcp]\nstuck = [\"sleep\", \"infinity\"]\n"),
    );

    // A group of its own, as a shell gives a foreground job, so the signal
    // reaches outrig and its children and not this test.
    let mut child = Command::new(env!("CARGO_BIN_EXE_outrig"))
        .args(["image", "build"])
        .arg(&proj)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .expect("spawn outrig image build");
    let group = Pid::from_raw(child.id().expect("outrig is running") as i32);
    let stderr = Arc::new(Mutex::new(String::new()));
    let stderr_task = tokio::spawn(stream_lines(
        child.stderr.take().expect("stderr piped"),
        stderr.clone(),
        "stderr",
    ));

    // The probe is waiting on the handshake once its client exists. The id is
    // read here, while the container is alive: nothing resolves it once the
    // container is removed, and the closing check needs it.
    let (container, id) = timeout(LIGHT_TIMEOUT, async {
        loop {
            let names = podman_names(&format!("ancestor={tag}")).await;
            if let [name] = names.as_slice()
                && let Some(id) = podman_id(name).await
                && probe_client_running(&id).await
            {
                return (name.clone(), id);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the probe never started; stderr:\n{}",
            stderr.lock().unwrap()
        )
    });

    killpg(group, Signal::SIGINT).expect("signal outrig's group");
    let status = timeout(LIGHT_TIMEOUT, child.wait())
        .await
        .expect("outrig exited in time")
        .expect("wait for outrig");
    let _ = stderr_task.await;
    let stderr = stderr.lock().unwrap().clone();

    assert_eq!(status.code(), Some(130), "stderr:\n{stderr}");
    assert!(
        stderr.contains("[outrig] SIGINT received; ending the validation"),
        "stderr:\n{stderr}"
    );
    wait_until_gone(std::slice::from_ref(&container)).await;
    assert!(
        !probe_client_running(&id).await,
        "the probe's podman exec client outlived outrig"
    );
}

/// The engine's full id for `container`, or `None` once it is gone. `podman ps`
/// prints a short one; the full one is what outrig puts in the `podman exec` it
/// starts.
async fn podman_id(container: &str) -> Option<String> {
    let out = Command::new("podman")
        .args(["inspect", "--format", "{{.Id}}", container])
        .output()
        .await
        .expect("podman inspect");
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !id.is_empty()).then_some(id)
}

/// Whether a `podman exec` client into the container whose full id is `id` is
/// running on this host. outrig addresses a container it created by its id
/// rather than its name (`Container::selector`), so the name is not in the
/// client's argv.
async fn probe_client_running(id: &str) -> bool {
    Command::new("pgrep")
        .args(["-f", &format!("podman exec .*{id} ")])
        .stdout(Stdio::null())
        .status()
        .await
        .expect("spawn pgrep")
        .success()
}

/// The library's pre-warm command shares session cache tags rather than the
/// standalone project's stable ref, and stamps the full sidecar metadata.
#[tokio::test]
async fn user_library_build_caches_and_inspects_sidecar_defaults() {
    let _guard = E2E_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let global = tmp.path().join("config.toml");
    std::fs::write(&global, "").unwrap();
    let name = format!("outrig-library-{}", std::process::id());
    let project = tmp.path().join("images").join(&name);
    write_project(
        &project,
        "FROM docker.io/library/alpine:latest\nCMD [\"sleep\", \"infinity\"]\n",
        "[image]\nref = 'unused-stable-ref'\n[mcp]\nfs = ['mcp-fs']\n[sidecar]\nworkspace = 'ro'\n",
    );
    let args = [
        "--global-config",
        global.to_str().unwrap(),
        "image",
        "build",
        "--user",
        "--no-test",
    ];
    let first = timeout(
        LIGHT_TIMEOUT,
        Command::new(env!("CARGO_BIN_EXE_outrig"))
            .args(args)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "{stderr}");
    let tag = stderr
        .lines()
        .find_map(|line| line.strip_prefix("[outrig] building image "))
        .expect("build prints content-hash tag");
    assert!(tag.starts_with(&format!("{name}:")), "{tag}");
    let second = timeout(
        LIGHT_TIMEOUT,
        Command::new(env!("CARGO_BIN_EXE_outrig"))
            .args(args)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(String::from_utf8_lossy(&second.stderr).contains("cached:"));
    let inspect = outrig_image_inspect(tag, LIGHT_TIMEOUT).await;
    assert!(inspect.status.success());
    assert!(String::from_utf8_lossy(&inspect.stdout).contains("sidecar: {\"workspace\":\"ro\"}"));
    let _ = Command::new("podman").args(["rmi", tag]).output().await;
}
