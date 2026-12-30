//! Shared sidecar scaffolding must not shadow operator-owned image names.

mod common;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::timeout;

fn seed_repo(root: &Path, text: &str) {
    std::fs::create_dir_all(root.join(".agents/outrig")).unwrap();
    std::fs::write(root.join(".agents/outrig/config.toml"), text).unwrap();
}

async fn run(
    root: &Path,
    global: Option<&Path>,
    args: &[&str],
    script: &str,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_outrig"));
    if let Some(global) = global {
        command.arg("--global-config").arg(global);
    }
    let mut child = command
        .args(args)
        .current_dir(root)
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg"))
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .await
        .unwrap();
    timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn global_image_definitions_and_mcp_consumers_cannot_be_shadowed() {
    if !common::has_enter() {
        return;
    }
    for name in ["mcp-filesystem", "mcp-git"] {
        let definition = format!("[images.{name}]\nimage-name = 'operator/private:latest'\n");
        let consumers = [
            definition.clone(),
            format!(
                "{definition}\n[images.operator]\nimage-name = 'debian'\n[images.operator.mcp]\nserver = {{ image = '{name}' }}\n"
            ),
            format!("{definition}\n[mcp]\nserver = {{ image = '{name}' }}\n"),
            // A bare image ref becomes a config reference if we introduce its name.
            format!("[mcp]\nserver = {{ image = '{name}' }}\n"),
            format!(
                "[sidecars.operator]\nimage = '{name}'\n[mcp]\nserver = {{ sidecar = 'operator' }}\n"
            ),
            format!(
                "[images.operator]\nimage-name = 'debian'\n[images.operator.mcp]\nserver = {{ image = '{name}' }}\n"
            ),
        ];
        for text in consumers {
            for force in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let root = tmp.path();
                let repo_text = if force {
                    "[images.coding]\nimage-name = 'keep-primary'\n"
                } else {
                    "# keep repo\n"
                };
                seed_repo(root, repo_text);
                let primary = root.join(".agents/outrig/images/coding/Dockerfile");
                if force {
                    std::fs::create_dir_all(primary.parent().unwrap()).unwrap();
                    std::fs::write(&primary, "# keep Dockerfile\n").unwrap();
                }
                let global = root.join("operator.toml");
                std::fs::write(&global, &text).unwrap();
                let args = if force {
                    vec!["image", "add", "coding", "--force"]
                } else {
                    vec!["image", "add", "coding"]
                };
                let output = run(root, Some(&global), &args, "\n\nfs,git\n").await;
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    !output.status.success(),
                    "must not shadow {name}: {text}\n{stderr}"
                );
                assert!(
                    stderr.contains(name)
                        && stderr.contains("operator.toml")
                        && stderr.contains("global"),
                    "{stderr}"
                );
                assert_eq!(
                    std::fs::read_to_string(root.join(".agents/outrig/config.toml")).unwrap(),
                    repo_text
                );
                assert_eq!(std::fs::read_to_string(&global).unwrap(), text);
                assert_eq!(
                    std::fs::read_to_string(&primary).ok().as_deref(),
                    force.then_some("# keep Dockerfile\n")
                );
                for name in ["mcp-filesystem", "mcp-git"] {
                    assert!(!root.join(format!(".agents/outrig/images/{name}")).exists());
                }
            }
        }
    }
}

#[tokio::test]
async fn even_a_matching_global_recipe_is_not_copied_into_the_repo() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "# original\n");
    let global = tmp.path().join("operator.toml");
    std::fs::write(&global, "[images.mcp-filesystem]\nimage-name = 'docker.io/mcp/filesystem:latest'\n[mcp]\nfs = { image = 'mcp-filesystem' }\n").unwrap();
    let output = run(
        tmp.path(),
        Some(&global),
        &["image", "add", "coding"],
        "\n\nfs\n",
    )
    .await;
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml")).unwrap(),
        "# original\n"
    );
    assert!(!tmp.path().join(".agents/outrig/images").exists());
}

#[tokio::test]
async fn default_global_discovery_and_an_explicit_override_use_the_selected_file() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "# original\n");
    let default = tmp.path().join("xdg/outrig/config.toml");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, "[images.mcp-git]\nimage-name = 'operator/git'\n").unwrap();
    let output = run(tmp.path(), None, &["image", "add", "coding"], "\n\ngit\n").await;
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!tmp.path().join(".agents/outrig/images").exists());

    let explicit = tmp.path().join("other.toml");
    std::fs::write(&explicit, "[images.unrelated]\nimage-name = 'debian'\n").unwrap();
    let output = run(
        tmp.path(),
        Some(&explicit),
        &["image", "add", "coding"],
        "\n\nfs,git\n",
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn init_checks_the_global_config_it_was_given() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "# original\n");
    let global = tmp.path().join("operator.toml");
    std::fs::write(&global, "[images.mcp-git]\nimage-name = 'operator/git'\n").unwrap();
    let output = run(
        tmp.path(),
        Some(&global),
        &["init"],
        "\ncoding\n\n\nfs,git\nn\n",
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("mcp-git") && stderr.contains("operator.toml"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml")).unwrap(),
        "# original\n"
    );
    assert!(!tmp.path().join(".agents/outrig/images").exists());
}

