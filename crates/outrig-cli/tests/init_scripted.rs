//! Integration tests for `outrig init`.
//!
//! Drives `init::run_with` end-to-end through scripted stdin against a
//! tempdir-rooted cwd + global-config path. Covers fresh-state setup
//! (everything written, parses + validates), the idempotent re-run case
//! (existing files left alone), and the repo phase's checks: a workspace
//! path a load would refuse is asked for again, and a file the next load
//! would refuse is not written.

mod common;

use std::path::Path;
use std::time::Duration;

use tokio::time::timeout;

use outrig::config::Config;
use outrig_cli::init::run_with;

use common::scripted_prompt;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Scripted stdin for an "all defaults" walk through every prompt.
///
/// Phase 1 -- global config (`config::init::run_with`, 12 prompts):
///   provider style/name/url/env-var, no extra provider,
///   define-a-model + model name/provider/identifier/max-tokens, no extra model,
///   use-as-default-model.
///
/// Phase 2 -- repo config (`init::repo::ensure`, 12 prompts when global
/// has providers + models):
///   configure-repo-models (Y) -> model name/provider/identifier/max-tokens,
///   add-another-model (N), use-as-default-model (Y),
///   agent name, preamble,
///   container name, workspace host-path, container-path.
///
/// Phase 3 -- container loop (4 prompts): base image, toolchains, mcp
/// servers, add-another (N). The container name was asked during
/// bootstrap and threaded into `container::add::run_with`; the
/// "add-first" gate is skipped when phase 2 bootstrapped a container.
///
/// Total: 12 + 12 + 4 = 28 newlines.
const ALL_DEFAULTS: &[u8] = &[b'\n'; 28];

#[tokio::test]
async fn fresh_state_writes_global_repo_and_container() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");

    let (mut prompt, _stderr_r) = scripted_prompt(ALL_DEFAULTS).await;

    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect("init must succeed");

    // Both files exist + parse + validate.
    assert!(global.is_file(), "global config not written");
    let global_text = std::fs::read_to_string(&global).unwrap();
    Config::load_from_str(&global_text)
        .unwrap()
        .validate(None)
        .unwrap();

    let repo_cfg_path = cwd.join(".agents/outrig/config.toml");
    assert!(repo_cfg_path.is_file(), "repo config not written");

    // Container name default = `<repo-folder-kebab>-standard` (== "repo-standard").
    // Agent name default = "coder" (constant, role-based).
    let dockerfile = cwd.join(".agents/outrig/images/repo-standard/Dockerfile");
    assert!(dockerfile.is_file(), "container Dockerfile not written");

    // Merged validation (with repo_root) succeeds: containers reference
    // existing dockerfile/context paths, default-* keys resolve, etc.
    let merged = Config::load(&cwd, Some(&global)).expect("merged config must load");
    assert_eq!(merged.default_image.as_deref(), Some("repo-standard"));
    assert_eq!(merged.default_agent.as_deref(), Some("coder"));
    assert_eq!(merged.default_model.as_deref(), Some("fast"));

    // Repo config carries the agent + workspace + container-loop output.
    let repo_text = std::fs::read_to_string(&repo_cfg_path).unwrap();
    assert!(repo_text.contains("[agents.coder]"), "{repo_text}");
    assert!(repo_text.contains("[workspace]"), "{repo_text}");
    assert!(repo_text.contains("[images.repo-standard]"), "{repo_text}");
}

/// #404: input ending at "Base image", after the repo bootstrap's answers are
/// in, leaves a config that names no image rather than one naming an image
/// that was never scaffolded.
#[tokio::test]
async fn interrupted_before_the_first_image_leaves_no_default_image() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");

    // Phases 1 and 2 (24 prompts), then EOF at the first image's "Base image".
    let (mut prompt, _stderr_r) = scripted_prompt(&ALL_DEFAULTS[..24]).await;
    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect_err("init must fail at EOF");

    Config::load(&cwd, Some(&global)).expect("interrupted config must still load");
    let repo_text = std::fs::read_to_string(cwd.join(".agents/outrig/config.toml")).unwrap();
    assert!(!repo_text.contains("default-image"), "{repo_text}");
    assert!(!repo_text.contains("[images."), "{repo_text}");
}

