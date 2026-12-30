//! Integration tests for `outrig image add` driven through scripted
//! stdin (`tokio::io::duplex`) against tempdir-rooted repo configs. Asserts
//! the resulting Dockerfile, the appended `[images.<name>]` block,
//! idempotency without `--force`, `toml_edit`-style preservation of
//! surrounding comments, an inline `images` table, the refusal of an
//! `images` that is not a table before any prompt, that a config that
//! can't be written leaves no Dockerfile behind, that a name the image
//! can't be built under is refused as an argument and asked again at a
//! prompt, and that the bootstrap a fresh repo runs takes a given name as
//! its `default-image`.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::time::timeout;

use outrig::config::Config;
use outrig::error::OutrigError;
use outrig_cli::error::{CliError, Result};
use outrig_cli::image_setup::add::{run_bootstrapped, run_with};
use outrig_cli::init::prompt::{Field, PromptSource};
use outrig_cli::init::repo::resolve_or_bootstrap;

use common::scripted_prompt;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn seed_repo(root: &Path, initial_config: &str) {
    let cfg_dir = root.join(".agents/outrig");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(cfg_dir.join("config.toml"), initial_config).unwrap();
}

fn read_config(root: &Path) -> String {
    std::fs::read_to_string(root.join(".agents/outrig/config.toml")).unwrap()
}

fn coding_dockerfile(root: &Path) -> PathBuf {
    root.join(".agents/outrig/images/coding/Dockerfile")
}

/// The user-file names in `dir`, sorted, excluding the persistent config lock.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.retain(|name| name != ".config.toml.outrig.lock" && name != ".gitignore");
    names.sort();
    names
}

const STANDARD_SEED: &str = "[images.base]\nimage-name = \"debian\"\n";

/// The config from #186: valid, and spelling `images` as an inline table.
const INLINE_SEED: &str = "default-image = \"base\"\n\
     images = { base = { image-name = \"docker.io/library/debian:bookworm-slim\" } }\n";

/// A global config a merged load accepts: a provider, a model, and that
/// model as `default-model`.
const GLOBAL: &str = "default-model = \"fast\"\n\
     \n\
     [providers.openai]\n\
     style = \"chat-completions\"\n\
     base-url = \"https://api.openai.com/v1\"\n\
     api-key = \"${OPENAI_API_KEY}\"\n\
     \n\
     [models.fast]\n\
     provider = \"openai\"\n\
     identifier = \"gpt-4o-mini\"\n";

#[tokio::test]
async fn defaults_write_dockerfile_and_config_block() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "");

    // Three prompts after the name (which we pass as Some): base image
    // (default = first), toolchains (default = []), MCP servers (default = [fs]).
    let script = b"\n\n\n";
    let (mut prompt, _stderr) = scripted_prompt(script).await;

    timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("coding".to_string()),
            false,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect("run_with must succeed");

    let dockerfile_path = tmp.path().join(".agents/outrig/images/coding/Dockerfile");
    let dockerfile = std::fs::read_to_string(&dockerfile_path).unwrap();
    assert!(
        dockerfile.starts_with("FROM docker.io/library/debian:bookworm-slim"),
        "unexpected Dockerfile:\n{dockerfile}",
    );
    assert!(!dockerfile.contains("@modelcontextprotocol/server-filesystem"));
    assert!(
        dockerfile
            .trim_end()
            .ends_with("CMD [\"sleep\", \"infinity\"]"),
    );

    let cfg_text = std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml")).unwrap();
    assert!(cfg_text.contains("[images.coding]"), "{cfg_text}");
    assert!(
        cfg_text.contains("dockerfile = \".agents/outrig/images/coding/Dockerfile\""),
        "{cfg_text}",
    );
    assert!(cfg_text.contains("[images.coding.mcp]"));
    assert!(
        cfg_text.contains(
            "fs = { image = \"mcp-filesystem\", view = \"primary\", args = [\"/workspace\"] }"
        ),
        "{cfg_text}",
    );

    // Round-trip: parses + structurally validates.
    let cfg = Config::load_from_str(&cfg_text).expect("config must parse");
    cfg.validate(None).expect("config must validate");
}

#[tokio::test]
async fn refuses_when_dockerfile_already_exists() {
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "");
    let dockerfile_path = tmp.path().join(".agents/outrig/images/coding/Dockerfile");
    std::fs::create_dir_all(dockerfile_path.parent().unwrap()).unwrap();
    std::fs::write(&dockerfile_path, "# stale\n").unwrap();

    let (mut prompt, _stderr) = scripted_prompt(b"").await;

    let err = timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("coding".to_string()),
            false,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect_err("run_with must error when Dockerfile exists and force=false");

    let msg = format!("{err}");
    assert!(
        msg.contains("already exists") && msg.contains("--force"),
        "unexpected error: {msg}",
    );
    // Untouched.
    assert_eq!(
        std::fs::read_to_string(&dockerfile_path).unwrap(),
        "# stale\n"
    );
}

#[tokio::test]
async fn refuses_when_config_block_already_exists() {
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(
        tmp.path(),
        "[images.coding]\n\
         dockerfile = \".agents/outrig/images/coding/Dockerfile\"\n\
         context    = \".agents/outrig/images/coding\"\n\
         \n\
         [images.coding.mcp]\n",
    );

    let (mut prompt, _stderr) = scripted_prompt(b"").await;

    let err = timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("coding".to_string()),
            false,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect_err("run_with must error when block exists and force=false");

    let msg = format!("{err}");
    assert!(
        msg.contains("[images.coding]") && msg.contains("--force"),
        "unexpected error: {msg}",
    );
}

#[tokio::test]
async fn force_replaces_both_atomically() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(
        tmp.path(),
        "[images.coding]\n\
         dockerfile = \"old/Dockerfile\"\n\
         context    = \"old\"\n\
         \n\
         [images.coding.mcp]\n\
         fs = { command = [\"old-cmd\"] }\n",
    );
    let dockerfile_path = tmp.path().join(".agents/outrig/images/coding/Dockerfile");
    std::fs::create_dir_all(dockerfile_path.parent().unwrap()).unwrap();
    std::fs::write(&dockerfile_path, "# stale dockerfile\n").unwrap();

    let script = b"\n\n\n"; // base, toolchains, mcp -- all defaults.
    let (mut prompt, _stderr) = scripted_prompt(script).await;

    timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("coding".to_string()),
            true,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect("run_with --force must succeed");

    let dockerfile = std::fs::read_to_string(&dockerfile_path).unwrap();
    assert!(
        !dockerfile.contains("stale"),
        "Dockerfile not replaced:\n{dockerfile}",
    );
    assert!(dockerfile.starts_with("FROM docker.io/library/debian:bookworm-slim"));

    let cfg_text = std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml")).unwrap();
    assert!(
        !cfg_text.contains("old/Dockerfile"),
        "old [images.coding] not replaced:\n{cfg_text}",
    );
    assert!(
        !cfg_text.contains("old-cmd"),
        "old mcp entry not replaced:\n{cfg_text}",
    );
    assert!(
        cfg_text.contains("dockerfile = \".agents/outrig/images/coding/Dockerfile\""),
        "{cfg_text}",
    );
}