#[tokio::test]
async fn unselected_global_sidecars_do_not_block_scaffolding() {
    for selected in ["none", "fs"] {
        if selected != "none" && !common::has_enter() {
            continue;
        }
        let tmp = tempfile::tempdir().unwrap();
        seed_repo(tmp.path(), "");
        let global = tmp.path().join("operator.toml");
        std::fs::write(&global, "[images.mcp-git]\nimage-name = 'operator/git'\n").unwrap();
        let output = run(
            tmp.path(),
            Some(&global),
            &["image", "add", "coding"],
            &format!("\n\n{selected}\n"),
        )
        .await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml"))
                .unwrap()
                .contains("mcp-git")
        );
    }
}

#[tokio::test]
async fn bootstrapped_init_also_preserves_global_sidecars() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let global = tmp.path().join("operator.toml");
    let original = "[images.mcp-git]\nimage-name = 'operator/git'\n";
    std::fs::write(&global, original).unwrap();
    let output = run(
        tmp.path(),
        Some(&global),
        &["init"],
        "\n\ncoding\n\n\n\n\nfs,git\nn\n",
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("mcp-git") && stderr.contains("global config"),
        "{stderr}"
    );
    assert_eq!(std::fs::read_to_string(&global).unwrap(), original);
    let repo = std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml")).unwrap();
    let cfg = outrig::config::Config::load_from_str(&repo).unwrap();
    assert!(
        cfg.images.is_empty(),
        "bootstrap must not publish image overrides: {repo}"
    );
    assert!(!tmp.path().join(".agents/outrig/images").exists());
}

#[tokio::test]
async fn absent_default_is_empty_but_missing_or_malformed_explicit_global_is_refused() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "# original\n");
    let global = tmp.path().join("operator.toml");
    for contents in [None, Some("[malformed")] {
        if let Some(contents) = contents {
            std::fs::write(&global, contents).unwrap();
        }
        let output = run(
            tmp.path(),
            Some(&global),
            &["image", "add", "coding"],
            "\n\nfs,git\n",
        )
        .await;
        assert!(
            !output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!tmp.path().join(".agents/outrig/images").exists());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml")).unwrap(),
            "# original\n"
        );
    }
    // Neither XDG nor HOME has a default file. The unrelated malformed file
    // above is not selected, so the normal no-global-config case still works.
    let output = run(
        tmp.path(),
        None,
        &["image", "add", "coding"],
        "\n\nfs,git\n",
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn a_global_collision_added_during_the_prompts_is_refused() {
    if !common::has_enter() {
        return;
    }
    use tokio::io::AsyncReadExt;
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "# original\n");
    let global = tmp.path().join("operator.toml");
    std::fs::write(&global, "").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_outrig"))
        .arg("--global-config")
        .arg(&global)
        .args(["image", "add", "coding"])
        .current_dir(tmp.path())
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    stdin.write_all(b"\n\n").await.unwrap();
    let mut transcript = Vec::new();
    timeout(Duration::from_secs(10), async {
        while !transcript.ends_with(b"MCP servers [default: fs]: ") {
            transcript.push(stderr.read_u8().await.unwrap());
        }
    })
    .await
    .unwrap();
    std::fs::write(
        &global,
        "[images.mcp-git]\nimage-name = 'new-operator-git'\n",
    )
    .unwrap();
    stdin.write_all(b"git\n").await.unwrap();
    drop(stdin);
    timeout(Duration::from_secs(10), stderr.read_to_end(&mut transcript))
        .await
        .unwrap()
        .unwrap();
    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&transcript);
    assert!(!status.success(), "{text}");
    assert!(
        text.contains("mcp-git") && text.contains("global config"),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml")).unwrap(),
        "# original\n"
    );
    assert!(!tmp.path().join(".agents/outrig/images").exists());
}

