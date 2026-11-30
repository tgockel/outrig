//! Integration tests for `outrig config init`.
//!
//! Drive `config::init::run_with` through scripted stdin (via `tokio::io::duplex`)
//! against a tempdir-rooted target path. Each test verifies the resulting file
//! parses + validates with the 0001-05 loader.

mod common;

use std::path::Path;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::time::timeout;

use outrig::config::Config;
use outrig_cli::config_init::run_with;

use common::{StubHfTreeFetcher, scripted_prompt};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn writes_minimal_openai_config() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // 11 prompts, all defaults: style=openai, name=openai, base-url, env-var,
    // no extra provider, define a model, model name + identifier + provider,
    // no extra models, use as default-model.
    let script = b"\n\n\n\n\n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    let text = std::fs::read_to_string(&target).unwrap();
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();

    assert!(
        text.contains("default-model = \"fast\""),
        "missing default-model:\n{text}"
    );
    assert!(
        text.contains("[providers.openai]"),
        "missing providers.openai:\n{text}"
    );
    assert!(
        text.contains("api-key = \"${OPENAI_API_KEY}\""),
        "missing api-key:\n{text}"
    );
    assert!(
        text.contains("base-url = \"https://api.openai.com/v1\""),
        "missing base-url:\n{text}"
    );
    assert!(
        text.contains("[models.fast]"),
        "missing models.fast:\n{text}"
    );
    assert!(
        !text.contains("[workspace]"),
        "global config should not emit [workspace]:\n{text}"
    );
}

/// The Anthropic style walks the same provider prompts as openai with its own
/// defaults, and adds the `max-tokens` its API requires. Accepting every
/// default has to yield a config that works on the first turn -- that is the
/// whole reason the ceiling is prompted for here.
#[tokio::test]
async fn writes_anthropic_config_with_max_tokens() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // style=anthropic, name=claude, then defaults: base-url, env-var, no
    // extra provider, define a model, name=sonnet, provider (default), then
    // identifier + max-tokens defaults, no extra models, use as default-model.
    let script = b"anthropic\nclaude\n\n\n\n\nsonnet\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    let text = std::fs::read_to_string(&target).unwrap();
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();

    for expected in [
        "[providers.claude]",
        "style = \"anthropic\"",
        // The bare endpoint: rig appends `/v1/messages` itself.
        "base-url = \"https://api.anthropic.com\"",
        "api-key = \"${ANTHROPIC_API_KEY}\"",
        "[models.sonnet]",
        "identifier = \"claude-sonnet-4-6\"",
        "max-tokens = 64000",
        "default-model = \"sonnet\"",
    ] {
        assert!(text.contains(expected), "missing {expected}:\n{text}");
    }
}

#[tokio::test]
async fn refuses_to_clobber_without_force() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    std::fs::write(&target, "# pre-existing\n").unwrap();

    // No prompts should be consumed; an empty script is fine.
    let (mut prompt, _stderr_r) = scripted_prompt(b"").await;
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    let err = timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect_err("run_with must error when target exists and force=false");

    let msg = format!("{err}");
    assert!(
        msg.contains("already exists") && msg.contains("--force"),
        "unexpected error: {msg}"
    );
    // File untouched.
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "# pre-existing\n"
    );
}

/// Wait for the first prompt before publishing a competing config. This puts
/// the creation after the early existence check without timing-dependent sleeps.
async fn config_created_during_prompts(force: bool) {
    use outrig_cli::init::prompt::TerminalPrompt;
    use tokio::io::{AsyncWriteExt, BufReader, duplex};

    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let (mut stdin_w, stdin_r) = duplex(4096);
    let (stderr_w, mut stderr_r) = duplex(4096);
    let mut prompt = TerminalPrompt::new(BufReader::new(stdin_r), stderr_w);
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    let competing_writer = async {
        stderr_r.read_exact(&mut [0u8; 1]).await.unwrap();
        std::fs::write(&target, "# created during prompts\n").unwrap();
        stdin_w.write_all(b"\n\n\n\n\n\n\n\n\n\n\n").await.unwrap();
    };
    let (result, ()) = timeout(TEST_TIMEOUT, async {
        tokio::join!(
            run_with(force, &target, &mut prompt, &mut hf),
            competing_writer
        )
    })
    .await
    .expect("run_with must not hang");

    let text = std::fs::read_to_string(&target).unwrap();
    if force {
        result.expect("force must allow replacing the competing config");
        Config::load_from_str(&text)
            .unwrap()
            .validate(None)
            .unwrap();
        assert!(!text.contains("# created during prompts"));
    } else {
        let err = result.expect_err("must not replace the competing config");
        assert!(
            err.to_string().contains(&format!(
                "{} already exists; pass --force to overwrite.",
                target.display()
            )),
            "unexpected error: {err}"
        );
        assert_eq!(text, "# created during prompts\n");
    }
    assert_eq!(
        std::fs::read_dir(tmp.path())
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

#[tokio::test]
async fn refuses_config_created_during_prompts_without_force() {
    config_created_during_prompts(false).await;
}

#[tokio::test]
async fn force_overwrites_config_created_during_prompts() {
    config_created_during_prompts(true).await;
}

#[tokio::test]
async fn force_overwrites_existing_file() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    std::fs::write(&target, "# stale\n").unwrap();

    let script = b"\n\n\n\n\n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    timeout(TEST_TIMEOUT, run_with(true, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed with force=true");

    let text = std::fs::read_to_string(&target).unwrap();
    assert!(!text.contains("# stale"), "stale content remained:\n{text}");
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();
}