/// Runs `image add [<name>]` from `cwd` as the binary does: the bootstrap a
/// repo without a config gets, then the image-add flow, over one scripted
/// conversation.
async fn add_from(
    cwd: &Path,
    global: &Path,
    name: Option<&str>,
    script: &[u8],
) -> outrig_cli::error::Result<()> {
    let (mut prompt, _stderr) = scripted_prompt(script).await;
    let name = name.map(str::to_string);
    timeout(TEST_TIMEOUT, async {
        let (repo_root, name, bootstraps) =
            resolve_or_bootstrap(cwd, Some(global), name, &mut prompt).await?;
        if bootstraps {
            run_bootstrapped(&repo_root, Some(global), name, false, &mut prompt).await
        } else {
            run_with(&repo_root, Some(global), name, false, &mut prompt).await
        }
    })
    .await
    .expect("image add must not hang")
}

#[tokio::test]
async fn fallback_yes_bootstraps_repo_config() {
    if !common::has_enter() {
        return;
    }
    // tempdir lands under TMPDIR, outside any outrig-configured tree, so
    // `find_repo_root_from` walks all the way up and returns NoRepoConfig.
    // Use a named subdirectory so the folder-derived default name is
    // deterministic (`myproj-standard`).
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("myproj");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    let global = Path::new("/dev/null");

    // Script: configure-now (Y) + 5 repo-config defaults (container name,
    // workspace x2, agent name, preamble; the model section is
    // informational only when the global config is empty) + 3
    // container-add defaults (base, toolchains, mcp -- name was already
    // asked during bootstrap) = 9 prompts.
    let script = b"\n\n\n\n\n\n\n\n\n";
    add_from(&cwd, global, None, script)
        .await
        .expect("fallback flow must succeed");

    let cfg_path = cwd.join(".agents/outrig/config.toml");
    let dockerfile = cwd.join(".agents/outrig/images/myproj-standard/Dockerfile");
    assert!(cfg_path.is_file(), "repo config not bootstrapped");
    assert!(dockerfile.is_file(), "container Dockerfile not written");

    // Parse-only: the standalone repo config can't validate cross-references
    // that depend on the global config (e.g. `default-model`). The merged
    // case is exercised in `tests/init_scripted.rs::fresh_state_*`.
    let cfg = Config::load_from_str(&std::fs::read_to_string(&cfg_path).unwrap())
        .expect("repo config must parse");

    assert_eq!(cfg.default_image.as_deref(), Some("myproj-standard"));
    assert_eq!(cfg.default_agent.as_deref(), Some("coder"));
    assert!(cfg.images.contains_key("myproj-standard"));
    assert!(cfg.agents.contains_key("coder"));
}

/// The caller's signal for whether to set `default-image` comes from
/// `resolve_or_bootstrap`'s own return, not a second walk of `cwd` run
/// separately: an existing repo answers `false` and a bootstrapped one
/// answers `true`, from the same call that resolved the root.
#[tokio::test]
async fn resolve_or_bootstrap_reports_whether_it_bootstrapped() {
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), STANDARD_SEED);
    let cwd = tmp.path().join("src");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = tmp.path().join("global.toml");

    let (mut prompt, _stderr) = scripted_prompt(b"").await;
    let (root, name, bootstraps) = timeout(
        TEST_TIMEOUT,
        resolve_or_bootstrap(&cwd, Some(&global), None, &mut prompt),
    )
    .await
    .expect("must not hang")
    .expect("an existing repo config must resolve without prompting");
    assert_eq!(root, tmp.path());
    assert_eq!(name, None);
    assert!(!bootstraps, "an existing repo config was not just written");

    let tmp2 = tempfile::tempdir().unwrap();
    let cwd2 = tmp2.path().join("myproj");
    std::fs::create_dir_all(cwd2.join(".git")).unwrap();
    let (mut prompt2, _stderr2) = scripted_prompt(b"\n\n\n\n\n\n").await;
    let (root2, name2, bootstraps2) = timeout(
        TEST_TIMEOUT,
        resolve_or_bootstrap(&cwd2, Some(Path::new("/dev/null")), None, &mut prompt2),
    )
    .await
    .expect("must not hang")
    .expect("a declined-then-accepted bootstrap must still succeed");
    assert_eq!(root2, cwd2);
    assert!(name2.is_some());
    assert!(bootstraps2, "a config just written by this call");
}

/// #195: given a name, the bootstrap writes it as `default-image` instead of
/// asking for one, so its config defaults to the image `image add` goes on to
/// scaffold, and loads beside a global config.
#[tokio::test]
async fn fallback_yes_with_a_name_writes_it_as_default_image() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("myproj");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, GLOBAL).unwrap();

    // Configure-now, repo models (n), repo default-model (inherit the
    // global's), agent name, preamble, workspace x2, then the image-add
    // defaults: base, toolchains, mcp. No line for an image name: had the
    // bootstrap asked for one, the run would have failed on EOF.
    let script = b"\nn\n\n\n\n\n\n\n\n\n";
    add_from(&cwd, &global, Some("coding"), script)
        .await
        .expect("fallback flow must succeed");

    let cfg = Config::load(&cwd, Some(&global)).expect("merged config must load");
    assert_eq!(cfg.default_image.as_deref(), Some("coding"));
    assert_eq!(entries(&cwd.join(".agents/outrig/images")), ["coding"]);
}

/// Fresh-repo image add shares init's preflight: a surviving global agent
/// pinned to the built-in must not prevent scaffolding another image.
#[tokio::test]
async fn bootstrap_accepts_global_agent_pinned_to_builtin_image() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("myproj");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(
        &global,
        format!("{GLOBAL}\n[agents.reviewer]\nimage = \"outrig-default\"\n"),
    )
    .unwrap();

    add_from(&cwd, &global, Some("coding"), b"\nn\n\n\n\n\n\n\n\n\n")
        .await
        .expect("image add should bootstrap alongside the built-in agent");
    let cfg = Config::load_with(
        &cwd,
        Some(&global),
        outrig::config::ConfigValidationOptions::new().with_known_image_names(&["outrig-default"]),
    )
    .unwrap();
    assert_eq!(
        cfg.agents["reviewer"].image.as_deref(),
        Some("outrig-default")
    );
    assert!(cfg.images.contains_key("coding"));
}