/// #1098: an `init` re-run after interruption should select the newly
/// scaffolded image even though the repo config already exists.
#[tokio::test]
async fn interrupted_init_selects_first_image_on_rerun() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");

    let (mut prompt, _stderr) = scripted_prompt(&ALL_DEFAULTS[..24]).await;
    run_with(false, Some(&global), &cwd, &mut prompt)
        .await
        .expect_err("EOF at the base-image prompt");

    // Existing global and repo configs: add-first, image name, base,
    // toolchains, MCPs, add-another.
    let (mut prompt, _stderr) = scripted_prompt(b"\n\n\n\n\n\n").await;
    run_with(false, Some(&global), &cwd, &mut prompt)
        .await
        .expect("re-run must complete the interrupted bootstrap");
    let cfg = Config::load(&cwd, Some(&global)).unwrap();
    assert_eq!(cfg.default_image.as_deref(), Some("repo-standard"));
    assert!(
        cwd.join(".agents/outrig/images/repo-standard/Dockerfile")
            .is_file()
    );
}

#[tokio::test]
async fn idempotent_rerun_leaves_files_untouched() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");

    // Pre-seed everything: do a fresh run first.
    let (mut prompt, _stderr_r) = scripted_prompt(ALL_DEFAULTS).await;
    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("seed init must not hang")
    .expect("seed init must succeed");

    let global_before = std::fs::read_to_string(&global).unwrap();
    let repo_cfg_path = cwd.join(".agents/outrig/config.toml");
    let repo_before = std::fs::read_to_string(&repo_cfg_path).unwrap();
    let dockerfile_path = cwd.join(".agents/outrig/images/repo-standard/Dockerfile");
    let dockerfile_before = std::fs::read_to_string(&dockerfile_path).unwrap();

    // Re-run: only the container-loop prompt fires (answer "no") -- both
    // the global and repo phases short-circuit on "exists".
    let (mut prompt, _stderr_r) = scripted_prompt(b"n\n").await;
    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("re-run must not hang")
    .expect("re-run must succeed");

    assert_eq!(
        std::fs::read_to_string(&global).unwrap(),
        global_before,
        "global config rewritten"
    );
    assert_eq!(
        std::fs::read_to_string(&repo_cfg_path).unwrap(),
        repo_before,
        "repo config rewritten"
    );
    assert_eq!(
        std::fs::read_to_string(&dockerfile_path).unwrap(),
        dockerfile_before,
        "Dockerfile rewritten"
    );
}

/// #403: `--force` does reach the global-config phase, rewriting an
/// existing file from scratch rather than skipping it as the undocumented
/// behavior used to.
#[tokio::test]
async fn force_rewrites_an_existing_global_config() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");

    // Pre-seed a global config naming a provider/model this run's answers
    // don't: if phase 1 reran, nothing here survives it.
    let pre_global = "default-model = \"stale\"\n\
                      \n\
                      [providers.stale-provider]\n\
                      style = \"openai\"\n\
                      base-url = \"https://stale.example/v1\"\n\
                      api-key = \"${STALE_API_KEY}\"\n\
                      \n\
                      [models.stale]\n\
                      provider = \"stale-provider\"\n\
                      identifier = \"stale-model\"\n";
    std::fs::write(&global, pre_global).unwrap();

    let (mut prompt, _stderr_r) = scripted_prompt(ALL_DEFAULTS).await;
    timeout(
        TEST_TIMEOUT,
        run_with(true, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect("init must succeed");

    let global_text = std::fs::read_to_string(&global).unwrap();
    assert_ne!(global_text, pre_global, "global config was not rewritten");
    assert!(
        !global_text.contains("stale"),
        "the pre-seeded provider/model survived --force:\n{global_text}"
    );
    Config::load_from_str(&global_text)
        .unwrap()
        .validate(None)
        .unwrap();

    // The rest of the flow still ran against the freshly-written global.
    let merged = Config::load(&cwd, Some(&global)).expect("merged config must load");
    assert_eq!(merged.default_model.as_deref(), Some("fast"));
}

#[tokio::test]
async fn skips_global_phase_when_global_exists() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");

    // Pre-seed a minimal global config. `default-model` lives at the top
    // because anything after a `[section]` header gets nested into that
    // section.
    let pre_global = "default-model = \"fast\"\n\
                      \n\
                      [providers.openai]\n\
                      style = \"chat-completions\"\n\
                      base-url = \"https://api.openai.com/v1\"\n\
                      api-key = \"${OPENAI_API_KEY}\"\n\
                      \n\
                      [models.fast]\n\
                      provider = \"openai\"\n\
                      identifier = \"gpt-4o-mini\"\n";
    std::fs::write(&global, pre_global).unwrap();

    // Script: phase 1 is skipped entirely. Phase 2 takes 12 defaults
    // (configure-repo-models=Y + model name/provider/identifier/max-tokens +
    // add-another=N + use-as-default=Y, agent x2, container name,
    // workspace x2); phase 3 takes 4 (base image, toolchains, mcp,
    // add-another -- the add-first gate is skipped after bootstrap).
    // Total 16.
    let script = b"\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect("init must succeed");

    assert_eq!(
        std::fs::read_to_string(&global).unwrap(),
        pre_global,
        "existing global was rewritten",
    );
    assert!(cwd.join(".agents/outrig/config.toml").is_file());
    assert!(
        cwd.join(".agents/outrig/images/repo-standard/Dockerfile")
            .is_file()
    );

    // Touch path: the merged load works against the pre-seeded global.
    let _merged: Config = Config::load(&cwd, Some(&global)).expect("merged config must load");
}