#[tokio::test]
async fn writes_mistralrs_config_with_model_id() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // Provider: pick mistralrs style by value, name "local". Mistralrs
    // provider has no follow-up prompts.
    // Add another provider? n.
    // Define a model now? (Y default).
    // Model name "phi" -> provider "local" -> auto-download (Y default) ->
    // model-id -> revision blank -> (HF stub returns one file -> auto-pick,
    // no prompt consumed) -> context-length blank.
    // Add another model? n.
    // Use as default-model? (Y default).
    let script =
        b"mistralrs\nlocal\nn\n\nphi\nlocal\n\nmicrosoft/Phi-3-mini-4k-instruct-gguf\n\n\nn\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::with_files(["Phi-3-mini-4k-instruct-q4.gguf"]);

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    let text = std::fs::read_to_string(&target).unwrap();
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();

    assert!(
        text.contains("default-model = \"phi\""),
        "missing default-model:\n{text}"
    );
    assert!(
        text.contains("[providers.local]"),
        "missing providers.local:\n{text}"
    );
    assert!(
        text.contains("style = \"mistralrs\""),
        "missing style:\n{text}"
    );
    // Weight fields land under [models.<name>], not under the provider.
    assert!(text.contains("[models.phi]"), "missing models.phi:\n{text}");
    assert!(
        text.contains("model-id = \"microsoft/Phi-3-mini-4k-instruct-gguf\""),
        "missing model-id:\n{text}"
    );
    // model-file always serializes as an array (single-shard configs
    // are length-1; the deserializer accepts either form, but the
    // writer canonicalizes).
    assert!(
        text.contains("model-file = [\"Phi-3-mini-4k-instruct-q4.gguf\"]"),
        "missing auto-picked model-file:\n{text}"
    );
    // mistralrs models don't carry `identifier`.
    assert!(
        !text.contains("identifier ="),
        "unexpected identifier on mistralrs model:\n{text}"
    );
}

#[tokio::test]
async fn writes_mistralrs_config_with_model_file_picker() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // Same script shape as the auto-pick test, with one extra answer
    // ("2") between `revision` and `context-length` for the GGUF picker.
    let script = b"mistralrs\nlocal\nn\n\nqwen\nlocal\n\nQwen/Qwen2.5-Coder-1.5B-Instruct-GGUF\n\n2\n\nn\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::with_files([
        "qwen2.5-coder-1.5b-instruct-q4_k_m.gguf",
        "qwen2.5-coder-1.5b-instruct-q5_k_m.gguf",
        "qwen2.5-coder-1.5b-instruct-q8_0.gguf",
    ]);

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    let text = std::fs::read_to_string(&target).unwrap();
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();
    // Picker accepts a 1-based index. "2" -> the q5_k_m file.
    assert!(
        text.contains("model-file = [\"qwen2.5-coder-1.5b-instruct-q5_k_m.gguf\"]"),
        "picker didn't write the chosen file:\n{text}"
    );
}

#[tokio::test]
async fn writes_mistralrs_config_with_multi_shard_pick() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // Pick three shards via comma-separated input: "1,2,3".
    let script = b"mistralrs\nlocal\nn\n\nllama\nlocal\n\nsplit/repo\n\n1,2,3\n\nn\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::with_sized_files([
        ("llama-q4-00001-of-00003.gguf", 5_000_000_000),
        ("llama-q4-00002-of-00003.gguf", 5_000_000_000),
        ("llama-q4-00003-of-00003.gguf", 4_000_000_000),
    ]);

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    let text = std::fs::read_to_string(&target).unwrap();
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();
    assert!(
        text.contains("00001-of-00003.gguf")
            && text.contains("00002-of-00003.gguf")
            && text.contains("00003-of-00003.gguf"),
        "missing all three shards in model-file:\n{text}"
    );
}