/// #1098: a stopped bootstrap leaves a repo config but no image. Resuming
/// via `image add` must select the first successful image just as an
/// uninterrupted bootstrap does.
#[tokio::test]
async fn interrupted_bootstrap_selects_image_on_retry() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("myproj");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, GLOBAL).unwrap();

    // Supply only the repo-config answers, ending at the base-image prompt.
    let err = add_from(&cwd, &global, Some("coding"), b"\nn\n\n\n\n\n\n")
        .await
        .expect_err("image prompts should hit EOF after config was written");
    assert!(format!("{err}").contains("end of file"), "{err}");
    assert!(!read_config(&cwd).contains("default-image"));
    assert!(!coding_dockerfile(&cwd).exists());

    add_from(&cwd, &global, Some("coding"), b"\n\n\n")
        .await
        .expect("retry must succeed");
    let cfg = Config::load_from_str(&read_config(&cwd)).unwrap();
    assert_eq!(cfg.default_image.as_deref(), Some("coding"));
    assert!(cfg.images.contains_key("coding"));
}

/// A Dockerfile collision after the bootstrap config is written must not
/// prevent a later forced retry from selecting the image.
#[tokio::test]
async fn refused_bootstrap_selects_image_on_forced_retry() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("myproj");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    let dockerfile = coding_dockerfile(&cwd);
    std::fs::create_dir_all(dockerfile.parent().unwrap()).unwrap();
    std::fs::write(&dockerfile, "# existing\n").unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, GLOBAL).unwrap();

    let err = add_from(&cwd, &global, Some("coding"), b"\nn\n\n\n\n\n\n")
        .await
        .expect_err("Dockerfile collision must refuse the first attempt");
    assert!(format!("{err}").contains("--force"), "{err}");
    assert!(!read_config(&cwd).contains("default-image"));

    let (mut prompt, _stderr) = scripted_prompt(b"\n\n\n").await;
    run_with(
        &cwd,
        Some(Path::new("/dev/null")),
        Some("coding".into()),
        true,
        &mut prompt,
    )
    .await
    .expect("forced retry must succeed");
    let cfg = Config::load_from_str(&read_config(&cwd)).unwrap();
    assert_eq!(cfg.default_image.as_deref(), Some("coding"));
    assert!(
        !std::fs::read_to_string(dockerfile)
            .unwrap()
            .contains("# existing")
    );
}

/// Existing images and explicit defaults still keep their image selection.
#[tokio::test]
async fn adding_to_configured_repos_does_not_select_a_new_default() {
    if !common::has_enter() {
        return;
    }
    for seed in [STANDARD_SEED, "default-image = \"external\"\n"] {
        let tmp = tempfile::tempdir().unwrap();
        seed_repo(tmp.path(), seed);
        let (mut prompt, _stderr) = scripted_prompt(b"\n\n\n").await;
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("coding".into()),
            false,
            &mut prompt,
        )
        .await
        .unwrap();
        let cfg = Config::load_from_str(&read_config(tmp.path())).unwrap();
        assert_eq!(
            cfg.default_image.as_deref(),
            if seed == STANDARD_SEED {
                None
            } else {
                Some("external")
            }
        );
    }
}

/// #195: a repo that has a config isn't bootstrapped, whatever name `image
/// add` is given, so its `default-image` stays as it was.
#[tokio::test]
async fn a_configured_repo_keeps_its_default_image() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(
        tmp.path(),
        &format!("default-image = \"base\"\n\n{STANDARD_SEED}"),
    );
    let cwd = tmp.path().join("src");
    std::fs::create_dir_all(&cwd).unwrap();
    // Curated sidecars now read the global config even in an initialized repo.
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, "").unwrap();

    // Only the image-add prompts: base, toolchains, mcp.
    add_from(&cwd, &global, Some("coding"), b"\n\n\n")
        .await
        .expect("image add must succeed");

    let text = read_config(tmp.path());
    let cfg = Config::load_from_str(&text).expect("config must parse");
    assert_eq!(cfg.default_image.as_deref(), Some("base"), "{text}");
    assert!(cfg.images.contains_key("coding"), "{text}");
}

/// #408: outside a git repository Enter declines the bootstrap, so a bare
/// Enter in `$HOME` does not make the home directory a read-write workspace.
#[tokio::test]
async fn fallback_default_outside_git_declines() {
    let tmp = tempfile::tempdir().unwrap();
    // A TMPDIR beneath a git repository would make the default yes.
    if tmp.path().ancestors().any(|d| d.join(".git").exists()) {
        eprintln!(
            "skipping: {} is inside a git repository",
            tmp.path().display()
        );
        return;
    }
    let global = Path::new("/dev/null");

    let (mut prompt, _stderr) = scripted_prompt(b"\n").await;
    let err = timeout(
        TEST_TIMEOUT,
        resolve_or_bootstrap(tmp.path(), Some(global), None, &mut prompt),
    )
    .await
    .expect("fallback must not hang")
    .expect_err("the default outside git must decline");

    assert!(
        matches!(err, CliError::Outrig(OutrigError::NoRepoConfig)),
        "expected NoRepoConfig, got: {err:?}"
    );
    assert!(!tmp.path().join(".agents").exists());
}

/// #408: a `.git` above the directory counts, and an explicit `y` bootstraps
/// even where the default is no.
#[tokio::test]
async fn fallback_explicit_yes_outside_git_bootstraps() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("myproj");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = Path::new("/dev/null");

    // `y`, then the same eight defaults as `fallback_yes_bootstraps_repo_config`.
    add_from(&cwd, global, None, b"y\n\n\n\n\n\n\n\n\n\n")
        .await
        .expect("an explicit yes must bootstrap");
    assert!(cwd.join(".agents/outrig/config.toml").is_file());
}

#[tokio::test]
async fn fallback_default_below_a_git_root_bootstraps() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo/sub");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(tmp.path().join("repo/.git")).unwrap();
    let global = Path::new("/dev/null");

    add_from(&cwd, global, None, b"\n\n\n\n\n\n\n\n\n")
        .await
        .expect("the default inside a git repo must bootstrap");
    assert!(cwd.join(".agents/outrig/config.toml").is_file());
}