/// #330: the repo phase may define models but never a provider -- a provider
/// carries an API key, and a repo config may not declare one. A provider name
/// the global config lacks is re-asked rather than created, so the file this
/// phase writes is one its own next load accepts.
#[tokio::test]
async fn the_repo_phase_refuses_a_provider_the_global_config_lacks() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(
        &global,
        "default-model = \"fast\"\n\
         \n\
         [providers.openai]\n\
         style = \"chat-completions\"\n\
         base-url = \"https://api.openai.com/v1\"\n\
         api-key = \"${OPENAI_API_KEY}\"\n\
         \n\
         [models.fast]\n\
         provider = \"openai\"\n\
         identifier = \"gpt-4o-mini\"\n",
    )
    .unwrap();

    // Phase 1 is skipped. Phase 2: configure-repo-models (Y), model name
    // (default), provider `nowhere` -- unknown, so the prompt comes straight
    // back without offering to define it -- then `openai`, identifier
    // and max-tokens (defaults), add-another (N), use-as-default (Y), agent x2,
    // container name, workspace x2; phase 3 takes 4. One line more than the all-defaults
    // walk, for the re-asked provider: 17.
    let script = b"\n\nnowhere\nopenai\n\n\n\n\n\n\n\n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect("init must succeed");

    let repo_cfg = std::fs::read_to_string(cwd.join(".agents/outrig/config.toml")).unwrap();
    assert!(
        !repo_cfg.contains("[providers."),
        "the repo phase must not write a provider:\n{repo_cfg}"
    );
    assert!(
        repo_cfg.contains("provider = \"openai\""),
        "the model names the global provider:\n{repo_cfg}"
    );
    let _merged: Config = Config::load(&cwd, Some(&global)).expect("merged config must load");
}

/// #348: each workspace path is asked for until the rules a load applies take
/// it, rather than written as typed and refused by the next `outrig run`.
/// `src` names no directory in the repo, `workspace` is relative, and `/`
/// would cover the image's root filesystem (#341).
#[tokio::test]
async fn the_repo_phase_asks_again_for_a_workspace_path_the_load_would_refuse() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(
        &global,
        "default-model = \"fast\"\n\
         \n\
         [providers.openai]\n\
         style = \"chat-completions\"\n\
         base-url = \"https://api.openai.com/v1\"\n\
         api-key = \"${OPENAI_API_KEY}\"\n\
         \n\
         [models.fast]\n\
         provider = \"openai\"\n\
         identifier = \"gpt-4o-mini\"\n",
    )
    .unwrap();

    // Phase 1 is skipped. Phase 2 walks the defaults up to the workspace --
    // configure-repo-models (Y), model name/provider/identifier/max-tokens, add-another
    // (N), use-as-default (Y), agent name, preamble, image name -- then
    // host-path `src`, refused, and the default; container-path `workspace`
    // and `/`, both refused, and the default. Phase 3 takes 4. Three lines
    // more than the all-defaults walk, one per refusal: 19.
    let script = b"\n\n\n\n\n\n\n\n\n\nsrc\n\nworkspace\n/\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect("init must succeed");

    let merged = Config::load(&cwd, Some(&global)).expect("merged config must load");
    assert_eq!(merged.workspace.declared_host_path(), Some(Path::new(".")));
    assert_eq!(
        merged.workspace.declared_container_path(),
        Some(Path::new("/workspace"))
    );
}