#[tokio::test]
async fn mistralrs_falls_back_to_free_form_when_hf_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // After model-id + blank revision, the HF query errors and the flow
    // falls through to the free-form `MODEL_FILE_FIELD` text prompt --
    // hence the extra `phi.gguf` answer in the script.
    let script = b"mistralrs\nlocal\nn\n\nphi\nlocal\n\nsome/repo\n\nphi.gguf\n\nn\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::errors_with("simulated network failure");

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    let text = std::fs::read_to_string(&target).unwrap();
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();
    assert!(
        text.contains("model-file = [\"phi.gguf\"]"),
        "missing free-form-prompt model-file:\n{text}"
    );
}

/// Run `config init` on `script` against `hf`, and return the written config
/// along with everything the prompt printed.
async fn write_config(
    target: &Path,
    script: &[u8],
    hf: &mut StubHfTreeFetcher,
) -> (String, String) {
    let (mut prompt, mut stderr_r) = scripted_prompt(script).await;

    timeout(TEST_TIMEOUT, run_with(false, target, &mut prompt, hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    // Dropping the prompt closes its end of the stderr pipe, so the read ends.
    drop(prompt);
    let mut shown = String::new();
    stderr_r.read_to_string(&mut shown).await.unwrap();
    (std::fs::read_to_string(target).unwrap(), shown)
}

/// A listing that succeeds but holds no GGUF reaches the same free-form
/// prompt rather than ending setup, and its answer is saved like a pick. The
/// prompt line asks for a path inside the repo, which is what a quantization
/// kept in a directory of its own needs.
#[tokio::test]
async fn mistralrs_falls_back_to_free_form_when_listing_has_no_gguf() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // The script of the error fallback above, answering the free-form prompt
    // with a nested path.
    let script =
        b"mistralrs\nlocal\nn\n\nphi\nlocal\n\nsome/repo\n\nQ4_K_M/model-Q4_K_M.gguf\n\nn\n\n";
    let mut hf = StubHfTreeFetcher::with_files(["README.md", "config.json"]);

    let (text, shown) = write_config(&target, script, &mut hf).await;

    assert!(
        shown.contains("? GGUF model-file (path inside the HF repo): "),
        "prompt line does not ask for a path inside the repo:\n{shown}"
    );
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();
    assert!(
        text.contains("model-file = [\"Q4_K_M/model-Q4_K_M.gguf\"]"),
        "missing free-form-prompt model-file:\n{text}"
    );
}

/// A quantization kept in a directory of its own is offered at its full
/// path, beside the repo's root files, and written with its directory
/// whether it was picked by number or by the path as listed.
#[tokio::test]
async fn writes_mistralrs_config_with_nested_model_file_pick() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // Path order puts the `Q4_K_M/` set ahead of the root file ('Q' sorts
    // before 'm'), so `1` picks the set; the second shard's path names the
    // same set, and adds nothing.
    let script = b"mistralrs\nlocal\nn\n\nqwen\nlocal\n\nsome/repo\n\n\
                   1,Q4_K_M/model-Q4_K_M-00002-of-00002.gguf\n\nn\n\n";
    let mut hf = StubHfTreeFetcher::with_files([
        "model-Q8_0.gguf",
        "Q4_K_M/model-Q4_K_M-00001-of-00002.gguf",
        "Q4_K_M/model-Q4_K_M-00002-of-00002.gguf",
        "README.md",
    ]);

    let (text, _) = write_config(&target, script, &mut hf).await;

    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();
    assert_eq!(
        cfg.models["qwen"].model_file,
        Some(vec![
            "Q4_K_M/model-Q4_K_M-00001-of-00002.gguf".into(),
            "Q4_K_M/model-Q4_K_M-00002-of-00002.gguf".into(),
        ]),
        "picker didn't write both nested shards:\n{text}"
    );
}

