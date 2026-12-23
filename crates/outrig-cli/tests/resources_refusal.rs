//! Permanent legacy refusal and the temporary run-new refusal, without an engine.
mod common;
use common::GLOBAL_WITH_MODEL;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio};

const SLOT: &str =
    "\n[[workspace.resources]]\nname='context'\ncontainer-path='/resources/context'\n";

async fn run(
    dir: &Path,
    command: &[&str],
    global_slot: bool,
    policy_only: bool,
) -> (String, String, std::path::PathBuf) {
    let repo = dir.join("repo");
    let config = repo.join(".agents/outrig/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let global = dir.join("global.toml");
    let text = if policy_only {
        "\n[resource-policy]\nagent-roots=[]\n"
    } else {
        SLOT
    };
    fs::write(
        &global,
        format!("{GLOBAL_WITH_MODEL}{}", if global_slot { text } else { "" }),
    )
    .unwrap();
    fs::write(&config, if global_slot { "" } else { text }).unwrap();
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let trace = dir.join("engine-calls");
    for name in ["podman", "buildah"] {
        let stub = bin.join(name);
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\necho engine-stub >&2\nexit 1\n",
                trace.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_outrig"))
            .args([
                "--global-config",
                global.to_str().unwrap(),
                "--session-root",
                dir.join("sessions").to_str().unwrap(),
            ])
            .args(command)
            .current_dir(repo)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("OUTRIG_TEST_KEY", "test-key")
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!output.status.success());
    (
        String::from_utf8_lossy(&output.stderr).into_owned(),
        fs::read_to_string(trace).unwrap_or_default(),
        if global_slot { global } else { config },
    )
}

#[tokio::test]
async fn each_command_names_the_declaring_file_before_any_engine_call_even_with_attach() {
    for command in [
        vec!["run"],
        vec!["run-legacy"],
        vec!["mcp"],
        vec!["mcp", "--attach", "not-a-session"],
        vec!["run-new"],
    ] {
        for global in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (stderr, calls, declared) = run(tmp.path(), &command, global, false).await;
            assert!(
                stderr.contains("does not support resources"),
                "{command:?}: {stderr}"
            );
            assert!(stderr.contains(declared.to_str().unwrap()), "{stderr}");
            assert!(calls.is_empty(), "engine called before refusal: {calls}");
        }
    }
}

#[tokio::test]
async fn policy_alone_does_not_refuse_or_add_a_resource_prerequisite() {
    for command in [
        vec!["run", "--image", "raw-test-image"],
        vec!["mcp", "--image", "raw-test-image"],
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (stderr, calls, _) = run(tmp.path(), &command, true, true).await;
        assert!(!stderr.contains("does not support resources"), "{stderr}");
        assert!(
            !calls.is_empty(),
            "ordinary launch should reach the engine stub: {stderr}"
        );
        assert!(!stderr.contains("FUSE"), "{stderr}");
    }
}