/// #348: the repo phase reads the file it is about to write as the next load
/// will -- merged over the global config -- and writes nothing that load
/// would refuse. The global `default-model` here names no model, so the
/// summary drops it and the agent is asked for one; declining a repo
/// default-model still leaves the merge inheriting the dangling one, which is
/// a file `outrig run` used to be the first to refuse.
#[tokio::test]
async fn the_repo_phase_writes_nothing_the_next_load_would_refuse() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(
        &global,
        "default-model = \"ghost\"\n\
         \n\
         [providers.openai]\n\
         style = \"chat-completions\"\n\
         base-url = \"https://api.openai.com/v1\"\n\
         api-key = \"${OPENAI_API_KEY}\"\n\
         \n\
         [models.fast]\n\
         provider = \"openai\"\n\
         identifier = \"gpt-4o-mini\"\n",
    )
    .unwrap();

    // Phase 1 is skipped. Phase 2: configure-repo-models (n), set a repo
    // default-model (n; it defaults to yes, the global default having been
    // dropped), agent name, model for this agent (`fast`), preamble, image
    // name, workspace x2. The check refuses before phase 3 asks anything.
    let script = b"n\nn\n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    let err = timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect_err("init must refuse a config the next load would refuse");

    let msg = err.to_string();
    assert!(msg.contains("default-model \"ghost\""), "{msg}");
    assert!(msg.contains(".agents/outrig/config.toml"), "{msg}");
    assert!(!cwd.join(".agents").exists(), "nothing may be written");
}

/// With no model anywhere, the agent is written without one and the wizard
/// says so, so the check leaves that agent out rather than refusing it. A
/// global row the summary dropped as unloadable is no model to choose, and
/// the refusal names that row -- not the agent it left without a model.
#[tokio::test]
async fn the_repo_phase_names_a_broken_global_model_rather_than_the_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(
        &global,
        "[providers.openai]\n\
         style = \"chat-completions\"\n\
         base-url = \"https://api.openai.com/v1\"\n\
         api-key = \"${OPENAI_API_KEY}\"\n\
         \n\
         [models.broken]\n\
         alias = \"ghost\"\n",
    )
    .unwrap();

    // Phase 1 is skipped. Phase 2: configure-repo-models (n); with no global
    // model left to pick, neither the repo default-model nor the agent's
    // model is asked for. Then agent name, preamble, image name, workspace x2.
    let script = b"n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    let err = timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect_err("init must refuse a config the next load would refuse");

    let msg = err.to_string();
    assert!(msg.contains("alias target \"ghost\""), "{msg}");
    assert!(!msg.contains("omits 'model'"), "{msg}");
    assert!(!cwd.join(".agents").exists(), "nothing may be written");
}

/// A global config whose agent `reviewer` names `image`, and that inherits
/// `fast` as its model.
fn global_with_reviewer_image(image: &str) -> String {
    format!(
        "default-model = \"fast\"\n\
         \n\
         [providers.openai]\n\
         style = \"chat-completions\"\n\
         base-url = \"https://api.openai.com/v1\"\n\
         api-key = \"${{OPENAI_API_KEY}}\"\n\
         \n\
         [models.fast]\n\
         provider = \"openai\"\n\
         identifier = \"gpt-4o-mini\"\n\
         \n\
         [agents.reviewer]\n\
         image = \"{image}\"\n"
    )
}

/// The image the repo phase names is the one the `image add` after it
/// writes, so the check takes a reference to it as resolved: here a global
/// agent's `image`, which loads once that block lands.
#[tokio::test]
async fn the_repo_phase_takes_a_reference_to_the_image_it_is_about_to_add() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, global_with_reviewer_image("standard")).unwrap();

    // Phase 1 is skipped. Phase 2: configure-repo-models (n), set a repo
    // default-model (no; the global one is inherited), agent name, preamble,
    // image name `standard`, workspace x2. Phase 3 takes 4.
    let script = b"n\n\n\n\nstandard\n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect("init must succeed");

    let merged = Config::load(&cwd, Some(&global)).expect("merged config must load");
    assert!(merged.images.contains_key("standard"));
}