/// Enter at the picker takes the first file that is a whole model by itself.
/// A directory such as `BF16/` sorts ahead of the root files, and the shard it
/// would put first is no model alone: saved by itself, it downloads in full
/// and then fails to load.
#[tokio::test]
async fn picker_default_skips_split_shards() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // Enter at the picker, after the blank revision.
    let script = b"mistralrs\nlocal\nn\n\ngemma\nlocal\n\nsome/repo\n\n\n\nn\n\n";
    let mut hf = StubHfTreeFetcher::with_files([
        "BF16/model-BF16-00001-of-00002.gguf",
        "BF16/model-BF16-00002-of-00002.gguf",
        "model-IQ4_NL.gguf",
        "model-Q4_K_M.gguf",
    ]);

    let (text, shown) = write_config(&target, script, &mut hf).await;

    assert!(
        shown.contains("? Pick GGUF file(s) from the repo [default: model-IQ4_NL.gguf]: "),
        "the default is not the first whole model:\n{shown}"
    );
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();
    assert_eq!(
        cfg.models["gemma"].model_file,
        Some(vec!["model-IQ4_NL.gguf".into()]),
        "Enter didn't take the first whole model:\n{text}"
    );
}

/// A repo of nothing but shards still offers a default -- the first split set
/// the repo lists in full -- and Enter takes every shard of it.
#[tokio::test]
async fn picker_defaults_to_first_complete_set_when_every_file_is_a_shard() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // Enter at the picker, after the blank revision.
    let script = b"mistralrs\nlocal\nn\n\nds\nlocal\n\nsome/repo\n\n\n\nn\n\n";
    let mut hf = StubHfTreeFetcher::with_files([
        "Q4_K_M/model-Q4_K_M-00001-of-00002.gguf",
        "Q4_K_M/model-Q4_K_M-00002-of-00002.gguf",
        "Q8_0/model-Q8_0-00001-of-00002.gguf",
        "Q8_0/model-Q8_0-00002-of-00002.gguf",
    ]);

    let (text, shown) = write_config(&target, script, &mut hf).await;

    assert!(
        shown.contains("[default: Q4_K_M/model-Q4_K_M-*-of-00002.gguf]: "),
        "the default is not the first split set:\n{shown}"
    );
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();
    assert_eq!(
        cfg.models["ds"].model_file,
        Some(vec![
            "Q4_K_M/model-Q4_K_M-00001-of-00002.gguf".into(),
            "Q4_K_M/model-Q4_K_M-00002-of-00002.gguf".into(),
        ]),
        "Enter didn't take every shard:\n{text}"
    );
}

/// One number picks every shard of a split set, however many it has.
#[tokio::test]
async fn picker_one_number_selects_a_whole_split_set() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    let script = b"mistralrs\nlocal\nn\n\nds\nlocal\n\nsome/repo\n\n2\n\nn\n\n";
    let shards: Vec<String> = (1..=9)
        .map(|i| format!("Q8_0/model-Q8_0-{i:05}-of-00009.gguf"))
        .collect();
    let mut hf = StubHfTreeFetcher::with_files(
        ["Q4_K_M/model-Q4_K_M-00001-of-00001.gguf".to_string()]
            .into_iter()
            .chain(shards.iter().cloned()),
    );

    let (text, _) = write_config(&target, script, &mut hf).await;

    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();
    assert_eq!(
        cfg.models["ds"].model_file,
        Some(shards),
        "`2` didn't take all nine shards:\n{text}"
    );
}

/// A set with a shard missing from the repo cannot load, so it is neither the
/// default nor pickable; the prompt says so and asks again.
#[tokio::test]
async fn picker_refuses_a_split_set_with_a_shard_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // Row 1 is the short set: name a shard of it, then take the whole file.
    let script = b"mistralrs\nlocal\nn\n\nds\nlocal\n\nsome/repo\n\n\
                   Q4_K_M/model-Q4_K_M-00001-of-00003.gguf\n2\n\nn\n\n";
    let mut hf = StubHfTreeFetcher::with_files([
        "Q4_K_M/model-Q4_K_M-00001-of-00003.gguf",
        "Q4_K_M/model-Q4_K_M-00003-of-00003.gguf",
        "model-Q8_0.gguf",
    ]);

    let (text, shown) = write_config(&target, script, &mut hf).await;

    assert!(
        shown.contains("[default: model-Q8_0.gguf]: "),
        "an incomplete set was offered as the default:\n{shown}"
    );
    assert_eq!(
        shown.matches("? Pick GGUF file(s) from the repo").count(),
        2,
        "the incomplete set was not refused:\n{shown}"
    );
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();
    assert_eq!(
        cfg.models["ds"].model_file,
        Some(vec!["model-Q8_0.gguf".into()]),
        "the whole file was not taken:\n{text}"
    );
}

