//! The built-in default image-config, exercised without a container runtime.
//!
//! Deliberately not `e2e`-gated. CI compiles the e2e suite but never runs it
//! (`.github/workflows/ci.yml`), so the assertions that keep this feature
//! honest day to day have to be reachable without podman.
//!
//! Two mechanisms make that true. Every assertion here is about *name
//! resolution*, which happens before the first podman call -- and for the
//! commands that would go on to pull, [`common::run_outrig`] puts a `podman` and
//! `buildah` that fail immediately on `PATH`. Without that stub,
//! `outrig build --image outrig-default` really pulls ~300 MB on a cold
//! machine and then trips the timeout. It also pins `XDG_CACHE_HOME` to a
//! tempdir so the built-in's materialized Dockerfile never touches the
//! developer's real `~/.cache/outrig`.

mod common;

use common::{GLOBAL_WITH_MODEL, RepoDir, run_outrig, run_outrig_with_env};

/// Write a repo config into a fresh tempdir repo, and a global config beside
/// it: the repo is the default workspace, and one that holds the global config
/// is refused (#609).
fn repo_with(config_toml: &str) -> RepoDir {
    let repo = RepoDir::new();
    let cfg_dir = repo.path().join(".agents/outrig");
    std::fs::create_dir_all(&cfg_dir).expect("create config dir");
    std::fs::write(cfg_dir.join("config.toml"), config_toml).expect("write repo config");
    std::fs::write(repo.beside("global.toml"), GLOBAL_WITH_MODEL).expect("write global");
    repo
}

fn global_arg(repo: &RepoDir) -> String {
    repo.beside("global.toml")
        .to_str()
        .expect("utf-8")
        .to_string()
}

/// The headline: in a directory with no repo config and no global config, the
/// blocker is the *model*, not the image. Before the built-in default existed
/// this run had two blockers; the image one is gone.
#[tokio::test]
async fn a_bare_directory_now_fails_only_on_the_model() {
    let repo = tempfile::tempdir().expect("tempdir repo");
    let sessions = tempfile::tempdir().expect("tempdir sessions");
    // No `--global-config`, and nothing where the default would be.
    let config_home = tempfile::tempdir().expect("tempdir config home");

    let (ok, stderr) = run_outrig_with_env(
        repo.path(),
        &[
            "--session-root",
            sessions.path().to_str().expect("utf-8"),
            "run",
        ],
        &[("XDG_CONFIG_HOME", config_home.path())],
    )
    .await;

    assert!(
        !ok,
        "a run with no model anywhere must still fail:\n{stderr}"
    );
    assert!(
        stderr.contains("no model selected"),
        "the remaining blocker should be the model: {stderr}"
    );
    assert!(
        !stderr.contains("no --image"),
        "the image rung must no longer be a blocker: {stderr}"
    );
}

/// `--all` means "every image-config *you* declared". Pulling and building
/// outrig's fallback in every repo would be a surprise, and an expensive one.
#[tokio::test]
async fn build_all_never_targets_the_built_in() {
    let repo = repo_with("[images.mine]\nimage-name = \"docker.io/library/alpine:latest\"\n");

    let (_, stderr) = run_outrig(
        repo.path(),
        &["--global-config", &global_arg(&repo), "build", "--all"],
    )
    .await;

    assert!(
        !stderr.contains("outrig-default"),
        "--all must not reach outrig's built-in images: {stderr}"
    );
}

/// The built-in stays reachable by name, which is how the first-run pull and
/// build get paid deliberately rather than inside someone's first session.
/// Asserted through the *absence* of the "does not match any" error: resolving
/// the name is the behavior under test, not what podman then does with it.
#[tokio::test]
async fn the_built_in_is_reachable_by_name_from_build() {
    let repo = repo_with("");

    let (_, stderr) = run_outrig(
        repo.path(),
        &[
            "--global-config",
            &global_arg(&repo),
            "build",
            "--image",
            "outrig-default",
        ],
    )
    .await;

    assert!(
        !stderr.contains("does not match any [images.<name>]"),
        "`outrig build --image outrig-default` must resolve the built-in: {stderr}"
    );
}

/// `--image outrig-default` must mean the same thing to `run` as it does to
/// `build`. It is the name the banner prints, so it is the first thing a user
/// will type -- and without injection on this path it would fall through to
/// the raw-local-ref rule and fail at podman instead.
#[tokio::test]
async fn the_built_in_is_reachable_by_name_from_run() {
    let repo = repo_with("");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let (_, stderr) = run_outrig(
        repo.path(),
        &[
            "--global-config",
            &global_arg(&repo),
            "--session-root",
            sessions.path().to_str().expect("utf-8"),
            "run",
            "--image",
            "outrig-default",
        ],
    )
    .await;

    assert!(
        !stderr.contains("is not an [images.<name>]"),
        "`outrig run --image outrig-default` must resolve the built-in, not fall \
         through to the raw-local-ref rule: {stderr}"
    );
}

