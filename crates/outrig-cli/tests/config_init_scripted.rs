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

use common::scripted_prompt;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn writes_minimal_openai_config() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // 12 prompts, all defaults: style=chat-completions, name=openai, base-url, env-var,
    // no extra provider, define a model, model name + provider + identifier,
    // max-tokens (blank), no extra models, use as default-model.
    let script = b"\n\n\n\n\n\n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt))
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

    // style=messages, name=claude, then defaults: base-url, env-var, no
    // extra provider, define a model, name=sonnet, provider (default), then
    // identifier + max-tokens defaults, no extra models, use as default-model.
    let script = b"messages\nclaude\n\n\n\n\nsonnet\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    let text = std::fs::read_to_string(&target).unwrap();
    let cfg = Config::load_from_str(&text).unwrap();
    cfg.validate(None).unwrap();

    for expected in [
        "[providers.claude]",
        "style = \"messages\"",
        // The bare endpoint: rig appends `/v1/messages` itself.
        "base-url = \"https://api.anthropic.com\"",
        "api-key = \"${ANTHROPIC_API_KEY}\"",
        "[models.sonnet]",
        "identifier = \"claude-sonnet-4-6\"",
        "max-tokens = 128000",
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

    let err = timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt))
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

    let competing_writer = async {
        stderr_r.read_exact(&mut [0u8; 1]).await.unwrap();
        std::fs::write(&target, "# created during prompts\n").unwrap();
        stdin_w
            .write_all(b"\n\n\n\n\n\n\n\n\n\n\n\n")
            .await
            .unwrap();
    };
    let (result, ()) = timeout(TEST_TIMEOUT, async {
        tokio::join!(run_with(force, &target, &mut prompt), competing_writer)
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

    let script = b"\n\n\n\n\n\n\n\n\n\n\n\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    timeout(TEST_TIMEOUT, run_with(true, &target, &mut prompt))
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
async fn no_models_writes_providers_only() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // openai style (default), default name, default base-url, default env-var,
    // no extra provider, NO model.
    let script = b"\n\n\n\n\nn\nn\n";
    let (mut prompt, _stderr_r) = scripted_prompt(script).await;

    timeout(TEST_TIMEOUT, run_with(false, &target, &mut prompt))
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

    // style (openai), name (openai), base-url A, env-var, add another (y);
    // style (openai), name `openai` -- taken, so asked again -- then the
    // default (openai-2), base-url B, env-var, no extra provider, NO model.
    let script = b"\n\nhttps://a.example/v1\n\ny\n\nopenai\n\nhttps://b.example/v1\n\nn\nn\n";
    let (text, shown) = write_config(&target, script).await;
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();

    for expected in [
        "[providers.openai]\nstyle = \"chat-completions\"\nbase-url = \"https://a.example/v1\"",
        "[providers.openai-2]\nstyle = \"chat-completions\"\nbase-url = \"https://b.example/v1\"",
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

    // Provider defaults (4), no extra provider, define a model; name (fast),
    // provider, identifier gpt-a, max-tokens (blank), add another (y);
    // name `fast` -- taken, so asked again -- then the default (fast-2),
    // provider, identifier gpt-b, max-tokens (blank), no extra model,
    // default-model name (fast).
    let script = b"\n\n\n\n\n\n\n\ngpt-a\n\ny\nfast\n\n\ngpt-b\n\nn\n\n";
    let (text, shown) = write_config(&target, script).await;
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

    // style (openai), name (openai), base-url with a typo'd scheme -- refused,
    // so asked again -- then a good one, env-var, no extra provider, NO model.
    let script = b"\n\nhtps://api.example/v1\nhttps://api.example/v1\n\nn\nn\n";
    let (text, shown) = write_config(&target, script).await;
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

    // style (openai), name (openai), base-url, then three env-var answers: a
    // pasted key and a lower-case name, both refused, then `${MY_KEY}`; no
    // extra provider, NO model.
    let script = b"\n\n\nsk-not-a-real-key\nopenai_api_key\n${MY_KEY}\nn\nn\n";
    let (text, shown) = write_config(&target, script).await;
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

    let script = b"messages\nclaude\n\n\n\n\nsonnet\n\n\n0\n32000\n\n\n";
    let (text, shown) = write_config(&target, script).await;
    Config::load_from_str(&text)
        .unwrap()
        .validate(None)
        .unwrap();

    assert!(text.contains("max-tokens = 32000"), "got:\n{text}");
    assert_eq!(
        shown
            .matches("? max-tokens for this model [default: 128000]: ")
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

    // The script of `writes_anthropic_config_with_max_tokens`, answering
    // max-tokens with `64k` -- refused, so asked again -- and then `32000`.
    let script = b"messages\nclaude\n\n\n\n\nsonnet\n\n\n64k\n32000\n\n\n";
    let (text, shown) = write_config(&target, script).await;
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
            .matches("? max-tokens for this model [default: 128000]: ")
            .count(),
        2,
        "the refused max-tokens must be asked for again:\n{shown}"
    );
}

/// Run `config init` on `script`, and return the written config along with
/// everything the prompt printed.
async fn write_config(target: &Path, script: &[u8]) -> (String, String) {
    let (mut prompt, mut stderr_r) = scripted_prompt(script).await;

    timeout(TEST_TIMEOUT, run_with(false, target, &mut prompt))
        .await
        .expect("run_with must not hang")
        .expect("run_with must succeed");

    // Dropping the prompt closes its end of the stderr pipe, so the read ends.
    drop(prompt);
    let mut shown = String::new();
    stderr_r.read_to_string(&mut shown).await.unwrap();
    (std::fs::read_to_string(target).unwrap(), shown)
}

/// #402: a non-empty default (`max-tokens for this model [default: 128000]`)
/// means Enter yields the default, not a blank answer -- so a blank line
/// alone can never omit it. `-` must reach `None` instead.
#[tokio::test]
async fn a_dash_at_max_tokens_omits_it() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("config.toml");

    // The script of `writes_anthropic_config_with_max_tokens`, answering
    // max-tokens with `-` instead of accepting the default.
    let script = b"messages\nclaude\n\n\n\n\nsonnet\n\n\n-\n\n\n";
    let (text, _shown) = write_config(&target, script).await;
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

    // Provider defaults (4), no extra provider, define a model; name (fast),
    // provider, identifier gpt-a, max-tokens (blank), add another (y);
    // name fast-2 (default), provider, identifier gpt-b, max-tokens (blank),
    // no extra model, then `-` at `Default model name`.
    let script = b"\n\n\n\n\n\n\n\ngpt-a\n\ny\n\n\ngpt-b\n\nn\n-\n";
    let (text, _shown) = write_config(&target, script).await;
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

    // Provider defaults (4), no extra provider, define a model; name `-`,
    // provider, identifier gpt-dash, max-tokens (blank), add another (y);
    // name (default `fast`, since `-` is taken but `fast` is not), provider,
    // identifier gpt-b, max-tokens (blank), no extra model, then `-` at
    // `Default model name` -- `-` sorts first among ASCII punctuation and
    // letters, so it is the suggested default and must be accepted as the
    // real model name rather than treated as "no default".
    let script = b"\n\n\n\n\n\n-\n\ngpt-dash\n\ny\n\n\ngpt-b\n\nn\n-\n";
    let (text, _shown) = write_config(&target, script).await;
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
        if command == ["init"] && !common::has_enter() {
            continue;
        }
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
            .write_all(&[b'\n'; 28])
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
        .write_all(&[b'\n'; 12])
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
    let script = b"\n\n\n\n\n\n\n\n\n\n\n\n";
    let (mut prompt, _stderr) = scripted_prompt(script).await;
    timeout(TEST_TIMEOUT, run_with(false, &upper, &mut prompt))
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
    timeout(TEST_TIMEOUT, run_with(true, &lower, &mut prompt))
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
    timeout(TEST_TIMEOUT, run_with(true, &lower, &mut prompt))
        .await
        .unwrap()
        .expect_err("case-equivalent spellings must not bypass multi-link validation");
    assert!(lock_path.exists() && unrelated.exists());
    assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), original_ino);
}