/// A listing of nothing but incomplete split sets has nothing the picker could
/// accept, so it reaches the free-form prompt rather than looping.
#[tokio::test]
async fn picker_falls_back_to_free_form_when_every_set_is_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    let script = b"mistralrs\nlocal\nn\n\nds\nlocal\n\nsome/repo\n\n\
                   Q4_K_M/model-Q4_K_M-00001-of-00003.gguf\n\nn\n\n";
    let mut hf = StubHfTreeFetcher::with_files([
        "Q4_K_M/model-Q4_K_M-00001-of-00003.gguf",
        "Q4_K_M/model-Q4_K_M-00003-of-00003.gguf",
    ]);

    let (text, shown) = write_config(&target, script, &mut hf).await;

    assert!(
        shown.contains("? GGUF model-file (path inside the HF repo): "),
        "no free-form prompt:\n{shown}"
    );
    assert!(
        !shown.contains("? Pick GGUF file(s)"),
        "the picker was offered:\n{shown}"
    );
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();
}

/// Drive the mistralrs local-path branch, giving `path_answers` at the
/// `model-path` prompt, and return the written config along with everything
/// the prompt printed.
async fn write_local_path_config(target: &Path, path_answers: &str) -> (String, String) {
    // style=mistralrs, name=local, no extra provider, define a model,
    // name=phi, provider=local, no auto-download, then the path answers,
    // blank context-length, no extra models, use as default-model.
    let script = format!("mistralrs\nlocal\nn\n\nphi\nlocal\nn\n{path_answers}\n\nn\n\n");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());
    write_config(target, script.as_bytes(), &mut hf).await
}

/// Neither prompt backend prints a free-text field's description unasked, so
/// the base a relative `model-path` is read from has to be in the prompt line
/// itself. `?` adds the advice for a global config. The answer itself is
/// stored as typed: the global config has no single repo root to join it to.
#[tokio::test]
async fn model_path_prompt_names_its_base() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    let (text, shown) = write_local_path_config(&target, "?\nweights/local.gguf").await;

    assert!(
        shown.contains("? Local model-path (absolute, or relative to the repo root): "),
        "prompt line does not name the base:\n{shown}"
    );
    assert!(
        shown.contains("prefer an absolute path"),
        "`?` help does not recommend an absolute path:\n{shown}"
    );
    assert!(
        text.contains("model-path = \"weights/local.gguf\""),
        "relative answer not stored as typed:\n{text}"
    );
}

/// An absolute answer is the one a global config wants: it names the same
/// file from every repo, including one that holds no copy of it.
#[tokio::test]
async fn absolute_model_path_validates_under_any_repo_root() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let weights = tmp.path().join("weights/local.gguf");
    std::fs::create_dir_all(weights.parent().unwrap()).unwrap();
    std::fs::write(&weights, b"").unwrap();
    let other_repo = tempfile::tempdir().unwrap();

    let (text, _) = write_local_path_config(&target, weights.to_str().unwrap()).await;

    Config::load_from_str(&text)
        .unwrap()
        .validate(Some(other_repo.path()))
        .unwrap();
}

#[tokio::test]
async fn no_models_writes_providers_only() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // openai style (default), default name, default base-url, default env-var,
    // no extra provider, NO model.
    let script = b"\n\n\n\n\nn\nn\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt, &mut hf))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    let text = std::fs::read_to_string(&target).unwrap();
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();

    assert!(
        !text.contains("default-model"),
        "unexpected default-model:\n{text}"
    );
    assert!(
        !text.contains("[models."),
        "unexpected models table:\n{text}"
    );
    assert!(
        text.contains("[providers.openai]"),
        "missing provider:\n{text}"
    );
}

/// #346: a second provider of one style is offered `<style>-2`, and a name
/// already given is asked for again rather than replacing the first entry.
#[tokio::test]
async fn a_repeated_provider_name_is_asked_again() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    // style (openai), name (openai), base-url A, env-var, add another (y);
    // style (openai), name `openai` -- taken, so asked again -- then the
    // default (openai-2), base-url B, env-var, no extra provider, NO model.
    let script = b"\n\nhttps://a.example/v1\n\ny\n\nopenai\n\nhttps://b.example/v1\n\nn\nn\n";
    let (text, shown) = write_config(&target, script, &mut hf).await;
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();

    for expected in [
        "[providers.openai]\nstyle = \"openai\"\nbase-url = \"https://a.example/v1\"",
        "[providers.openai-2]\nstyle = \"openai\"\nbase-url = \"https://b.example/v1\"",
    ] {
        assert!(text.contains(expected), "missing {expected}:\n{text}");
    }
    assert_eq!(
        shown
            .matches("? Provider name [default: openai-2]: ")
            .count(),
        2,
        "the taken name must be asked for again:\n{shown}"
    );
}

