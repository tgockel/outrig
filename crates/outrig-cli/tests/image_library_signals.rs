//! Full, open stderr pipes must not prevent cancellation or awaited validation cleanup.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{PipeWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

const SIGNALS: [(Signal, i32); 3] = [
    (Signal::SIGINT, 130),
    (Signal::SIGTERM, 143),
    (Signal::SIGHUP, 129),
];
const CEILING: Duration = Duration::from_secs(15);

fn stub(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn project(root: &Path) -> PathBuf {
    let dir = root.join("images/tools");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Dockerfile"), "FROM scratch\n").unwrap();
    fs::write(
        dir.join("image.toml"),
        "[image]\nref = 'tools'\n[mcp]\nfs = ['mcp-fs']\n",
    )
    .unwrap();
    dir
}

fn path_with(tools: &Path) -> std::ffi::OsString {
    let mut path = tools.as_os_str().to_owned();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

// Fill without assuming how much the child has already written. Restore the
// shared open-file flags before releasing any child that might write again.
fn fill_pipe(writer: &mut PipeWriter) {
    let fd = writer.as_raw_fd();
    // SAFETY: fd is an owned pipe writer; these fcntl commands take integer flags.
    let flags = unsafe { nix::libc::fcntl(fd, nix::libc::F_GETFL) };
    assert!(flags >= 0);
    // SAFETY: fd still names the pipe; the argument is an integer flag set.
    assert_eq!(
        unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFL, flags | nix::libc::O_NONBLOCK) },
        0
    );
    // A PIPE_BUF-sized write can report WouldBlock with a smaller gap left.
    // Fill that gap too, since even one progress line must be unable to fit.
    let bytes = [b'x'; 4096];
    for size in [bytes.len(), 1] {
        loop {
            match writer.write(&bytes[..size]) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("fill pipe: {e}"),
            }
        }
    }
    // SAFETY: fd still names the same pipe; restore the flags read above.
    assert_eq!(
        unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFL, flags) },
        0
    );
}

async fn stalled(pid: u32) {
    timeout(CEILING, async {
        loop {
            if fs::read_dir(format!("/proc/{pid}/task"))
                .unwrap()
                .filter_map(Result::ok)
                .any(|t| {
                    fs::read_to_string(t.path().join("wchan"))
                        .is_ok_and(|v| v.contains("pipe_write"))
                })
            {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a writer must actually be blocked before signaling");
}

async fn wait_for(path: &Path) {
    timeout(CEILING, async {
        while !path.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {}", path.display()));
}

#[tokio::test]
async fn signals_cancel_user_build_cache_notices_and_scan_warnings() {
    for warning in [false, true] {
        for named in [false, true] {
            for (signal, code) in SIGNALS {
                let tmp = tempfile::tempdir().unwrap();
                let root = tmp.path();
                let dir = project(root);
                if warning {
                    fs::write(dir.join("image.toml"), "[broken").unwrap();
                }
                let global = root.join("config.toml");
                fs::write(&global, "").unwrap();
                let tools = root.join("bin");
                fs::create_dir(&tools).unwrap();
                stub(
                    &tools,
                    "buildah",
                    "[ \"$1\" = images ] || exit 97\necho cached\n",
                );
                let (reader, mut writer) = std::io::pipe().unwrap();
                fill_pipe(&mut writer);
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_outrig"));
                cmd.arg("--global-config")
                    .arg(&global)
                    .args(["image", "build", "--user"]);
                if named {
                    cmd.arg("tools");
                }
                let mut child = cmd
                    .env("PATH", path_with(&tools))
                    .env_remove("RUST_LOG")
                    .env_remove("OUTRIG_LOG")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(writer)
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                stalled(child.id().unwrap()).await;
                kill(Pid::from_raw(child.id().unwrap() as i32), signal).unwrap();
                let status = timeout(Duration::from_secs(5), child.wait())
                    .await
                    .expect("a signal must not wait on the notice mutex or stderr")
                    .unwrap();
                assert_eq!(status.code(), Some(code), "{warning} {named} {signal:?}");
                drop(reader);
            }
        }
    }
}

#[tokio::test]
async fn signals_during_validation_output_await_container_stop_with_stderr_stalled() {
    for user in [false, true] {
        for (signal, code) in SIGNALS {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let dir = project(root);
            let global = root.join("config.toml");
            fs::write(&global, "").unwrap();
            let tools = root.join("bin");
            fs::create_dir(&tools).unwrap();
            stub(
                &tools,
                "buildah",
                "[ \"$1\" != images ] || exit 125\nexit 0\n",
            );
            let cid = "c".repeat(64);
            let iid = "a".repeat(64);
            let labels = serde_json::json!({"org.outrig.mcp": "{\"fs\":[\"mcp-fs\"]}"});
            stub(
                &tools,
                "podman",
                &format!(
                    r#"
case "$1 $2" in
  'run '*) touch "$STATE/running"; echo '{cid}'; exit 0 ;;
  'inspect '*) echo '{cid} {iid}'; exit 0 ;;
  'image inspect')
    # The idle launch reads the image id and entrypoint before it runs.
    case "$*" in *'"Id"'*) echo '{{"Id":"{iid}","Entrypoint":null}}'; exit 0 ;; esac
    if [ -e "$STATE/running" ]; then
      touch "$STATE/validation"
      while [ ! -e "$STATE/release" ]; do sleep 0.01; done
      echo '{labels}'
    else echo '{{}}'; fi
    exit 0 ;;
  'stop '*) sleep 0.05; touch "$STATE/stopped"; exit 0 ;;
  'rm '*) sleep 0.05; touch "$STATE/removed"; exit 0 ;;
esac
exit 97
"#
                ),
            );
            let (reader, mut writer) = std::io::pipe().unwrap();
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_outrig"));
            cmd.arg("--global-config")
                .arg(&global)
                .args(["image", "build", "--no-test"]);
            if user {
                cmd.arg("--user").arg("tools");
            } else {
                cmd.arg(&dir);
            }
            let mut child = cmd
                .env("PATH", path_with(&tools))
                .env("STATE", root)
                .env_remove("RUST_LOG")
                .env_remove("OUTRIG_LOG")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(writer.try_clone().unwrap())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            wait_for(&root.join("validation")).await;
            fill_pipe(&mut writer);
            fs::write(root.join("release"), "").unwrap();
            stalled(child.id().unwrap()).await;
            kill(Pid::from_raw(child.id().unwrap() as i32), signal).unwrap();
            let status = timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("validation must stop its container without draining stderr")
                .unwrap();
            assert_eq!(status.code(), Some(code), "user={user} {signal:?}");
            assert!(root.join("stopped").exists(), "must await stop before exit");
            assert!(
                root.join("removed").exists(),
                "must await removal before exit"
            );
            drop(reader);
        }
    }
}