/// #282: accepting defaults must keep the pre-prompt output byte-for-byte for
/// every style. Fixtures were captured before adding the generic ceiling prompt.
#[tokio::test]
async fn model_defaults_preserve_config_for_every_style() {
    for (style, expected) in [
        (
            "chat-completions",
            include_str!("fixtures/config-init/chat-completions.toml"),
        ),
        (
            "responses",
            include_str!("fixtures/config-init/responses.toml"),
        ),
        (
            "messages",
            include_str!("fixtures/config-init/messages.toml"),
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let script = format!("{style}{}", "\n".repeat(12));
        let (text, shown) = write_config(&tmp.path().join("config.toml"), script.as_bytes()).await;
        assert_eq!(text, expected, "defaults changed for {style}");
        Config::load_from_str(&text)
            .unwrap()
            .validate(None)
            .unwrap();
        assert_eq!(shown.matches("? max-tokens for this model").count(), 1);
    }
}

/// #282: both OpenAI wire formats can set a ceiling, and share the same
/// omission and positive-integer validation as Messages models.
#[tokio::test]
async fn openai_styles_prompt_for_max_tokens() {
    for style in ["chat-completions", "responses"] {
        for (answer, expected, prompts) in [
            ("8192", Some(8192), 1),
            ("-", None, 1),
            ("0\n64k\n4294967296\n1", Some(1), 4),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            // Provider + model defaults through the identifier, then the ceiling,
            // no extra model and use-as-default-model.
            let script = format!("{style}{}{answer}\n\n\n", "\n".repeat(9));
            let (text, shown) =
                write_config(&tmp.path().join("config.toml"), script.as_bytes()).await;
            let cfg = Config::load_from_str(&text).unwrap();
            cfg.validate(None).unwrap();
            assert_eq!(cfg.models["fast"].max_tokens, expected, "{style}: {text}");
            assert_eq!(
                shown.matches("? max-tokens for this model").count(),
                prompts
            );
        }
    }
}

/// The generic help must not tell users their endpoint requires a ceiling.
#[tokio::test]
async fn max_tokens_help_matches_the_provider_style() {
    for style in ["chat-completions", "messages"] {
        let tmp = tempfile::tempdir().unwrap();
        let script = format!("{style}{}?\n\n\n\n", "\n".repeat(9));
        let (_, shown) = write_config(&tmp.path().join("config.toml"), script.as_bytes()).await;
        assert!(
            shown.contains("An agent's own max-tokens still wins"),
            "{shown}"
        );
        if style == "messages" {
            assert!(shown.contains("Anthropic requires one"), "{shown}");
        } else {
            assert!(shown.contains("Leave blank or enter `-`"), "{shown}");
            assert!(!shown.contains("Anthropic"), "{shown}");
        }
    }
}