/// #346: a second model is offered `fast-2`, and a name already given is
/// asked for again rather than replacing the first entry.
#[tokio::test]
async fn a_repeated_model_name_is_asked_again() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    // Provider defaults (4), no extra provider, define a model; name (fast),
    // provider, identifier gpt-a, add another (y); name `fast` -- taken, so
    // asked again -- then the default (fast-2), provider, identifier gpt-b,
    // no extra model, default-model name (fast).
    let script = b"\n\n\n\n\n\n\n\ngpt-a\ny\nfast\n\n\ngpt-b\nn\n\n";
    let (text, shown) = write_config(&target, script, &mut hf).await;
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();

    for expected in [
        "default-model = \"fast\"",
        "[models.fast]\nprovider = \"openai\"\nidentifier = \"gpt-a\"",
        "[models.fast-2]\nprovider = \"openai\"\nidentifier = \"gpt-b\"",
    ] {
        assert!(text.contains(expected), "missing {expected}:\n{text}");
    }
    assert_eq!(
        shown.matches("? Model name [default: fast-2]: ").count(),
        2,
        "the taken name must be asked for again:\n{shown}"
    );
}

/// #347: a `base-url` a load would refuse is asked for again at its prompt,
/// rather than ending the wizard at its last check with nothing written.
#[tokio::test]
async fn a_base_url_that_is_not_http_is_asked_again() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    // style (openai), name (openai), base-url with a typo'd scheme -- refused,
    // so asked again -- then a good one, env-var, no extra provider, NO model.
    let script = b"\n\nhtps://api.example/v1\nhttps://api.example/v1\n\nn\nn\n";
    let (text, shown) = write_config(&target, script, &mut hf).await;
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();

    assert!(
        text.contains("base-url = \"https://api.example/v1\""),
        "missing the second base-url:\n{text}"
    );
    assert_eq!(
        shown
            .matches("? Base URL [default: https://api.openai.com/v1]: ")
            .count(),
        2,
        "the refused base-url must be asked for again:\n{shown}"
    );
}

/// #347: an API key answer that is not an env var name -- the key itself
/// pasted in, or a name in lower case -- is asked for again, and the `${VAR}`
/// form the config stores is taken as typed. The pasted key lands nowhere.
#[tokio::test]
async fn an_api_key_answer_that_is_not_a_var_name_is_asked_again() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    // style (openai), name (openai), base-url, then three env-var answers: a
    // pasted key and a lower-case name, both refused, then `${MY_KEY}`; no
    // extra provider, NO model.
    let script = b"\n\n\nsk-not-a-real-key\nopenai_api_key\n${MY_KEY}\nn\nn\n";
    let (text, shown) = write_config(&target, script, &mut hf).await;
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();

    assert!(
        text.contains("api-key = \"${MY_KEY}\""),
        "missing the ${{VAR}} answer as typed:\n{text}"
    );
    assert_eq!(
        shown
            .matches("? API key environment variable [default: OPENAI_API_KEY]: ")
            .count(),
        3,
        "each refused answer must be asked for again:\n{shown}"
    );
    for out in [&text, &shown] {
        assert!(
            !out.contains("sk-not-a-real-key"),
            "the pasted key was repeated:\n{out}"
        );
    }
}

/// #259: `0` at the `max-tokens` prompt is refused and asked for again, so the
/// scaffolder cannot write a value validation rejects.
#[tokio::test]
async fn a_zero_max_tokens_answer_is_asked_again() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    let script = b"anthropic\nclaude\n\n\n\n\nsonnet\n\n\n0\n32000\n\n\n";
    let (text, shown) = write_config(&target, script, &mut hf).await;
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();

    assert!(text.contains("max-tokens = 32000"), "got:\n{text}");
    assert_eq!(
        shown
            .matches("? max-tokens for this model [default: 64000]: ")
            .count(),
        2,
        "the refused 0 must be asked for again:\n{shown}"
    );
}