#[tokio::test]
async fn fallback_no_returns_no_repo_config() {
    let tmp = tempfile::tempdir().unwrap();
    let global = Path::new("/dev/null");

    // Script: configure now? -> n. No further prompts should be consumed.
    let script = b"n\n";
    let (mut prompt, _stderr) = scripted_prompt(script).await;

    let err = timeout(
        TEST_TIMEOUT,
        resolve_or_bootstrap(tmp.path(), Some(global), None, &mut prompt),
    )
    .await
    .expect("fallback must not hang")
    .expect_err("declining the prompt must error");

    assert!(
        matches!(err, CliError::Outrig(OutrigError::NoRepoConfig)),
        "expected NoRepoConfig, got: {err:?}"
    );

    // Nothing was written.
    assert!(!tmp.path().join(".agents").exists());
}

/// Delegates every `PromptSource` call to `inner`, except that `ask_bool`
/// removes `path` first -- standing in for #505's user, who deletes an
/// explicit `--global-config` in the span between the bootstrap's "configure
/// now?" prompt appearing and their answer landing.
struct DeleteOnAskBool<'a, P> {
    inner: P,
    path: &'a Path,
}

impl<P: PromptSource> PromptSource for DeleteOnAskBool<'_, P> {
    async fn ask_string(&mut self, field: &Field, default: &str) -> Result<String> {
        self.inner.ask_string(field, default).await
    }

    async fn ask_bool(&mut self, field: &Field, default: bool) -> Result<bool> {
        std::fs::remove_file(self.path).expect("the global config must exist to remove");
        self.inner.ask_bool(field, default).await
    }

    async fn ask_select(&mut self, field: &Field, default_idx: usize) -> Result<usize> {
        self.inner.ask_select(field, default_idx).await
    }

    async fn ask_multiselect(
        &mut self,
        field: &Field,
        default_indices: &[usize],
    ) -> Result<Vec<usize>> {
        self.inner.ask_multiselect(field, default_indices).await
    }
}

/// #505: an explicit `--global-config` that exists when the bootstrap's
/// "configure now?" prompt fires, but is gone by the time the user answers
/// it, must be refused the same way a `--global-config` missing from the
/// start is -- not read as an empty config, which would let the wizard write
/// a repo config whose agent has no model without ever saying why.
#[tokio::test]
async fn the_bootstrap_refuses_a_global_config_removed_while_the_prompt_is_up() {
    let tmp = tempfile::tempdir().unwrap();
    let global = tmp.path().join("config.toml");
    std::fs::write(&global, GLOBAL).unwrap();

    // `y` to the only prompt this path reaches before the removed file
    // would otherwise be read.
    let (inner, _stderr) = scripted_prompt(b"y\n").await;
    let mut prompt = DeleteOnAskBool {
        inner,
        path: &global,
    };
    let err = timeout(
        TEST_TIMEOUT,
        resolve_or_bootstrap(tmp.path(), Some(&global), None, &mut prompt),
    )
    .await
    .expect("the bootstrap must not hang")
    .expect_err("a --global-config removed during the prompt must be refused");

    assert_eq!(
        err.to_string(),
        format!(
            "configuration: --global-config {} does not exist",
            global.display()
        ),
    );
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

/// #342: the bootstrap is where `image add` reads the global config, so a
/// `--global-config` that does not exist is refused there -- before the
/// first prompt, and before anything is written.
#[tokio::test]
async fn the_bootstrap_refuses_a_missing_global_config_before_asking() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("confg.toml");

    // No script: a prompt would fail on EOF instead.
    let (mut prompt, _stderr) = scripted_prompt(b"").await;

    let err = timeout(
        TEST_TIMEOUT,
        resolve_or_bootstrap(tmp.path(), Some(&missing), None, &mut prompt),
    )
    .await
    .expect("the bootstrap must not hang")
    .expect_err("a missing --global-config must be refused");

    assert_eq!(
        err.to_string(),
        format!(
            "configuration: --global-config {} does not exist",
            missing.display()
        ),
    );
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

#[tokio::test]
async fn force_preserves_unrelated_blocks_and_comments() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let initial = "# top-level comment\n\
                   default-image = \"coding\"\n\
                   \n\
                   [images.coding]\n\
                   # inline comment for coding\n\
                   dockerfile = \"old/Dockerfile\"\n\
                   context    = \"old\"\n\
                   \n\
                   [images.coding.mcp]\n\
                   \n\
                   [images.planning]\n\
                   dockerfile = \".agents/outrig/images/planning/Dockerfile\"\n\
                   context    = \".agents/outrig/images/planning\"\n\
                   \n\
                   [images.planning.mcp]\n";
    seed_repo(tmp.path(), initial);

    let script = b"\n\n\n";
    let (mut prompt, _stderr) = scripted_prompt(script).await;

    timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("coding".to_string()),
            true,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect("run_with --force must succeed");

    let cfg_text = std::fs::read_to_string(tmp.path().join(".agents/outrig/config.toml")).unwrap();

    assert!(
        cfg_text.contains("# top-level comment"),
        "top-level comment lost:\n{cfg_text}",
    );
    assert!(
        cfg_text.contains("default-image = \"coding\""),
        "default-image key lost:\n{cfg_text}",
    );
    assert!(
        cfg_text.contains("[images.planning]"),
        "unrelated [images.planning] block lost:\n{cfg_text}",
    );
    // The replaced block updated to the new dockerfile path.
    assert!(
        cfg_text.contains("dockerfile = \".agents/outrig/images/coding/Dockerfile\""),
        "replaced [images.coding] missing new dockerfile path:\n{cfg_text}",
    );
}

/// #186: a config spelling `images` as an inline table, which the loader
/// accepts, is read by the duplicate check and extended by the writer
/// alike. The two disagreed, and the writer panicked with the Dockerfile
/// already written.
#[tokio::test]
async fn an_inline_images_is_checked_and_extended() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), INLINE_SEED);

    let (mut prompt, _stderr) = scripted_prompt(b"").await;
    let err = timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("base".to_string()),
            false,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect_err("run_with must refuse an entry the inline table has");
    let msg = format!("{err}");
    assert!(
        msg.contains("[images.base] already exists") && msg.contains("--force"),
        "unexpected error: {msg}",
    );

    let (mut prompt, _stderr) = scripted_prompt(b"\n\n\n").await;
    timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("coding".to_string()),
            false,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect("run_with must succeed");

    assert!(coding_dockerfile(tmp.path()).is_file(), "no Dockerfile");
    let text = read_config(tmp.path());
    let mut cfg = Config::load_from_str(&text).expect("config must parse");
    cfg.validate(None).expect("config must validate");
    let coding = cfg.images.remove("coding").expect("coding is added");
    assert!(coding.mcp().contains_key("fs"), "{text}");
    cfg.images
        .remove("mcp-filesystem")
        .expect("sidecar pull config");
    assert_eq!(
        cfg.images,
        Config::load_from_str(INLINE_SEED).unwrap().images,
        "the seed's entries changed:\n{text}",
    );
}

