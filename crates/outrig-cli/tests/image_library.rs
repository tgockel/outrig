//! Per-user discovery and CLI surfaces without a real container engine.
mod common;

use common::{GLOBAL_WITH_MODEL, RepoDir, run_outrig_output, utf8};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn fixture(repo_text: &str) -> RepoDir {
    let repo = RepoDir::new();
    fs::create_dir_all(repo.path().join(".agents/outrig")).unwrap();
    fs::write(repo.path().join(".agents/outrig/config.toml"), repo_text).unwrap();
    fs::write(repo.beside("global.toml"), GLOBAL_WITH_MODEL).unwrap();
    let project = repo.beside("images/git-tools");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("Dockerfile"), "FROM scratch\n").unwrap();
    fs::write(
        project.join("image.toml"),
        "[image]\nref = 'stable'\n[mcp]\ngit = ['git-mcp']\n[sidecar]\nworkspace = 'ro'\n",
    )
    .unwrap();
    repo
}

#[tokio::test]
async fn init_user_writes_only_beside_the_selected_global_file() {
    let repo = fixture("");
    let output = run_outrig_output(
        repo.path(),
        &[
            "--global-config",
            utf8(&repo.beside("global.toml")),
            "image",
            "init",
            "--user",
            "new-tools",
        ],
        &[],
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(repo.beside("images/new-tools/image.toml").is_file());
    assert!(repo.beside("images/new-tools/Dockerfile").is_file());
    assert!(!repo.path().join("new-tools").exists());
    let output = run_outrig_output(
        repo.path(),
        &[
            "--global-config",
            utf8(&repo.beside("global.toml")),
            "image",
            "init",
            "--user",
            "../escape",
        ],
        &[],
    )
    .await;
    assert!(!output.status.success());
    assert!(!repo.beside("escape").exists());
}

#[tokio::test]
async fn default_agent_and_explicit_image_names_reach_the_engine() {
    for text in [
        "default-image = 'git-tools'\n",
        "default-agent = 'coding'\n[agents.coding]\nimage = 'git-tools'\n",
        "",
    ] {
        let repo = fixture(text);
        for command in ["run", "run-new"] {
            let global = repo.beside("global.toml");
            let mut args = vec!["--global-config", utf8(&global), command];
            if text.is_empty() {
                args.extend(["--image", "git-tools"]);
            }
            let output = run_outrig_output(repo.path(), &args, &[]).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "stub engine must fail");
            assert!(!stderr.contains("does not match any"), "{stderr}");
            assert!(!stderr.contains("UnknownDefaultImage"), "{stderr}");
            assert!(stderr.contains("buildah"), "{stderr}");
        }
    }
}

#[tokio::test]
async fn list_shows_all_sources_and_build_user_reuses_cache() {
    let repo = fixture("[images.repo-image]\nimage-name = 'repo:1'\n");
    let global = repo.beside("global.toml");
    fs::write(
        &global,
        format!("{GLOBAL_WITH_MODEL}\n[images.global-image]\nimage-name = 'global:1'\n"),
    )
    .unwrap();
    let engines = tempfile::tempdir().unwrap();
    let script = "#!/bin/sh\nif [ \"$1\" = images ]; then echo cached-image-id; exit 0; fi\nif [ \"$1 $2\" = \"image exists\" ]; then exit 0; fi\nexit 97\n";
    // A cache hit is the only successful engine operation. Any build or
    // validation-container attempt fails this test instead of touching podman.
    for name in ["podman", "buildah"] {
        let path = engines.path().join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        engines.path().display(),
        std::env::var("PATH").unwrap()
    );
    let env = [("PATH", Path::new(&path))];
    let output = run_outrig_output(
        repo.path(),
        &["--global-config", utf8(&global), "image", "ls"],
        &env,
    )
    .await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for text in [
        "repo-image",
        "global-image",
        "git-tools",
        "library:",
        "global:",
        "repo:",
        "cached (git-tools:",
    ] {
        assert!(stdout.contains(text), "{stdout}");
    }
    for _ in 0..2 {
        let output = run_outrig_output(
            repo.path(),
            &["--global-config", utf8(&global), "image", "build", "--user"],
            &env,
        )
        .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.contains("cached: git-tools:"), "{stderr}");
        assert!(!stderr.contains("repo-image"), "{stderr}");
    }
    let output = run_outrig_output(
        repo.path(),
        &["--global-config", utf8(&global), "build", "--all"],
        &env,
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("git-tools:"),
        "--all must not build the library: {stderr}"
    );
}

#[tokio::test]
async fn image_list_distinguishes_cache_absence_from_engine_failures() {
    let repo = fixture("[images.pulled]\nimage-name = 'pulled:1'\n");
    let global = repo.beside("global.toml");
    let engines = tempfile::tempdir().unwrap();
    let buildah = engines.path().join("buildah");
    fs::write(&buildah, "#!/bin/sh\nexit 98\n").unwrap();
    fs::set_permissions(&buildah, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        engines.path().display(),
        std::env::var("PATH").unwrap()
    );
    for (exit, expected) in [
        (0, "cached ("),
        (1, "missing ("),
        (125, "unavailable ("),
        (97, "unavailable ("),
    ] {
        let executable = engines.path().join("podman");
        fs::write(&executable, format!("#!/bin/sh\n[ \"$1 $2\" = \"image exists\" ] || exit 98\necho 'storage unavailable' >&2\nexit {exit}\n")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let output = run_outrig_output(
            repo.path(),
            &["--global-config", utf8(&global), "image", "ls"],
            &[("PATH", Path::new(&path))],
        )
        .await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for name in ["git-tools", "pulled"] {
            let row = stdout
                .lines()
                .find(|line| line.starts_with(&format!("{name}\t")))
                .unwrap();
            assert!(row.contains(expected), "exit {exit}: {stdout}");
        }
        if exit > 1 {
            assert!(stdout.contains("storage unavailable"), "{stdout}");
        }
    }
}