/// #347: a `max-tokens` answer that is not a number is asked for again,
/// rather than ending the wizard with every earlier answer lost.
#[tokio::test]
async fn a_max_tokens_answer_that_is_not_a_number_is_asked_again() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    // The script of `writes_anthropic_config_with_max_tokens`, answering
    // max-tokens with `64k` -- refused, so asked again -- and then `32000`.
    let script = b"anthropic\nclaude\n\n\n\n\nsonnet\n\n\n64k\n32000\n\n\n";
    let (text, shown) = write_config(&target, script, &mut hf).await;
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();

    assert!(
        text.contains("max-tokens = 32000"),
        "missing the second max-tokens:\n{text}"
    );
    assert_eq!(
        shown
            .matches("? max-tokens for this model [default: 64000]: ")
            .count(),
        2,
        "the refused max-tokens must be asked for again:\n{shown}"
    );
}

/// #402: a non-empty default (`max-tokens for this model [default: 64000]`)
/// means Enter yields the default, not a blank answer -- so a blank line
/// alone can never omit it. `-` must reach `None` instead.
#[tokio::test]
async fn a_dash_at_max_tokens_omits_it() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    // The script of `writes_anthropic_config_with_max_tokens`, answering
    // max-tokens with `-` instead of accepting the default.
    let script = b"anthropic\nclaude\n\n\n\n\nsonnet\n\n\n-\n\n\n";
    let (text, _shown) = write_config(&target, script, &mut hf).await;
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();

    assert!(
        !text.contains("max-tokens"),
        "max-tokens must be omitted on `-`:\n{text}"
    );
    assert_eq!(cfg.models["sonnet"].max_tokens, None);
}

/// #402: with two or more models defined, the `Default model name` prompt
/// suggests a real model name, so Enter (a blank line) always yields that
/// name rather than a blank answer -- `-` must reach "no default-model"
/// instead.
#[tokio::test]
async fn a_dash_at_default_model_name_leaves_it_unset() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    // Provider defaults (4), no extra provider, define a model; name (fast),
    // provider, identifier gpt-a, add another (y); name fast-2 (default),
    // provider, identifier gpt-b, no extra model, then `-` at
    // `Default model name`.
    let script = b"\n\n\n\n\n\n\n\ngpt-a\ny\n\n\ngpt-b\nn\n-\n";
    let (text, _shown) = write_config(&target, script, &mut hf).await;
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();

    assert!(
        !text.contains("default-model"),
        "default-model must be left unset on `-`:\n{text}"
    );
}

/// #402 follow-up: `-` is a legal model name (a bare TOML key), so it must
/// stay reachable as the `Default model name` answer when a model is
/// actually named that -- the omission sentinel only applies once the typed
/// `-` names nothing.
#[tokio::test]
async fn a_model_literally_named_dash_can_still_be_the_default() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());

    // Provider defaults (4), no extra provider, define a model; name `-`,
    // provider, identifier gpt-dash, add another (y); name (default
    // `fast`, since `-` is taken by the first model but `fast` is not),
    // provider, identifier gpt-b, no extra model, then `-` at
    // `Default model name` -- `-` sorts first among ASCII punctuation and
    // letters, so it is the suggested default and must be accepted as the
    // real model name rather than treated as "no default".
    let script = b"\n\n\n\n\n\n-\n\ngpt-dash\ny\n\n\ngpt-b\nn\n-\n";
    let (text, _shown) = write_config(&target, script, &mut hf).await;
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();

    assert!(
        text.contains("default-model = \"-\""),
        "typing `-` must select the model actually named `-`, not omit it:\n{text}"
    );
}