/// A global agent using a CLI built-in image survives the merge when the
/// wizard creates a different agent and image. Preflight must use the same
/// image-name policy as the runtime loader, without injecting definitions.
#[tokio::test]
async fn repo_phase_accepts_global_agent_pinned_to_builtin_image() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, global_with_reviewer_image("outrig-default")).unwrap();

    // The new agent and image are both `standard`, leaving reviewer intact.
    let (mut prompt, _stderr_r) = scripted_prompt(b"n\n\n\n\nstandard\n\n\n\n\n\n\n").await;
    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect("init should accept a global built-in image reference");

    let cfg = Config::load_with(
        &cwd,
        Some(&global),
        outrig::config::ConfigValidationOptions::new().with_known_image_names(&["outrig-default"]),
    )
    .expect("runtime policy validates the merged config");
    assert_eq!(
        cfg.agents["reviewer"].image.as_deref(),
        Some("outrig-default")
    );
    assert!(cfg.images.contains_key("standard"));
    assert!(!cfg.images.contains_key("outrig-default"));
}

/// Only the image about to be added is taken as resolved: a reference to an
/// image no config declares is refused as the next load would refuse it.
#[tokio::test]
async fn the_repo_phase_refuses_a_reference_to_an_image_nothing_declares() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, global_with_reviewer_image("elsewhere")).unwrap();

    // As above, through the workspace; the check refuses before phase 3.
    let script = b"n\n\n\n\nstandard\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    let err = timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect_err("init must refuse a config the next load would refuse");

    let msg = err.to_string();
    assert!(msg.contains("image=\"elsewhere\""), "{msg}");
    assert!(!cwd.join(".agents").exists(), "nothing may be written");
}

/// Publish only after the repo phase has passed its absence check and is
/// waiting for an answer. No sleeps or scheduler-dependent creation races.
#[tokio::test]
async fn repo_config_created_during_prompts_is_kept_even_with_force() {
    use outrig_cli::init::prompt::TerminalPrompt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, duplex};

    for (force, dangling) in [(false, false), (true, false), (false, true), (true, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        std::fs::create_dir(&cwd).unwrap();
        let global = tmp.path().join("global.toml");
        let target = cwd.join(".agents/outrig/config.toml");
        let (mut stdin_w, stdin_r) = duplex(4096);
        let (stderr_w, mut stderr_r) = duplex(4096);
        let mut prompt = TerminalPrompt::new(BufReader::new(stdin_r), stderr_w);

        let competing_writer = async {
            // Complete the global phase, but withhold all repo answers.
            stdin_w.write_all(&ALL_DEFAULTS[..12]).await.unwrap();
            let mut output = Vec::new();
            while !output
                .ends_with(b"Would you like to configure LLM models specific to this repo?")
            {
                output.push(stderr_r.read_u8().await.unwrap());
            }
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            if dangling {
                std::os::unix::fs::symlink("missing-config.toml", &target).unwrap();
            } else {
                std::fs::write(&target, "# created during repo prompts\n").unwrap();
            }
            stdin_w.write_all(&ALL_DEFAULTS[12..]).await.unwrap();
        };
        let (result, ()) = timeout(TEST_TIMEOUT, async {
            tokio::join!(
                run_with(force, Some(&global), &cwd, &mut prompt),
                competing_writer
            )
        })
        .await
        .expect("init must not hang");

        let err = result.expect_err("must not replace the competing repo config");
        let msg = err.to_string();
        assert!(msg.contains(&target.display().to_string()), "{msg}");
        assert!(msg.contains("already exists"), "{msg}");
        assert!(
            !msg.contains("--force"),
            "force cannot rewrite a repo config: {msg}"
        );
        if dangling {
            assert_eq!(
                std::fs::read_link(&target).unwrap(),
                Path::new("missing-config.toml")
            );
            assert!(!target.exists(), "the dangling link must remain dangling");
        } else {
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "# created during repo prompts\n"
            );
        }
        assert!(
            !cwd.join(".agents/outrig/images").exists(),
            "stop before image setup"
        );
        assert_eq!(
            std::fs::read_dir(target.parent().unwrap())
                .unwrap()
                .filter(
                    |e| e.as_ref().unwrap().file_name() != ".global.toml.outrig.lock"
                        && e.as_ref().unwrap().file_name() != ".config.toml.outrig.lock"
                        && e.as_ref().unwrap().file_name() != ".gitignore"
                )
                .count(),
            1,
            "no staged temp file should be left behind"
        );
    }
}