/// Create the operator's real standalone project, including sidecar defaults
/// that a same-named repo image would silently discard.
async fn library_project(
    root: &Path,
    global: Option<&Path>,
    name: &str,
    dir: &Path,
) -> (String, String) {
    let output = run(root, global, &["image", "init", "--user", name], "").await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = dir.join("image.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("\n[sidecar]\nworkspace = 'ro'\nargs = ['operator-default']\n");
    std::fs::write(config, &text).unwrap();
    (
        text,
        std::fs::read_to_string(dir.join("Dockerfile")).unwrap(),
    )
}

#[tokio::test]
async fn selected_user_library_projects_cannot_be_shadowed_even_with_force() {
    if !common::has_enter() {
        return;
    }
    for (name, server) in [("mcp-filesystem", "fs"), ("mcp-git", "git")] {
        for force in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let original_repo = format!(
                "[sidecars.operator]\nimage = '{name}'\n[images.existing]\nimage-name = 'debian'\n[images.existing.mcp]\nserver = {{ sidecar = 'operator' }}\n"
            );
            seed_repo(root, &original_repo);
            let global = root.join("operator.toml");
            std::fs::write(&global, "# operator config\n").unwrap();
            let project = root.join("images").join(name);
            let (original_config, original_dockerfile) =
                library_project(root, Some(&global), name, &project).await;
            let args = if force {
                vec!["image", "add", "coding", "--force"]
            } else {
                vec!["image", "add", "coding"]
            };
            let output = run(root, Some(&global), &args, &format!("\n\n{server}\n")).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "must not shadow {name}: {stderr}");
            assert!(
                stderr.contains("library")
                    && stderr.contains(&project.join("image.toml").display().to_string()),
                "{stderr}"
            );
            assert_eq!(
                std::fs::read_to_string(root.join(".agents/outrig/config.toml")).unwrap(),
                original_repo
            );
            assert_eq!(
                std::fs::read_to_string(project.join("image.toml")).unwrap(),
                original_config
            );
            assert_eq!(
                std::fs::read_to_string(project.join("Dockerfile")).unwrap(),
                original_dockerfile
            );
            assert!(!root.join(".agents/outrig/images").exists());
        }
    }
}

#[tokio::test]
async fn library_selection_follows_the_global_path_even_when_the_default_file_is_absent() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed_repo(root, "# original\n");
    let project = root.join("xdg/outrig/images/mcp-git");
    library_project(root, None, "mcp-git", &project).await;
    assert!(!root.join("xdg/outrig/config.toml").exists());
    let output = run(root, None, &["image", "add", "coding"], "\n\ngit\n").await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("library") && stderr.contains("image.toml"),
        "{stderr}"
    );
    assert!(!root.join(".agents/outrig/images").exists());

    // A different selected global file must not inspect the default library.
    let other = root.join("other/config.toml");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, "").unwrap();
    let output = run(root, Some(&other), &["image", "add", "coding"], "\n\ngit\n").await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn an_unselected_library_project_does_not_block_a_primary_without_mcps() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed_repo(root, "");
    let project = root.join("xdg/outrig/images/mcp-git");
    let original = library_project(root, None, "mcp-git", &project).await;
    let output = run(root, None, &["image", "add", "coding"], "\n\nnone\n").await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let repo = std::fs::read_to_string(root.join(".agents/outrig/config.toml")).unwrap();
    assert!(!repo.contains("mcp-git"), "{repo}");
    assert_eq!(
        std::fs::read_to_string(project.join("image.toml")).unwrap(),
        original.0
    );
}

#[tokio::test]
async fn a_build_without_the_launcher_refuses_selected_servers_before_writing() {
    if outrig::container::enter::is_available() {
        eprintln!("skipping no-launcher binary case: this build embeds outrig-enter");
        return;
    }
    for selected in ["fs", "git", "fs,git"] {
        for force in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let original = "# preserve config\n";
            seed_repo(root, original);
            let primary = root.join(".agents/outrig/images/coding/Dockerfile");
            if force {
                std::fs::create_dir_all(primary.parent().unwrap()).unwrap();
                std::fs::write(&primary, "# preserve Dockerfile\n").unwrap();
            }
            let args = if force {
                vec!["image", "add", "coding", "--force"]
            } else {
                vec!["image", "add", "coding"]
            };
            let output = run(root, None, &args, &format!("\n\n{selected}\n")).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{stderr}");
            assert!(
                stderr.contains("embedded outrig-enter")
                    && stderr.contains("select no MCP servers"),
                "{stderr}"
            );
            assert_eq!(
                std::fs::read_to_string(root.join(".agents/outrig/config.toml")).unwrap(),
                original
            );
            assert_eq!(
                std::fs::read_to_string(&primary).ok().as_deref(),
                force.then_some("# preserve Dockerfile\n")
            );
            for name in ["mcp-filesystem", "mcp-git"] {
                assert!(!root.join(format!(".agents/outrig/images/{name}")).exists());
            }
        }
    }
}