/// An `images` that is not a table is refused before the first prompt, even
/// with `--force`, and nothing is written. These shapes reached the same
/// panic as an inline table, after the Dockerfile was on disk.
#[tokio::test]
async fn an_images_that_is_not_a_table_is_refused_before_any_prompt() {
    for (seed, found) in [
        ("images = \"legacy\"\n", "string"),
        ("images = 3\n", "integer"),
        ("images = []\n", "array"),
        ("[[images]]\nimage-name = \"debian\"\n", "array of tables"),
    ] {
        assert!(
            Config::load_from_str(seed).is_err(),
            "the loader must reject {seed:?} too"
        );
        let tmp = tempfile::tempdir().unwrap();
        seed_repo(tmp.path(), seed);
        // No name and no input: had the name prompt come first, it would
        // have failed on EOF instead.
        let (mut prompt, _stderr) = scripted_prompt(b"").await;

        let err = timeout(
            TEST_TIMEOUT,
            run_with(
                tmp.path(),
                Some(Path::new("/dev/null")),
                None,
                true,
                &mut prompt,
            ),
        )
        .await
        .expect("run_with must not hang")
        .expect_err("an images that is not a table must be refused");

        let msg = format!("{err}");
        assert!(
            msg.contains("`images`") && msg.ends_with(&format!("; got {found}")),
            "{seed:?}: unexpected error: {msg}"
        );
        assert!(
            !tmp.path().join(".agents/outrig/images").exists(),
            "{seed:?}: wrote under images/"
        );
        assert_eq!(read_config(tmp.path()), seed);
    }
}

/// Replace the config during the first image-add prompt, after it was read.
struct DirectoryOnSelect<'a, P> {
    inner: P,
    path: &'a Path,
}

impl<P: PromptSource> PromptSource for DirectoryOnSelect<'_, P> {
    async fn ask_string(&mut self, field: &Field, default: &str) -> Result<String> {
        self.inner.ask_string(field, default).await
    }

    async fn ask_bool(&mut self, field: &Field, default: bool) -> Result<bool> {
        self.inner.ask_bool(field, default).await
    }

    async fn ask_select(&mut self, field: &Field, default_idx: usize) -> Result<usize> {
        std::fs::remove_file(self.path).unwrap();
        std::fs::create_dir(self.path).unwrap();
        self.inner.ask_select(field, default_idx).await
    }

    async fn ask_multiselect(
        &mut self,
        field: &Field,
        default_indices: &[usize],
    ) -> Result<Vec<usize>> {
        self.inner.ask_multiselect(field, default_indices).await
    }
}

/// #1097: a config replaced by a directory during the prompts must be
/// refused at staging, before publishing either the new or forced Dockerfile.
#[tokio::test]
async fn a_config_replaced_by_a_directory_leaves_dockerfile_untouched() {
    if !common::has_enter() {
        return;
    }
    for force in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        seed_repo(tmp.path(), STANDARD_SEED);
        let cfg = tmp.path().join(".agents/outrig/config.toml");
        let dockerfile = coding_dockerfile(tmp.path());
        if force {
            std::fs::create_dir_all(dockerfile.parent().unwrap()).unwrap();
            std::fs::write(&dockerfile, "# mine\n").unwrap();
        }
        let (inner, _stderr) = scripted_prompt(b"\n\nfs,git\n").await;
        let mut prompt = DirectoryOnSelect { inner, path: &cfg };
        let err = timeout(
            TEST_TIMEOUT,
            run_with(
                tmp.path(),
                Some(Path::new("/dev/null")),
                Some("coding".to_string()),
                force,
                &mut prompt,
            ),
        )
        .await
        .expect("run_with must not hang")
        .expect_err("a directory cannot be replaced by config.toml");
        let msg = err.to_string();
        assert!(
            msg.contains(&cfg.display().to_string()) && msg.contains("directory"),
            "{msg}"
        );
        if force {
            assert_eq!(std::fs::read_to_string(&dockerfile).unwrap(), "# mine\n");
        } else {
            assert!(!dockerfile.exists());
        }
        assert!(
            !tmp.path()
                .join(".agents/outrig/images/mcp-git/Dockerfile")
                .exists()
        );
        std::fs::remove_dir(&cfg).unwrap();
        std::fs::write(&cfg, STANDARD_SEED).unwrap();
        if !force {
            let (mut retry, _stderr) = scripted_prompt(b"\n\nfs,git\n").await;
            timeout(
                TEST_TIMEOUT,
                run_with(
                    tmp.path(),
                    Some(Path::new("/dev/null")),
                    Some("coding".to_string()),
                    false,
                    &mut retry,
                ),
            )
            .await
            .expect("retry must not hang")
            .expect("retry without --force must succeed");
            assert!(dockerfile.is_file());
        }
    }
}

/// Runs `image add coding` with `.agents/outrig` read-only, so the config
/// can't be written while the Dockerfile's directory, made up front, can.
/// `None` when this user isn't held to the mode bits, as root isn't: the
/// run would succeed and prove nothing.
async fn add_with_unwritable_config(
    root: &Path,
    force: bool,
) -> Option<outrig_cli::error::Result<()>> {
    use std::os::unix::fs::PermissionsExt as _;

    let agents = root.join(".agents/outrig");
    std::fs::create_dir_all(agents.join("images/coding")).unwrap();
    let writable = std::fs::metadata(&agents).unwrap().permissions();
    std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o555)).unwrap();

    let result = if tempfile::NamedTempFile::new_in(&agents).is_err() {
        let (mut prompt, _stderr) = scripted_prompt(b"\n\nnone\n").await;
        Some(
            timeout(
                TEST_TIMEOUT,
                run_with(
                    root,
                    Some(Path::new("/dev/null")),
                    Some("coding".to_string()),
                    force,
                    &mut prompt,
                ),
            )
            .await,
        )
    } else {
        eprintln!("skipping: permissions not enforced for this user");
        None
    };
    // Before anything can panic: the tempdir can't be removed while read-only.
    std::fs::set_permissions(&agents, writable).unwrap();
    result.map(|r| r.expect("run_with must not hang"))
}