/// A config reference is validated before the built-in is injected; both stages must agree.
#[tokio::test]
async fn config_references_to_the_builtin_resolve_for_run_and_build() {
    for config in [
        "default-image = \"outrig-default\"\n",
        "[agents.a]\nimage = \"outrig-default\"\n",
    ] {
        let repo = repo_with(config);
        let sessions = tempfile::tempdir().expect("tempdir sessions");
        let args = [
            "--global-config",
            &global_arg(&repo),
            "--session-root",
            sessions.path().to_str().unwrap(),
            "run",
        ];
        let (_, stderr) = run_outrig(repo.path(), &args).await;
        assert!(
            !stderr.contains("does not match any [images.<name>]"),
            "{stderr}"
        );
        assert!(!stderr.contains("is not an [images.<name>]"), "{stderr}");
        if config.starts_with("default-image") {
            let (_, mcp_stderr) = run_outrig(
                repo.path(),
                &[
                    "--global-config",
                    &global_arg(&repo),
                    "--session-root",
                    sessions.path().to_str().unwrap(),
                    "mcp",
                ],
            )
            .await;
            assert!(
                !mcp_stderr.contains("does not match any [images.<name>]"),
                "{mcp_stderr}"
            );
            assert!(
                !mcp_stderr.contains("is not an [images.<name>]"),
                "{mcp_stderr}"
            );
            let (_, stderr) = run_outrig(
                repo.path(),
                &["--global-config", &global_arg(&repo), "build"],
            )
            .await;
            assert!(
                !stderr.contains("does not match any [images.<name>]"),
                "{stderr}"
            );
            assert!(!stderr.contains("is not an [images.<name>]"), "{stderr}");
        }
    }
}

/// A repo that declares the reserved name keeps it. The built-in steps aside
/// and says so, rather than silently taking the name over or half-merging into
/// it.
#[tokio::test]
async fn a_user_declared_reserved_name_wins_and_is_reported() {
    let repo =
        repo_with("[images.outrig-default]\nimage-name = \"docker.io/library/alpine:latest\"\n");
    let sessions = tempfile::tempdir().expect("tempdir sessions");

    let (_, stderr) = run_outrig(
        repo.path(),
        &[
            "--global-config",
            &global_arg(&repo),
            "--session-root",
            sessions.path().to_str().expect("utf-8"),
            "run",
        ],
    )
    .await;

    assert!(
        stderr.contains("shadows outrig's built-in default"),
        "a shadowed built-in must be reported, not silent: {stderr}"
    );
    assert!(
        !stderr.contains("using outrig's built-in default"),
        "the built-in must not also claim to be in play: {stderr}"
    );
    assert!(
        !stderr.contains("no --image") && !stderr.contains("does not match any"),
        "the user's own block must still resolve after the veto: {stderr}"
    );
}

/// Declaring any reserved name but `[images.outrig-default]` vetoes injection
/// and leaves no `[images.outrig-default]` behind. The session must name the
/// block that did it -- the one the note names -- rather than one the user
/// never wrote. It used to blame a `[sidecars.<name>]` block for all four.
/// Run through `mcp`, which reaches the cascade without resolving a model.
#[tokio::test]
async fn a_veto_without_a_default_image_names_the_vetoing_block() {
    for (kind, other, field) in [
        ("images", "sidecars", "image-name"),
        ("sidecars", "images", "image"),
    ] {
        for name in ["outrig-default-fs", "outrig-default-shell"] {
            let repo = repo_with(&format!(
                "[{kind}.{name}]\n{field} = \"docker.io/library/alpine:latest\"\n"
            ));
            let sessions = tempfile::tempdir().expect("tempdir sessions");

            let (ok, stderr) = run_outrig(
                repo.path(),
                &[
                    "--global-config",
                    &global_arg(&repo),
                    "--session-root",
                    sessions.path().to_str().expect("utf-8"),
                    "mcp",
                ],
            )
            .await;

            let block = format!("`[{kind}.{name}]`");
            assert!(!ok, "{block}: nothing resolves an image here:\n{stderr}");
            let error = stderr
                .lines()
                .find(|line| line.starts_with("error:"))
                .unwrap_or_else(|| panic!("{block}: no error line: {stderr}"));
            assert!(
                error.contains(&block) && error.contains("leaving no [images.outrig-default]"),
                "the error should name {block} and what it leaves missing: {stderr}"
            );
            assert!(
                !stderr.contains(&format!("[{other}.{name}]"))
                    && !stderr.contains("[sidecars.<name>]"),
                "{block}: must not name a block the user never wrote: {stderr}"
            );
            assert!(
                !stderr.contains("image-config \"outrig-default\" does not match"),
                "{block}: must not name a block the user never wrote: {stderr}"
            );
        }
    }
}