/// Exercise the actual override resolver without changing the test process cwd.
/// A directory flock (obtainable by a read-only local user) must not block us.
#[tokio::test]
async fn bare_filename_global_override_works_in_subprocess() {
    use nix::fcntl::{Flock, FlockArg};
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    for command in [vec!["config", "init"], vec!["init"]] {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        std::fs::create_dir(&cwd).unwrap();
        let _lock =
            Flock::lock(std::fs::File::open(&cwd).unwrap(), FlockArg::LockExclusive).unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_outrig"))
            .args(["--global-config", "global.toml"])
            .args(&command)
            .current_dir(&cwd)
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
            .write_all(&[b'\n'; 26])
            .await
            .unwrap();
        let output = timeout(TEST_TIMEOUT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = std::fs::read_to_string(cwd.join("global.toml")).unwrap();
        Config::load_from_str(&text)
            .unwrap()
            .validate(None)
            .unwrap();
        if command == ["init"] {
            Config::load(&cwd, Some(&cwd.join("global.toml"))).unwrap();
        }
    }
}

#[tokio::test]
async fn contended_config_lock_fails_promptly_without_publication() {
    use nix::fcntl::{Flock, FlockArg};
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let tmp = tempfile::tempdir().unwrap();
    let lock_path = tmp.path().join(".global.toml.outrig.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
        .unwrap();
    let _lock = Flock::lock(file, FlockArg::LockExclusive).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_outrig"))
        .args(["--global-config", "global.toml", "config", "init"])
        .current_dir(tmp.path())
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
        .write_all(&[b'\n'; 11])
        .await
        .unwrap();
    let output = timeout(TEST_TIMEOUT, child.wait_with_output())
        .await
        .expect("contention must not hang the write phase")
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("write already in progress") && stderr.contains("retry"),
        "{stderr}"
    );
    assert!(!tmp.path().join("global.toml").exists());
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
}

/// Use a real casefold directory, provisioning tmpfs in a private user/mount
/// namespace when possible. OUTRIG_CASEFOLD_TEST_ROOT requires a supplied
/// filesystem (such as casefold-enabled ext4) instead of allowing a skip.
#[tokio::test]
async fn equivalent_config_spellings_work_in_a_real_casefold_directory() {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    let configured = std::env::var_os("OUTRIG_CASEFOLD_TEST_ROOT");
    let tmp = match configured.as_ref() {
        Some(root) => tempfile::tempdir_in(root).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let casefold = Command::new("chattr").arg("+F").arg(tmp.path()).output();
    let probe = tmp.path().join("CasefoldProbe");
    std::fs::write(&probe, "probe").unwrap();
    let equivalent = std::fs::read_to_string(tmp.path().join("casefoldprobe"))
        .ok()
        .as_deref()
        == Some("probe");
    if !equivalent {
        assert!(
            configured.is_none(),
            "OUTRIG_CASEFOLD_TEST_ROOT must support casefold: {casefold:?}"
        );
        // This fallback leaves the caller's mount namespace untouched. A
        // marker distinguishes unsupported provisioning from a failing test.
        let child = Command::new("unshare").args(["-Urnm", "--", "sh", "-c", r#"
            mount -t tmpfs -o casefold tmpfs "$1" || exit 77
            mkdir "$1/probe" && chattr +F "$1/probe" || exit 77
            printf 'outrig-casefold-ready\n'
            export OUTRIG_CASEFOLD_TEST_ROOT="$1"
            exec "$2" --exact equivalent_config_spellings_work_in_a_real_casefold_directory --nocapture
        "#, "casefold-fixture"]).arg(tmp.path()).arg(std::env::current_exe().unwrap()).output();
        match child {
            Ok(output) if output.stdout.starts_with(b"outrig-casefold-ready\n") => {
                assert!(
                    output.status.success(),
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                eprintln!(
                    "casefold regression exercised on real tmpfs in a private mount namespace"
                );
            }
            unavailable => eprintln!(
                "skipping real casefold regression: {casefold:?}; tmpfs fixture: {unavailable:?}"
            ),
        }
        return;
    }
    let upper = tmp.path().join("Global.toml");
    let lower = tmp.path().join("global.toml");
    let script = b"\n\n\n\n\n\n\n\n\n\n\n";
    let (mut prompt, _stderr) = scripted_prompt(script).await;
    let mut hf = StubHfTreeFetcher::with_files(Vec::<&str>::new());
    timeout(TEST_TIMEOUT, run_with(false, &upper, &mut prompt, &mut hf))
        .await
        .unwrap()
        .unwrap();
    let lock_path = tmp.path().join(".Global.toml.outrig.lock");
    let original_ino = std::fs::metadata(&lock_path).unwrap().ino();
    assert!(
        !std::fs::read(&lock_path).unwrap().is_empty(),
        "use a naturally generated lock record"
    );
    let (mut prompt, _stderr) = scripted_prompt(script).await;
    timeout(TEST_TIMEOUT, run_with(true, &lower, &mut prompt, &mut hf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::metadata(tmp.path().join(".global.toml.outrig.lock"))
            .unwrap()
            .ino(),
        original_ino
    );
    Config::load_from_str(&std::fs::read_to_string(&lower).unwrap())
        .unwrap()
        .validate(None)
        .unwrap();
    let unrelated = tmp.path().join("unrelated-lock-link");
    std::fs::hard_link(&lock_path, &unrelated).unwrap();
    let (mut prompt, _stderr) = scripted_prompt(script).await;
    timeout(TEST_TIMEOUT, run_with(true, &lower, &mut prompt, &mut hf))
        .await
        .unwrap()
        .expect_err("case-equivalent spellings must not bypass multi-link validation");
    assert!(lock_path.exists() && unrelated.exists());
    assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), original_ino);
}