/// A Dockerfile written without its config block would refuse the retry,
/// so a config that can't be written keeps the Dockerfile from being
/// written too.
#[tokio::test]
async fn a_config_that_cannot_be_written_leaves_no_dockerfile() {
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), STANDARD_SEED);
    let Some(result) = add_with_unwritable_config(tmp.path(), false).await else {
        return;
    };

    result.expect_err("an unwritable config must fail the run");
    assert!(
        !coding_dockerfile(tmp.path()).exists(),
        "the Dockerfile was written without its config block"
    );
    assert_eq!(read_config(tmp.path()), STANDARD_SEED);
}

/// Under `--force`, a config that can't be written leaves the Dockerfile it
/// would have replaced as it was.
#[tokio::test]
async fn a_config_that_cannot_be_written_leaves_a_forced_dockerfile_alone() {
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), STANDARD_SEED);
    let dockerfile_path = coding_dockerfile(tmp.path());
    std::fs::create_dir_all(dockerfile_path.parent().unwrap()).unwrap();
    std::fs::write(&dockerfile_path, "# mine\n").unwrap();
    let Some(result) = add_with_unwritable_config(tmp.path(), true).await else {
        return;
    };

    result.expect_err("an unwritable config must fail the run");
    assert_eq!(
        std::fs::read_to_string(&dockerfile_path).unwrap(),
        "# mine\n"
    );
    assert_eq!(read_config(tmp.path()), STANDARD_SEED);
}

/// #184: names `image add` can't build, passed as an argument. Each is
/// refused before any prompt, `--force` or not, and nothing is written: not
/// under `images/`, and not wherever a path-shaped name points.
#[tokio::test]
async fn a_name_it_cannot_build_is_refused_before_any_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    seed_repo(&root, STANDARD_SEED);
    let outside = tmp.path().join("outside");
    let outside = outside.to_str().unwrap();

    for name in [
        "RustDev",
        "",
        ".",
        "..",
        "../../../escape",
        "a/b",
        "a..b",
        outside,
    ] {
        for force in [false, true] {
            // No input: had a prompt come first, it would have failed on EOF
            // instead.
            let (mut prompt, _stderr) = scripted_prompt(b"").await;
            let err = timeout(
                TEST_TIMEOUT,
                run_with(
                    &root,
                    Some(Path::new("/dev/null")),
                    Some(name.to_string()),
                    force,
                    &mut prompt,
                ),
            )
            .await
            .expect("run_with must not hang")
            .expect_err("a name it can't build must be refused");

            let msg = format!("{err}");
            assert!(
                msg.contains(&format!("image {name:?}: a build image's name")),
                "{name:?}: unexpected error: {msg}"
            );
            assert_eq!(read_config(&root), STANDARD_SEED, "{name:?}");
        }
    }
    // `..` and `../../../escape` point above `images/`, and `outside` beside
    // the repo.
    assert_eq!(entries(tmp.path()), ["repo"]);
    assert_eq!(entries(&root), [".agents"]);
    assert_eq!(entries(&root.join(".agents/outrig")), ["config.toml"]);
}

/// #184: a name typed at the prompt that `image add` can't build is asked
/// for again, rather than ending the run.
#[tokio::test]
async fn a_prompted_name_it_cannot_build_is_asked_again() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "");

    // Name (refused), name, then base, toolchains, mcp -- all defaults.
    let (mut prompt, _stderr) = scripted_prompt(b"RustDev\nrust-dev\n\n\n\n").await;
    timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            None,
            false,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect("run_with must succeed");

    let images = tmp.path().join(".agents/outrig/images");
    assert_eq!(entries(&images), ["rust-dev"]);
    assert!(images.join("rust-dev/Dockerfile").is_file());
    let text = read_config(tmp.path());
    let cfg = Config::load_from_str(&text).expect("config must parse");
    cfg.validate(Some(tmp.path()))
        .expect("config must validate");
    assert!(cfg.images.contains_key("rust-dev"), "{text}");
}

/// #184: the guard is no tighter than the config's own rule. A `.` is
/// allowed, and the key holding one is quoted.
#[tokio::test]
async fn a_dotted_name_is_written_quoted_and_loads() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), STANDARD_SEED);
    let (mut prompt, _stderr) = scripted_prompt(b"\n\n\n").await;
    timeout(
        TEST_TIMEOUT,
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some("rust.dev".to_string()),
            false,
            &mut prompt,
        ),
    )
    .await
    .expect("run_with must not hang")
    .expect("run_with must succeed");

    assert!(
        tmp.path()
            .join(".agents/outrig/images/rust.dev/Dockerfile")
            .is_file()
    );
    let text = read_config(tmp.path());
    assert!(text.contains("[images.\"rust.dev\"]"), "{text}");
    let cfg = Config::load_from_str(&text).expect("config must parse");
    cfg.validate(Some(tmp.path()))
        .expect("config must validate");
    assert!(cfg.images.contains_key("rust.dev"), "{text}");
}

/// #184: the bootstrap asks for the name through the same prompt, so the
/// `default-image` it writes is a name the image can take.
#[tokio::test]
async fn the_bootstraps_name_prompt_asks_again() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("myproj");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    let global = Path::new("/dev/null");

    // Configure-now, agent name, preamble, image name (refused), image
    // name, workspace x2, then the image-add defaults: base, toolchains, mcp.
    let script = b"\n\n\nRustDev\nrust-dev\n\n\n\n\n\n";
    add_from(&cwd, global, None, script)
        .await
        .expect("fallback flow must succeed");

    let cfg = Config::load_from_str(&read_config(&cwd)).expect("repo config must parse");
    assert_eq!(cfg.default_image.as_deref(), Some("rust-dev"));
    assert!(cfg.images.contains_key("rust-dev"));
    assert!(
        cwd.join(".agents/outrig/images/rust-dev/Dockerfile")
            .is_file()
    );
}

/// #184: the binary checks a name it was given ahead of the bootstrap a
/// fresh repo runs first, so it neither asks nor writes anything.
#[test]
fn the_binary_refuses_a_name_before_bootstrapping() {
    let tmp = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_outrig"))
        .arg("--global-config")
        .arg(tmp.path().join("global.toml"))
        .args(["image", "add", "RustDev"])
        .current_dir(tmp.path())
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn outrig image add");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "image \"RustDev\": a build image's name becomes its repository, which can't hold 'R'"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("Configure outrig"), "{stderr}");
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