#[tokio::test]
async fn generated_lock_is_not_committed_and_a_clone_can_add_an_image() {
    if !common::has_enter() {
        return;
    }
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let global = tmp.path().join("global.toml");
    let (mut prompt, _stderr) = scripted_prompt(ALL_DEFAULTS).await;
    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &repo, &mut prompt),
    )
    .await
    .unwrap()
    .unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", ".agents/"]);
    let files = git(&repo, &["ls-files"]);
    assert!(files.contains(".agents/outrig/.gitignore"), "{files}");
    assert!(!files.contains(".outrig.lock"), "{files}");
    assert!(
        repo.join(".agents/outrig/.config.toml.outrig.lock")
            .is_file()
    );
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "config",
        ],
    );
    let clone = tmp.path().join("clone");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            repo.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    assert!(
        !clone
            .join(".agents/outrig/.config.toml.outrig.lock")
            .exists()
    );
    let (mut prompt, _stderr) = scripted_prompt(b"\n\n\n").await;
    timeout(
        TEST_TIMEOUT,
        outrig_cli::image_setup::add::run_with(
            &clone,
            Some(&global),
            Some("another".to_string()),
            false,
            &mut prompt,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        clone
            .join(".agents/outrig/images/another/Dockerfile")
            .is_file()
    );
    assert!(
        git(
            &clone,
            &["check-ignore", ".agents/outrig/.config.toml.outrig.lock"]
        )
        .contains(".config.toml.outrig.lock")
    );
}

#[tokio::test]
async fn read_only_correct_ignore_allows_init_and_image_add() {
    if !common::has_enter() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let parent = repo.join(".agents/outrig");
    std::fs::create_dir_all(&parent).unwrap();
    let ignore = parent.join(".gitignore");
    let original = b"# hand-maintained\n.*.outrig.lock\ncache/\n";
    std::fs::write(&ignore, original).unwrap();
    std::fs::set_permissions(&ignore, std::fs::Permissions::from_mode(0o444)).unwrap();
    let global = tmp.path().join("global.toml");
    let (mut prompt, _stderr) = scripted_prompt(ALL_DEFAULTS).await;
    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &repo, &mut prompt),
    )
    .await
    .unwrap()
    .unwrap();
    let (mut prompt, _stderr) = scripted_prompt(b"\n\n\n").await;
    timeout(
        TEST_TIMEOUT,
        outrig_cli::image_setup::add::run_with(
            &repo,
            Some(&global),
            Some("another".to_string()),
            false,
            &mut prompt,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(std::fs::read(&ignore).unwrap(), original);
    assert_eq!(
        std::fs::metadata(ignore).unwrap().permissions().mode() & 0o7777,
        0o444
    );
    Config::load(&repo, Some(&global)).unwrap();
}

/// #282: the repo walk uses the same ceiling prompt, writes it on the model
/// rather than the agent, and leaves the global config's defaults alone.
#[tokio::test]
async fn repo_model_can_set_max_tokens() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");

    // Global defaults (12), then repo configure-models/name/provider/identifier,
    // max-tokens, and the rest of the repo + image defaults (11).
    let script = format!("{}8192{}", "\n".repeat(16), "\n".repeat(12));
    let (mut prompt, _stderr) = scripted_prompt(script.as_bytes()).await;
    timeout(
        TEST_TIMEOUT,
        run_with(false, Some(&global), &cwd, &mut prompt),
    )
    .await
    .expect("init must not hang")
    .expect("init must succeed");

    let global_cfg = Config::load_from_str(&std::fs::read_to_string(&global).unwrap()).unwrap();
    assert_eq!(global_cfg.models["fast"].max_tokens, None);
    let merged = Config::load(&cwd, Some(&global)).expect("merged config must load");
    assert_eq!(merged.models["fast"].max_tokens, Some(8192));
    assert_eq!(merged.agents["coder"].max_tokens, None);
}