/// The image-add bootstrap shares init's create-only repo-config contract.
#[tokio::test]
async fn bootstrap_keeps_a_repo_config_created_during_prompts() {
    use outrig_cli::init::prompt::TerminalPrompt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, duplex};

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir(&cwd).unwrap();
    let global = tmp.path().join("global.toml");
    std::fs::write(&global, GLOBAL).unwrap();
    let target = cwd.join(".agents/outrig/config.toml");
    let (mut stdin_w, stdin_r) = duplex(4096);
    let (stderr_w, mut stderr_r) = duplex(4096);
    let mut prompt = TerminalPrompt::new(BufReader::new(stdin_r), stderr_w);
    let competing_writer = async {
        stderr_r.read_u8().await.unwrap();
        seed_repo(&cwd, "# created during bootstrap prompts\n");
        // Configure now, then the repo phase's 12 default answers (including max-tokens).
        stdin_w
            .write_all(b"y\n\n\n\n\n\n\n\n\n\n\n\n\n")
            .await
            .unwrap();
    };
    let (result, ()) = timeout(TEST_TIMEOUT, async {
        tokio::join!(
            resolve_or_bootstrap(&cwd, Some(&global), None, &mut prompt),
            competing_writer
        )
    })
    .await
    .expect("bootstrap must not hang");
    let err = result.expect_err("bootstrap must not replace the competing repo config");
    let msg = err.to_string();
    assert!(msg.contains(&target.display().to_string()), "{msg}");
    assert!(msg.contains("already exists"), "{msg}");
    assert!(!msg.contains("--force"), "{msg}");
    assert_eq!(read_config(&cwd), "# created during bootstrap prompts\n");
    assert_eq!(entries(target.parent().unwrap()), ["config.toml"]);
}

/// #1086: the pre-prompt absence check is not a reservation. Publication
/// must keep a Dockerfile another writer creates while we ask for answers.
#[tokio::test]
async fn dockerfile_created_during_prompts_is_only_replaced_with_force() {
    if !common::has_enter() {
        return;
    }
    use outrig_cli::init::prompt::TerminalPrompt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, duplex};

    for force in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        seed_repo(tmp.path(), STANDARD_SEED);
        let target = coding_dockerfile(tmp.path());
        let (mut stdin_w, stdin_r) = duplex(4096);
        let (stderr_w, mut stderr_r) = duplex(4096);
        let mut prompt = TerminalPrompt::new(BufReader::new(stdin_r), stderr_w);
        let competing_writer = async {
            // The first prompt is emitted only after the conflict probe.
            stderr_r.read_u8().await.unwrap();
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, "# created during prompts\n").unwrap();
            stdin_w.write_all(b"\n\n\n").await.unwrap();
        };
        let (result, ()) = timeout(TEST_TIMEOUT, async {
            tokio::join!(
                run_with(
                    tmp.path(),
                    Some(Path::new("/dev/null")),
                    Some("coding".to_string()),
                    force,
                    &mut prompt
                ),
                competing_writer
            )
        })
        .await
        .expect("image add must not hang");

        if force {
            result.expect("--force must replace the competing Dockerfile");
            assert!(
                std::fs::read_to_string(&target)
                    .unwrap()
                    .starts_with("FROM ")
            );
            assert!(read_config(tmp.path()).contains("[images.coding]"));
        } else {
            let msg = result
                .expect_err("must preserve the competing Dockerfile")
                .to_string();
            assert!(msg.contains(&target.display().to_string()), "{msg}");
            assert!(
                msg.contains("already exists") && msg.contains("--force"),
                "{msg}"
            );
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "# created during prompts\n"
            );
            assert_eq!(read_config(tmp.path()), STANDARD_SEED);
        }
        assert_eq!(entries(target.parent().unwrap()), ["Dockerfile"]);
        assert_eq!(
            entries(&tmp.path().join(".agents/outrig")),
            ["config.toml", "images"]
        );
    }
}

/// #1087: neither --force nor a new image name permits publishing an old
/// config over edits made while the wizard is asking for answers.
#[tokio::test]
async fn config_changed_during_prompts_keeps_both_files() {
    if !common::has_enter() {
        return;
    }
    use outrig_cli::init::prompt::TerminalPrompt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, duplex};

    for force in [false, true] {
        for edit in [
            Some("# concurrent edit\n"),
            Some("[images.coding]\nimage-name = \"alpine\"\n"),
            None,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            seed_repo(tmp.path(), STANDARD_SEED);
            let target = coding_dockerfile(tmp.path());
            if force {
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::write(&target, "# existing Dockerfile\n").unwrap();
            }
            let config = tmp.path().join(".agents/outrig/config.toml");
            let (mut stdin_w, stdin_r) = duplex(4096);
            let (stderr_w, mut stderr_r) = duplex(4096);
            let mut prompt = TerminalPrompt::new(BufReader::new(stdin_r), stderr_w);
            let competing_writer = async {
                stderr_r.read_u8().await.unwrap();
                match edit {
                    Some(text) => std::fs::write(&config, text).unwrap(),
                    None => std::fs::remove_file(&config).unwrap(),
                }
                stdin_w.write_all(b"\n\n\n").await.unwrap();
            };
            let (result, ()) = timeout(TEST_TIMEOUT, async {
                tokio::join!(
                    run_with(
                        tmp.path(),
                        Some(Path::new("/dev/null")),
                        Some("coding".to_string()),
                        force,
                        &mut prompt
                    ),
                    competing_writer
                )
            })
            .await
            .expect("image add must not hang");

            let msg = result
                .expect_err("must not publish over a changed config")
                .to_string();
            assert!(msg.contains(&config.display().to_string()), "{msg}");
            assert!(msg.contains("changed") && msg.contains("retry"), "{msg}");
            assert!(!msg.contains("--force"), "{msg}");
            assert_eq!(std::fs::read_to_string(&config).ok().as_deref(), edit);
            if force {
                assert_eq!(
                    std::fs::read_to_string(&target).unwrap(),
                    "# existing Dockerfile\n"
                );
                assert_eq!(entries(target.parent().unwrap()), ["Dockerfile"]);
            } else {
                assert!(!target.exists());
                assert!(entries(target.parent().unwrap()).is_empty());
            }
            let expected = if edit.is_some() {
                vec!["config.toml", "images"]
            } else {
                vec!["images"]
            };
            assert_eq!(entries(config.parent().unwrap()), expected);
        }
    }
}

/// Both curated servers live outside the primary; all generated image references
/// resolve through real pull/build configs, and another primary reuses them.
#[tokio::test]
async fn curated_sidecars_are_written_and_reused_without_primary_installs() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "# keep me\n");
    for (name, force) in [("coding", false), ("planning", false), ("coding", true)] {
        let (mut prompt, _stderr) = scripted_prompt(b"\nrust\nfs,git\n").await;
        run_with(
            tmp.path(),
            Some(Path::new("/dev/null")),
            Some(name.into()),
            force,
            &mut prompt,
        )
        .await
        .unwrap();
        let dockerfile = std::fs::read_to_string(
            tmp.path()
                .join(format!(".agents/outrig/images/{name}/Dockerfile")),
        )
        .unwrap();
        for unwanted in ["npm", "python3-pip", "mcp-server", "# MCP servers"] {
            assert!(!dockerfile.contains(unwanted), "{dockerfile}");
        }
        let text = read_config(tmp.path());
        assert!(text.contains("# keep me\n"));
        let cfg = Config::load_from_str(&text).unwrap();
        cfg.validate(None).unwrap();
        let doc: toml::Value = toml::from_str(&text).unwrap();
        for server in outrig_cli::image_setup::render::McpServer::ALL {
            let entry = &doc["images"][name]["mcp"][server.as_str()];
            assert_eq!(entry["image"].as_str(), Some(server.image_name()));
            assert_eq!(entry["view"].as_str(), Some("primary"));
            assert!(entry.get("command").is_none());
            let args: Vec<_> = entry["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(args, server.args());
            for (key, value) in server.image_config() {
                assert_eq!(
                    doc["images"][server.image_name()][key].as_str(),
                    Some(value.as_str())
                );
            }
        }
        assert_eq!(text.matches("[images.mcp-filesystem]").count(), 1);
        assert_eq!(text.matches("[images.mcp-git]").count(), 1);
    }
    let wrapper = tmp.path().join(".agents/outrig/images/mcp-git/Dockerfile");
    assert_eq!(
        std::fs::read_to_string(wrapper).unwrap(),
        outrig_cli::image_setup::render::McpServer::Git
            .dockerfile()
            .unwrap()
    );
}

#[tokio::test]
async fn conflicting_shared_sidecar_configs_are_not_overwritten_even_with_force() {
    if !common::has_enter() {
        return;
    }
    for seed in [
        "[images.mcp-filesystem]\nimage-name = \"my-fs:custom\"\n",
        "images = { mcp-git = { image-name = \"my-git:custom\" } }\n",
    ] {
        for force in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            seed_repo(tmp.path(), seed);
            let (mut prompt, _stderr) = scripted_prompt(b"\n\nfs,git\n").await;
            let err = run_with(
                tmp.path(),
                Some(Path::new("/dev/null")),
                Some("coding".into()),
                force,
                &mut prompt,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("different sidecar recipe"),
                "{err}"
            );
            assert_eq!(read_config(tmp.path()), seed);
            assert!(!coding_dockerfile(tmp.path()).exists());
            assert!(
                !tmp.path()
                    .join(".agents/outrig/images/mcp-git/Dockerfile")
                    .exists()
            );
        }
    }
}

#[tokio::test]
async fn a_custom_git_wrapper_is_not_overwritten_even_with_force() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), STANDARD_SEED);
    let wrapper = tmp.path().join(".agents/outrig/images/mcp-git/Dockerfile");
    std::fs::create_dir_all(wrapper.parent().unwrap()).unwrap();
    std::fs::write(&wrapper, "# mine\n").unwrap();
    let (mut prompt, _stderr) = scripted_prompt(b"\n\ngit\n").await;
    let err = run_with(
        tmp.path(),
        Some(Path::new("/dev/null")),
        Some("coding".into()),
        true,
        &mut prompt,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("different contents"), "{err}");
    assert_eq!(read_config(tmp.path()), STANDARD_SEED);
    assert_eq!(std::fs::read_to_string(wrapper).unwrap(), "# mine\n");
    assert!(!coding_dockerfile(tmp.path()).exists());
}

/// Curated image names belong to shared sidecars even when the new primary
/// selects no servers, or selects only the other server.
#[tokio::test]
async fn curated_sidecar_names_are_always_reserved_for_primaries() {
    for name in ["mcp-filesystem", "mcp-git"] {
        for force in [false, true] {
            for script in ["\n\nnone\n", "\n\nfs\n", "\n\ngit\n", "\n\nfs,git\n"] {
                let tmp = tempfile::tempdir().unwrap();
                seed_repo(tmp.path(), "");
                let (mut prompt, _stderr) = scripted_prompt(script.as_bytes()).await;
                let err = run_with(
                    tmp.path(),
                    Some(Path::new("/dev/null")),
                    Some(name.into()),
                    force,
                    &mut prompt,
                )
                .await
                .expect_err("shared sidecar names cannot name a primary");
                assert!(
                    err.to_string().contains("reserved"),
                    "{name}, {force}, {script:?}: {err}"
                );
                assert_eq!(read_config(tmp.path()), "");
                assert!(!tmp.path().join(".agents/outrig/images").exists());
            }
        }
    }
}

/// Reproduce the destructive sequence: generate both sidecars for coding,
/// then try to force either shared image into a primary without selecting it.
#[tokio::test]
async fn force_cannot_replace_an_unselected_shared_sidecar() {
    if !common::has_enter() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    seed_repo(tmp.path(), "");
    let (mut prompt, _stderr) = scripted_prompt(b"\n\nfs,git\n").await;
    run_with(
        tmp.path(),
        Some(Path::new("/dev/null")),
        Some("coding".into()),
        false,
        &mut prompt,
    )
    .await
    .unwrap();
    let original_config = read_config(tmp.path());
    let original_primary = std::fs::read(coding_dockerfile(tmp.path())).unwrap();
    let wrapper = tmp.path().join(".agents/outrig/images/mcp-git/Dockerfile");
    let original_wrapper = std::fs::read(&wrapper).unwrap();
    for (name, other) in [("mcp-filesystem", "git"), ("mcp-git", "fs")] {
        for selected in ["none", other] {
            let script = format!("\n\n{selected}\n");
            let (mut prompt, _stderr) = scripted_prompt(script.as_bytes()).await;
            let err = run_with(
                tmp.path(),
                Some(Path::new("/dev/null")),
                Some(name.into()),
                true,
                &mut prompt,
            )
            .await
            .expect_err("--force must not replace a shared sidecar");
            assert!(err.to_string().contains("reserved"), "{err}");
            assert_eq!(read_config(tmp.path()), original_config);
            assert_eq!(
                std::fs::read(coding_dockerfile(tmp.path())).unwrap(),
                original_primary
            );
            assert_eq!(std::fs::read(&wrapper).unwrap(), original_wrapper);
            assert!(
                !tmp.path()
                    .join(".agents/outrig/images/mcp-filesystem")
                    .exists()
            );
        }
    }
}
