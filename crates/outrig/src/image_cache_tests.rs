//! Pure-key tests for `image::CacheKey::compute`. These don't need
//! buildah or podman -- the cache-key machinery is hashing, subprocess work
//! against `git` for a git-hosted context, and an in-process directory walk
//! otherwise.

use crate::config::McpServerSpec;

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use super::{
    CacheKey, ImageConfig, ImageTag, KEY_HEX_LEN, OutrigError, TreeHasher, UNNAMED_IMAGE,
    check_ignore_cmd, compute_tag, compute_tag_for, ensure_key_still_holds, hash_context,
    key_before_build, pairs_block, refuse_session_dir_in_build_context,
};

fn make_ctx(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for (rel, contents) in files {
        let p = dir.path().join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("create_dir_all");
        }
        std::fs::write(&p, contents).expect("write file");
    }
    dir
}

fn git(p: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(p)
        .args(args)
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {args:?} failed in {p:?}");
}

/// Make `p` a repository with everything already in it committed. Files
/// written afterwards stay untracked.
fn git_init(p: &Path) {
    git(p, &["init", "-q", "-b", "main"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "test"]);
    git(p, &["config", "commit.gpgsign", "false"]);
    git(p, &["add", "-A"]);
    git(p, &["commit", "-q", "-m", "init", "--allow-empty"]);
}

/// `git check-ignore -q <rel>`'s exit code in `repo`: 0 when `rel` is ignored,
/// 1 when it is not, and 128 on an error.
fn check_ignore(repo: &Path, rel: &str) -> Option<i32> {
    Command::new("git")
        .current_dir(repo)
        .args(["check-ignore", "-q", "--", rel])
        .status()
        .expect("spawn git")
        .code()
}

/// Pin that `rel` is untracked but not ignored, so a test of that case cannot
/// quietly become a second copy of the gitignore one. Only 1 passes: an error
/// is no answer.
fn assert_not_ignored(repo: &Path, rel: &str) {
    assert_eq!(
        check_ignore(repo, rel),
        Some(1),
        "{rel} must not be gitignored"
    );
}

/// Pin that `rel` is gitignored, so a test of an ignored file exercises one.
fn assert_ignored(repo: &Path, rel: &str) {
    assert_eq!(check_ignore(repo, rel), Some(0), "{rel} must be gitignored");
}

async fn key(dockerfile: &Path, args: &BTreeMap<String, String>, ctx: &Path) -> String {
    CacheKey::compute(dockerfile, args, ctx)
        .await
        .expect("CacheKey::compute")
}

async fn labeled_key(
    dockerfile: &Path,
    args: &BTreeMap<String, String>,
    ctx: &Path,
    labels: &BTreeMap<String, String>,
) -> String {
    CacheKey::compute_with_labels(dockerfile, args, ctx, labels)
        .await
        .expect("CacheKey::compute_with_labels")
}

/// The key a release before [`pairs_block`] computed: each pair a raw `key=value` line,
/// framed the Dockerfile as [`hash_dockerfile`] does now (#583) so this isolates escaping alone.
async fn unescaped_key(
    dockerfile: &Path,
    args: &BTreeMap<String, String>,
    ctx: &Path,
    labels: &BTreeMap<String, String>,
) -> String {
    let raw = |pairs: &BTreeMap<String, String>| {
        pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect::<String>()
    };
    let mut hasher = blake3::Hasher::new();
    let dockerfile_bytes = std::fs::read(dockerfile).expect("read Dockerfile");
    hasher.update(blake3::hash(&dockerfile_bytes).as_bytes());
    hasher.update(raw(args).as_bytes());
    if !labels.is_empty() {
        hasher.update(b"\n[outrig-labels]\n");
        hasher.update(raw(labels).as_bytes());
    }
    hash_context(ctx, &mut hasher, &mut Default::default())
        .await
        .expect("hash_context");
    hasher.finalize().to_hex().as_str()[..KEY_HEX_LEN].to_string()
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn same_inputs_same_key() {
    let a = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("hello.txt", "hi\n")]);
    let b = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("hello.txt", "hi\n")]);
    let args = BTreeMap::from([("FOO".to_string(), "bar".to_string())]);
    let ka = key(&a.path().join("Dockerfile"), &args, a.path()).await;
    let kb = key(&b.path().join("Dockerfile"), &args, b.path()).await;
    assert_eq!(ka, kb);
}

#[tokio::test]
async fn dockerfile_change_changes_key() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("file.txt", "x")]);
    let args = BTreeMap::new();
    let before = key(&ctx.path().join("Dockerfile"), &args, ctx.path()).await;

    std::fs::write(ctx.path().join("Dockerfile"), "FROM alpine:edge\n").unwrap();
    let after = key(&ctx.path().join("Dockerfile"), &args, ctx.path()).await;
    assert_ne!(before, after);
}

#[tokio::test]
async fn build_arg_change_changes_key() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let dockerfile = ctx.path().join("Dockerfile");

    let empty = BTreeMap::new();
    let with_arg = BTreeMap::from([("FOO".to_string(), "bar".to_string())]);
    let k_empty = key(&dockerfile, &empty, ctx.path()).await;
    let k_with = key(&dockerfile, &with_arg, ctx.path()).await;
    assert_ne!(k_empty, k_with);

    // Insertion order is irrelevant -- BTreeMap iterates in sorted key order.
    let mut a = BTreeMap::new();
    a.insert("A".to_string(), "1".to_string());
    a.insert("B".to_string(), "2".to_string());
    let mut b = BTreeMap::new();
    b.insert("B".to_string(), "2".to_string());
    b.insert("A".to_string(), "1".to_string());
    let ka = key(&dockerfile, &a, ctx.path()).await;
    let kb = key(&dockerfile, &b, ctx.path()).await;
    assert_eq!(ka, kb);
}

/// Before #583's fix, a Dockerfile's raw bytes were hashed directly into the Dockerfile's block,
/// with nothing to say where it ended and the resolved build-arg block began. A Dockerfile ending
/// `# A=1\n`, built with no build args, then fed the hasher the same bytes as one ending `# ` with
/// no trailing newline, built with `A=1` -- the two Dockerfiles and build-arg sets below -- so
/// long as the context the two builds share is the same, as it is here. `hash_dockerfile` now
/// hashes the Dockerfile to a fixed-width digest first, so no split of these bytes between the
/// Dockerfile and the build-arg block can make the two keys agree.
#[tokio::test]
async fn dockerfile_tail_cannot_spell_a_build_arg_the_dockerfile_does_not_take() {
    let ctx = make_ctx(&[("marker", "x\n")]);

    let no_arg_dockerfile = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        no_arg_dockerfile.path().join("Dockerfile"),
        "FROM alpine\nARG A\nRUN echo $A > /a\n# A=1\n",
    )
    .expect("write Dockerfile");

    let with_arg_dockerfile = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        with_arg_dockerfile.path().join("Dockerfile"),
        "FROM alpine\nARG A\nRUN echo $A > /a\n# ",
    )
    .expect("write Dockerfile");

    let k_no_arg = key(
        &no_arg_dockerfile.path().join("Dockerfile"),
        &BTreeMap::new(),
        ctx.path(),
    )
    .await;
    let k_with_arg = key(
        &with_arg_dockerfile.path().join("Dockerfile"),
        &map(&[("A", "1")]),
        ctx.path(),
    )
    .await;

    assert_ne!(k_no_arg, k_with_arg);
}

#[tokio::test]
async fn label_change_changes_key() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let labels_a = BTreeMap::from([("org.outrig.mcp".to_string(), "{}".to_string())]);
    let labels_b = BTreeMap::from([(
        "org.outrig.mcp".to_string(),
        r#"{"fs":["mcp-server-filesystem","/workspace"]}"#.to_string(),
    )]);

    let ka = CacheKey::compute_with_labels(&dockerfile, &args, ctx.path(), &labels_a)
        .await
        .expect("CacheKey::compute_with_labels");
    let kb = CacheKey::compute_with_labels(&dockerfile, &args, ctx.path(), &labels_b)
        .await
        .expect("CacheKey::compute_with_labels");

    assert_ne!(ka, kb);
}

/// buildah is handed `--build-arg A=1\nB=2` for one set and `--build-arg A=1 --build-arg B=2` for
/// the other, so the two must not share a tag. In the second case both sets hold a backslash, so
/// both are escaped and only the escaping keeps them apart.
#[tokio::test]
async fn a_newline_in_a_build_arg_value_is_not_a_second_build_arg() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let dockerfile = ctx.path().join("Dockerfile");
    let labels = map(&[("org.outrig.mcp", "{}")]);

    for (joined, b) in [("1\nB=2", "2"), ("1\nB=2\\", "2\\")] {
        let joined = map(&[("A", joined)]);
        let split = map(&[("A", "1"), ("B", b)]);

        assert_ne!(
            key(&dockerfile, &joined, ctx.path()).await,
            key(&dockerfile, &split, ctx.path()).await
        );
        assert_ne!(
            labeled_key(&dockerfile, &joined, ctx.path(), &labels).await,
            labeled_key(&dockerfile, &split, ctx.path(), &labels).await
        );
    }
}

/// The `[outrig-labels]` block is framed as the build args are.
#[tokio::test]
async fn a_newline_in_a_label_value_is_not_a_second_label() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();

    for (joined, b) in [("1\nb=2", "2"), ("1\nb=2\\", "2\\")] {
        assert_ne!(
            labeled_key(&dockerfile, &args, ctx.path(), &map(&[("a", joined)])).await,
            labeled_key(
                &dockerfile,
                &args,
                ctx.path(),
                &map(&[("a", "1"), ("b", b)])
            )
            .await
        );
    }
}

/// An escape spelled out in a value is a different value from the character it stands for, so a
/// fix that escaped the newline and left the backslash would hash two builds alike.
#[tokio::test]
async fn an_escape_spelled_out_is_not_the_character() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let dockerfile = ctx.path().join("Dockerfile");

    let mut keys = Vec::new();
    for value in ["1\nB=2", r"1\nB=2", r"1\\nB=2"] {
        keys.push(key(&dockerfile, &map(&[("A", value)]), ctx.path()).await);
    }
    keys.sort();
    keys.dedup();

    assert_eq!(keys.len(), 3, "a newline, `\\n`, and `\\\\n` key apart");
}

/// A build arg that spells the labels header must not read as the labels it stands in for. As
/// above, the second case holds a backslash on both sides.
#[tokio::test]
async fn a_build_arg_cannot_spell_the_labels_header() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let dockerfile = ctx.path().join("Dockerfile");

    for (spelled, b) in [
        ("1\n\n[outrig-labels]\nB=2", "2"),
        ("1\n\n[outrig-labels]\nB=2\\", "2\\"),
    ] {
        assert_ne!(
            key(&dockerfile, &map(&[("A", spelled)]), ctx.path()).await,
            labeled_key(
                &dockerfile,
                &map(&[("A", "1")]),
                ctx.path(),
                &map(&[("B", b)])
            )
            .await
        );
    }
}

/// What the key hashes, byte for byte: a tag built from plain pairs is the one it was before
/// escaping, so only a pair holding a backslash or a newline moves.
#[test]
fn pairs_block_keeps_plain_pairs_and_escapes_the_rest() {
    assert_eq!(pairs_block(&BTreeMap::new()), "");
    assert_eq!(
        pairs_block(&map(&[("A", "1"), ("B", "two words")])),
        "A=1\nB=two words\n"
    );
    assert_eq!(
        pairs_block(&map(&[("A\nB", "x\\y\nz")])),
        "A\\nB=x\\\\y\\nz\n"
    );
}

/// A pair with neither a backslash nor a newline keeps the key it had before escaping, so the
/// images built under it are still found.
#[tokio::test]
async fn plain_pairs_keep_the_key_they_had() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let dockerfile = ctx.path().join("Dockerfile");
    let args = map(&[("A", "1"), ("B", "two words")]);
    let labels = map(&[("org.outrig.mcp", "{}")]);

    assert_eq!(
        key(&dockerfile, &args, ctx.path()).await,
        unescaped_key(&dockerfile, &args, ctx.path(), &BTreeMap::new()).await
    );
    assert_eq!(
        labeled_key(&dockerfile, &args, ctx.path(), &labels).await,
        unescaped_key(&dockerfile, &args, ctx.path(), &labels).await
    );
}

/// The image store outlives an upgrade, and a cache probe asks only whether a tag exists. An
/// escaped newline is a backslash and an `n`, and an escaped backslash is two, which is what an
/// older release hashed for those characters. A pair that holds one must not take a key an older
/// release wrote, or a `${VAR}` that gains a newline reuses the image built for a literal `\n`.
#[tokio::test]
async fn an_escaped_pair_does_not_take_a_key_an_older_release_wrote() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let dockerfile = ctx.path().join("Dockerfile");

    // The build args and labels a value goes in: a build arg alone, a label alone, and a build arg
    // beside a label, which is how a repo-local build calls it.
    let placed = |value: &str| {
        [
            (map(&[("A", value)]), BTreeMap::new()),
            (BTreeMap::new(), map(&[("l", value)])),
            (map(&[("A", value)]), map(&[("org.outrig.mcp", "{}")])),
        ]
    };
    // Each escaped value spells one of the older values.
    let escaped = [r"x\y", "1\n2", r"1\n2"];
    let older = [r"x\y", r"x\\y", "1\n2", r"1\n2", r"1\\n2"];

    let mut older_keys = Vec::new();
    for value in older {
        for (args, labels) in placed(value) {
            older_keys.push(unescaped_key(&dockerfile, &args, ctx.path(), &labels).await);
        }
    }
    for value in escaped {
        for (args, labels) in placed(value) {
            let new = labeled_key(&dockerfile, &args, ctx.path(), &labels).await;
            assert!(!older_keys.contains(&new), "{value:?} took the key {new}");
        }
    }
}

#[tokio::test]
async fn context_file_change_changes_key() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("data.txt", "v1")]);
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;

    std::fs::write(ctx.path().join("data.txt"), "v2").unwrap();
    let after = key(&dockerfile, &args, ctx.path()).await;
    assert_ne!(before, after);
}

#[tokio::test]
async fn gitignored_file_does_not_affect_key_when_in_git() {
    let ctx_a = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        ("src/lib.rs", "// hi\n"),
        (".gitignore", "ignored.log\n"),
    ]);
    git_init(ctx_a.path());

    let ctx_b = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        ("src/lib.rs", "// hi\n"),
        (".gitignore", "ignored.log\n"),
    ]);
    git_init(ctx_b.path());
    std::fs::write(ctx_b.path().join("ignored.log"), "stray artifact\n").unwrap();

    let args = BTreeMap::new();
    let ka = key(&ctx_a.path().join("Dockerfile"), &args, ctx_a.path()).await;
    let kb = key(&ctx_b.path().join("Dockerfile"), &args, ctx_b.path()).await;
    assert_eq!(ka, kb, "untracked ignored file must not affect the key");

    // Force-add the previously-ignored file: now it's tracked, key must change.
    git(ctx_b.path(), &["add", "-f", "ignored.log"]);
    let kb2 = key(&ctx_b.path().join("Dockerfile"), &args, ctx_b.path()).await;
    assert_ne!(kb, kb2, "tracking a new file must change the key");
}

/// Where ignore rules exclude every file in a context -- the directory is
/// ignored, itself or through one above it, or every file in it is -- they
/// say nothing about which are build inputs, yet buildah is handed all of
/// them, so all of them count. A file tracked although a rule matches it, as a
/// force-added one is, is excluded all the same.
#[tokio::test]
async fn context_whose_every_file_is_ignored_keys_every_file() {
    // Where the rule lives, the rule, the context, and whether its
    // `Dockerfile` is force-added.
    for (rules, rule, ctx_rel, tracked) in [
        (".gitignore", "private/\n", "private/ctx", false),
        (".gitignore", "private/\n", "private/ctx", true),
        (".gitignore", "/ctx/\n", "ctx", false),
        (".git/info/exclude", "private/\n", "private/ctx", false),
        (".gitignore", "private/*\n", "private", false),
        (".gitignore", "private/*\n", "private", true),
        ("images/coding/.gitignore", "*\n", "images/coding", true),
    ] {
        let dockerfile_rel = format!("{ctx_rel}/Dockerfile");
        let helper_rel = format!("{ctx_rel}/helper.sh");
        let repo = make_ctx(&[
            (rules, rule),
            (&dockerfile_rel, "FROM scratch\nCOPY helper.sh /helper.sh\n"),
            (&helper_rel, "echo v1\n"),
        ]);
        git_init(repo.path());
        if tracked {
            git(repo.path(), &["add", "-f", &dockerfile_rel]);
            git(repo.path(), &["commit", "-q", "-m", "force-add"]);
        }
        assert_ignored(repo.path(), &helper_rel);

        let ctx = repo.path().join(ctx_rel);
        let dockerfile = ctx.join("Dockerfile");
        let args = BTreeMap::new();
        let before = key(&dockerfile, &args, &ctx).await;
        std::fs::write(ctx.join("helper.sh"), "echo v2\n").unwrap();
        assert_ne!(
            before,
            key(&dockerfile, &args, &ctx).await,
            "{rule:?} in {rules}, Dockerfile tracked {tracked}: an edit in {ctx_rel} must change the key"
        );
    }
}

/// Image tags are host-wide, so two checkouts of an ignored context share one
/// only while their files match.
#[tokio::test]
async fn ignored_contexts_share_a_key_only_while_their_files_match() {
    let checkout = || {
        let repo = make_ctx(&[
            (".gitignore", "private/\n"),
            (
                "private/ctx/Dockerfile",
                "FROM scratch\nCOPY helper.sh /helper.sh\n",
            ),
            ("private/ctx/helper.sh", "echo v1\n"),
        ]);
        git_init(repo.path());
        repo
    };
    let (a, b) = (checkout(), checkout());
    let (ctx_a, ctx_b) = (a.path().join("private/ctx"), b.path().join("private/ctx"));

    let args = BTreeMap::new();
    let ka = key(&ctx_a.join("Dockerfile"), &args, &ctx_a).await;
    assert_eq!(
        ka,
        key(&ctx_b.join("Dockerfile"), &args, &ctx_b).await,
        "identical ignored contexts must share a key"
    );

    std::fs::write(ctx_b.join("helper.sh"), "echo v2\n").unwrap();
    assert_ne!(
        ka,
        key(&ctx_b.join("Dockerfile"), &args, &ctx_b).await,
        "ignored contexts that differ in a file must not share a key"
    );
}

/// Ignore rules that admit any file in a context still filter it: ones that
/// ignore everything they do not name, and ones beside a file tracked although
/// a rule matches it.
#[tokio::test]
async fn rules_admitting_any_file_still_filter_the_context() {
    // The context's own `.gitignore`, and whether `keep.log` is force-added.
    for (rules, tracked) in [("*\n!.gitignore\n!Dockerfile\n", false), ("*.log\n", true)] {
        let repo = make_ctx(&[
            ("images/coding/.gitignore", rules),
            ("images/coding/Dockerfile", "FROM alpine\n"),
            ("images/coding/keep.log", "kept\n"),
        ]);
        git_init(repo.path());
        if tracked {
            git(repo.path(), &["add", "-f", "images/coding/keep.log"]);
            git(repo.path(), &["commit", "-q", "-m", "force-add"]);
        }
        let ctx = repo.path().join("images/coding");
        let dockerfile = ctx.join("Dockerfile");
        let args = BTreeMap::new();
        let before = key(&dockerfile, &args, &ctx).await;

        std::fs::write(ctx.join("out.log"), "build output\n").unwrap();
        assert_ignored(repo.path(), "images/coding/out.log");
        assert_eq!(
            before,
            key(&dockerfile, &args, &ctx).await,
            "{rules:?}, keep.log tracked {tracked}: a file the rules exclude must not count"
        );
    }
}

/// buildah is handed the whole context directory, so a file nobody has
/// committed yet is as much a build input as a tracked one.
#[tokio::test]
async fn untracked_nonignored_file_changes_key() {
    let ctx = make_ctx(&[(
        "Dockerfile",
        "FROM scratch\nCOPY generated.txt /generated.txt\n",
    )]);
    git_init(ctx.path());
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let absent = key(&dockerfile, &args, ctx.path()).await;

    std::fs::write(ctx.path().join("generated.txt"), "v1").unwrap();
    assert_not_ignored(ctx.path(), "generated.txt");
    let added = key(&dockerfile, &args, ctx.path()).await;
    assert_ne!(
        absent, added,
        "adding an untracked file must change the key"
    );

    std::fs::write(ctx.path().join("generated.txt"), "v2-different").unwrap();
    let edited = key(&dockerfile, &args, ctx.path()).await;
    assert_ne!(
        added, edited,
        "changing an untracked, non-ignored context file must change the key"
    );
}

/// A tracked file removed without `git rm` is still in the index, but not in
/// what buildah receives. It hashes as absent rather than failing the key.
#[tokio::test]
async fn deleted_tracked_file_is_skipped() {
    let a = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("gone.txt", "x")]);
    let b = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    git_init(a.path());
    git_init(b.path());
    std::fs::remove_file(a.path().join("gone.txt")).unwrap();

    let args = BTreeMap::new();
    let ka = key(&a.path().join("Dockerfile"), &args, a.path()).await;
    let kb = key(&b.path().join("Dockerfile"), &args, b.path()).await;
    assert_eq!(ka, kb, "the key follows the worktree, not the index");
}

/// `COPY` keeps names and permission bits, so a rename or a `chmod +x` on an
/// entrypoint changes the image and must change the key.
#[tokio::test]
async fn path_and_mode_are_part_of_the_key() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("entry.sh", "true\n")]);
    git_init(ctx.path());
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();

    let original = key(&dockerfile, &args, ctx.path()).await;
    std::fs::set_permissions(
        ctx.path().join("entry.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let executable = key(&dockerfile, &args, ctx.path()).await;
    assert_ne!(original, executable, "a mode change must change the key");

    std::fs::rename(ctx.path().join("entry.sh"), ctx.path().join("start.sh")).unwrap();
    let renamed = key(&dockerfile, &args, ctx.path()).await;
    assert_ne!(executable, renamed, "a rename must change the key");
}

/// A committed context for `COPY . /app`, with a tracked directory `conf` and
/// whatever else `files` adds.
fn copy_all_ctx(files: &[(&str, &str)]) -> tempfile::TempDir {
    let mut all = vec![
        ("Dockerfile", "FROM scratch\nCOPY . /app\n"),
        ("conf/app.conf", "x\n"),
    ];
    all.extend_from_slice(files);
    let ctx = make_ctx(&all);
    git_init(ctx.path());
    ctx
}

/// Flip the group-execute bit of `dir`, leaving its owner's access alone.
fn chmod_directory(dir: &Path) {
    let mode = std::fs::metadata(dir).unwrap().permissions().mode();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode ^ 0o010)).unwrap();
}

/// git tracks files, so it lists no empty directory, yet `COPY .` copies one.
#[tokio::test]
async fn an_empty_directory_changes_the_key() {
    let ctx = copy_all_ctx(&[]);
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;

    std::fs::create_dir(ctx.path().join("cache")).unwrap();
    assert_not_ignored(ctx.path(), "cache");
    assert_ne!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "an empty directory must change the key"
    );

    // `untracked/` is one entry to `ls-files --directory`, which says nothing
    // of what is inside.
    let untracked = ctx.path().join("untracked");
    std::fs::create_dir(&untracked).unwrap();
    std::fs::write(untracked.join("a.txt"), "a\n").unwrap();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::create_dir(untracked.join("empty")).unwrap();
    assert_ne!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "an empty directory inside an untracked directory must change the key"
    );
}

/// `COPY` keeps a directory's permission bits, which no git listing carries.
#[tokio::test]
async fn chmod_on_a_directory_changes_the_key() {
    let ctx = copy_all_ctx(&[]);
    std::fs::create_dir(ctx.path().join("empty")).unwrap();
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();

    // A directory of tracked files, an empty one, and the context itself.
    for rel in ["conf", "empty", ""] {
        let dir = ctx.path().join(rel);
        let before = key(&dockerfile, &args, ctx.path()).await;
        chmod_directory(&dir);
        assert_ne!(
            before,
            key(&dockerfile, &args, ctx.path()).await,
            "chmod on {rel:?} must change the key"
        );
    }
}

/// Where the rules exclude every file, the whole tree counts, and `COPY .`
/// still keeps the context directory's own mode.
#[tokio::test]
async fn chmod_on_an_ignored_context_changes_the_key() {
    let repo = make_ctx(&[
        (".gitignore", "private/\n"),
        ("private/ctx/Dockerfile", "FROM scratch\nCOPY . /app\n"),
    ]);
    git_init(repo.path());
    assert_ignored(repo.path(), "private/ctx/Dockerfile");
    let ctx = repo.path().join("private/ctx");
    let dockerfile = ctx.join("Dockerfile");
    let args = BTreeMap::new();

    let before = key(&dockerfile, &args, &ctx).await;
    chmod_directory(&ctx);
    assert_ne!(
        before,
        key(&dockerfile, &args, &ctx).await,
        "chmod on an ignored context directory must change the key"
    );
}

/// Ignore rules keep build output out of the key, directories included.
#[tokio::test]
async fn an_ignored_directory_does_not_count() {
    let ctx = copy_all_ctx(&[(".gitignore", "build/\ncache/\n")]);
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;

    std::fs::create_dir(ctx.path().join("cache")).unwrap();
    std::fs::create_dir_all(ctx.path().join("build/sub")).unwrap();
    std::fs::write(ctx.path().join("build/sub/out.o"), "artifact").unwrap();
    assert_ignored(ctx.path(), "cache");
    assert_ignored(ctx.path(), "build/sub");
    assert_eq!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "an ignored directory, empty or not, must not change the key"
    );

    chmod_directory(&ctx.path().join("cache"));
    chmod_directory(&ctx.path().join("build/sub"));
    assert_eq!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "chmod on an ignored directory must not change the key"
    );
}

/// Git's index can supply an ignore rule from a skip-worktree .gitignore
/// absent on disk. The directory exclusion must match ls-files even though
/// the worktree-only check-ignore probe cannot see that rule.
#[tokio::test]
async fn indexed_skip_worktree_ignore_excludes_directory_modes() {
    let ctx = copy_all_ctx(&[
        (".gitignore", "/build/\n/cache\\*/\n"),
        ("cache-one", "tracked"),
    ]);
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", ".gitignore"],
    );
    std::fs::remove_file(ctx.path().join(".gitignore")).unwrap();
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;

    let sub = ctx.path().join("build/sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("generated"), "first").unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    chmod_directory(&sub);
    std::fs::create_dir(sub.join("another")).unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);

    let literal = ctx.path().join("cache*");
    std::fs::create_dir(&literal).unwrap();
    std::fs::write(literal.join("output"), "generated").unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    chmod_directory(&literal);
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// The source-discovery query runs under the same -C directory as the
/// context listing, so a relative GIT_DIR remains anchored correctly.
#[tokio::test]
async fn relative_git_dir_does_not_break_ignore_source_discovery() {
    const FIXTURE: &str = "OUTRIG_RELATIVE_GIT_DIR_FIXTURE";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let ctx = Path::new(&root).join("ctx");
        let before = key(&ctx.join("Dockerfile"), &BTreeMap::new(), &ctx).await;
        chmod_directory(&ctx.join("build/sub"));
        assert_eq!(
            before,
            key(&ctx.join("Dockerfile"), &BTreeMap::new(), &ctx).await
        );
        return;
    }
    for missing in [false, true] {
        let repo = make_ctx(&[
            ("ctx/.gitignore", "/build/\n"),
            ("ctx/Dockerfile", "FROM scratch\n"),
        ]);
        git_init(repo.path());
        if missing {
            git(
                repo.path(),
                &["update-index", "--skip-worktree", "ctx/.gitignore"],
            );
            std::fs::remove_file(repo.path().join("ctx/.gitignore")).unwrap();
        }
        std::fs::create_dir_all(repo.path().join("ctx/build/sub")).unwrap();
        std::fs::write(repo.path().join("ctx/build/sub/output"), "ignored").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "image::image_cache_tests::relative_git_dir_does_not_break_ignore_source_discovery",
            ])
            .env(FIXTURE, repo.path())
            .env("GIT_DIR", "../.git")
            .env("GIT_WORK_TREE", repo.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "missing: {missing}, stdout: {}, stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Synthetic source-discovery pathspecs must ignore inherited pathspec modes.
#[tokio::test]
async fn inherited_pathspec_modes_do_not_hide_indexed_ignore_sources() {
    const FIXTURE: &str = "OUTRIG_PATHSPEC_MODE_FIXTURE";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let ctx = Path::new(&root).join("ctx");
        let before = key(&ctx.join("Dockerfile"), &BTreeMap::new(), &ctx).await;
        chmod_directory(&ctx.join("build/sub"));
        assert_eq!(
            before,
            key(&ctx.join("Dockerfile"), &BTreeMap::new(), &ctx).await
        );
        return;
    }
    for mode in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
    ] {
        let repo = make_ctx(&[
            ("ctx/.gitignore", "/build/\n"),
            ("ctx/Dockerfile", "FROM scratch\n"),
        ]);
        git_init(repo.path());
        git(
            repo.path(),
            &["update-index", "--skip-worktree", "ctx/.gitignore"],
        );
        std::fs::remove_file(repo.path().join("ctx/.gitignore")).unwrap();
        std::fs::create_dir_all(repo.path().join("ctx/build/sub")).unwrap();
        std::fs::write(repo.path().join("ctx/build/sub/output"), "ignored").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "image::image_cache_tests::inherited_pathspec_modes_do_not_hide_indexed_ignore_sources"])
            .env(FIXTURE, repo.path())
            .env(mode, "1")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{mode}: stdout: {}, stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// A scratch index must not use the repository's split-index settings:
/// expiry of its new shared base could remove the active index's base.
#[tokio::test]
async fn ignore_classification_does_not_expire_the_active_split_index() {
    let ctx = copy_all_ctx(&[(".gitignore", "/build/\n")]);
    git(ctx.path(), &["config", "core.splitIndex", "true"]);
    git(
        ctx.path(),
        &["config", "splitIndex.sharedIndexExpire", "now"],
    );
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", ".gitignore"],
    );
    git(ctx.path(), &["update-index", "--split-index"]);
    std::fs::remove_file(ctx.path().join(".gitignore")).unwrap();
    std::fs::create_dir(ctx.path().join("build")).unwrap();
    let dockerfile = ctx.path().join("Dockerfile");
    key(&dockerfile, &BTreeMap::new(), ctx.path()).await;
    let listing = Command::new("git")
        .current_dir(ctx.path())
        .args(["ls-files", "--cached"])
        .output()
        .unwrap();
    assert!(
        listing.status.success(),
        "{}",
        String::from_utf8_lossy(&listing.stderr)
    );
    assert!(String::from_utf8_lossy(&listing.stdout).contains("Dockerfile"));
}

/// A missing indexed ignore file can negate an info/exclude directory rule.
/// Using the two sources together must retain the parent while still omitting
/// its ignored children; unioning a no-index answer would drop the parent.
#[tokio::test]
async fn indexed_negation_keeps_parent_of_ignored_children() {
    let ctx = copy_all_ctx(&[(".gitignore", "!/keep/\n/keep/*\n")]);
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", ".gitignore"],
    );
    std::fs::remove_file(ctx.path().join(".gitignore")).unwrap();
    std::fs::write(ctx.path().join(".git/info/exclude"), "/keep/\n").unwrap();
    let keep = ctx.path().join("keep");
    std::fs::create_dir(&keep).unwrap();
    let dockerfile = ctx.path().join("Dockerfile");
    let before = key(&dockerfile, &BTreeMap::new(), ctx.path()).await;
    std::fs::create_dir(keep.join("child")).unwrap();
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
    chmod_directory(&keep);
    assert_ne!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
}

/// Thousands of tracked paths must not be re-matched for every unignored
/// parent that contains only ignored children. Ordinary on-disk rules need
/// no temporary index at all, even when many parents remain after a walk.
#[tokio::test]
async fn many_unignored_parents_do_not_query_the_full_index_per_directory() {
    use std::io::Write as _;
    let ctx = copy_all_ctx(&[(".gitignore", "/parents/*/artifact/\n")]);
    let oid = Command::new("git")
        .current_dir(ctx.path())
        .args(["hash-object", "-w", "Dockerfile"])
        .output()
        .unwrap();
    assert!(oid.status.success());
    let oid = String::from_utf8(oid.stdout).unwrap();
    let oid = oid.trim();
    let mut index = Command::new("git")
        .current_dir(ctx.path())
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = index.stdin.take().unwrap();
        for i in 0..2_000 {
            writeln!(stdin, "100644 {oid} 0\ttracked/entry-{i:05}").unwrap();
        }
    }
    assert!(index.wait().unwrap().success());
    assert!(
        super::missing_ignore_sources(ctx.path(), &[b"parents".to_vec()])
            .await
            .unwrap()
            .is_none()
    );
    let parents = ctx.path().join("parents");
    for i in 0..80 {
        std::fs::create_dir_all(parents.join(format!("dir-{i}"))).unwrap();
    }
    let dockerfile = ctx.path().join("Dockerfile");
    let before = key(&dockerfile, &BTreeMap::new(), ctx.path()).await;
    for i in 0..80 {
        std::fs::create_dir_all(parents.join(format!("dir-{i}/artifact"))).unwrap();
    }
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
}

/// Even the root ignore source in a sparse index matches a literal
/// wildcard-looking directory as a tracked pathspec. Evaluate the exact
/// directory against the complete rule set without any indexed-path gate.
#[tokio::test]
async fn missing_root_ignore_does_not_hide_literal_dot_directories() {
    let ctx = copy_all_ctx(&[(".gitignore", "/.\\*/\n/.gitignore\\*/\n")]);
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", ".gitignore"],
    );
    std::fs::remove_file(ctx.path().join(".gitignore")).unwrap();
    let dockerfile = ctx.path().join("Dockerfile");
    let before = key(&dockerfile, &BTreeMap::new(), ctx.path()).await;
    for name in [".*", ".gitignore*"] {
        let literal = ctx.path().join(name);
        std::fs::create_dir(&literal).unwrap();
        std::fs::write(literal.join("output"), "generated").unwrap();
        let sources = super::missing_ignore_sources(ctx.path(), &[name.as_bytes().to_vec()])
            .await
            .unwrap()
            .unwrap();
        assert!(
            super::check_literal_path(ctx.path(), &sources, name.as_bytes(), true)
                .await
                .unwrap(),
            "{name}"
        );
        assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
        chmod_directory(&literal);
        assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
    }
}

/// A directory-shaped .gitignore is not a readable rule source. A relative
/// excludes file must still resolve in the original worktree when we query a
/// literal glob-looking name from a disposable one.
#[tokio::test]
async fn literal_directory_uses_original_relative_excludes_with_nonregular_ignore_file() {
    let ctx = copy_all_ctx(&[
        ("foo/.gitignore", "other\n"),
        ("relative.rules", "/star\\*/\n"),
    ]);
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", "foo/.gitignore"],
    );
    std::fs::remove_file(ctx.path().join("foo/.gitignore")).unwrap();
    std::fs::create_dir(ctx.path().join(".gitignore")).unwrap();
    git(
        ctx.path(),
        &["config", "core.excludesFile", "relative.rules"],
    );
    let dockerfile = ctx.path().join("Dockerfile");
    let before = key(&dockerfile, &BTreeMap::new(), ctx.path()).await;
    let literal = ctx.path().join("star*");
    std::fs::create_dir(&literal).unwrap();
    std::fs::write(literal.join("output"), "generated").unwrap();
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
    chmod_directory(&literal);
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
}

/// Git ignores a symlinked .gitignore rather than following its target; when
/// the skip-worktree index holds the rules, the indexed blob still applies.
#[tokio::test]
async fn literal_directory_uses_indexed_rules_behind_symlinked_ignore_file() {
    let ctx = copy_all_ctx(&[(".gitignore", "/star\\*/\n")]);
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", ".gitignore"],
    );
    std::fs::remove_file(ctx.path().join(".gitignore")).unwrap();
    let pipe = ctx.path().join("pipe");
    let status = Command::new("mkfifo").arg(&pipe).status().unwrap();
    assert!(status.success());
    std::os::unix::fs::symlink("pipe", ctx.path().join(".gitignore")).unwrap();
    let dockerfile = ctx.path().join("Dockerfile");
    let before = key(&dockerfile, &BTreeMap::new(), ctx.path()).await;
    let literal = ctx.path().join("star*");
    std::fs::create_dir(&literal).unwrap();
    std::fs::write(literal.join("output"), "generated").unwrap();
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
}

/// Ignore sources outside the context's candidate ancestors must not be
/// statted. An inaccessible indexed sibling cannot affect an ignored build
/// output directory inside a readable subcontext.
#[tokio::test]
async fn unrelated_inaccessible_skip_worktree_ignore_does_not_abort_subcontext_key() {
    for blocked_is_file in [false, true] {
        let repo = make_ctx(&[
            ("ctx/Dockerfile", "FROM scratch\n"),
            ("ctx/.gitignore", "/build/\n"),
            ("blocked/.gitignore", "irrelevant\n"),
        ]);
        git_init(repo.path());
        git(
            repo.path(),
            &["update-index", "--skip-worktree", "blocked/.gitignore"],
        );
        std::fs::remove_file(repo.path().join("blocked/.gitignore")).unwrap();
        let blocked = repo.path().join("blocked");
        if blocked_is_file {
            std::fs::remove_dir(&blocked).unwrap();
            std::fs::write(&blocked, "not a directory").unwrap();
        } else {
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let context = repo.path().join("ctx");
        let output = context.join("build/sub");
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(output.join("generated"), "ignored").unwrap();
        let dockerfile = context.join("Dockerfile");
        let before = key(&dockerfile, &BTreeMap::new(), &context).await;
        chmod_directory(&output);
        assert_eq!(before, key(&dockerfile, &BTreeMap::new(), &context).await);
        if !blocked_is_file {
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}

/// Git warns and ignores an unreadable ancestor .gitignore while still
/// accepting a subdirectory context; our disposable copy must do the same.
#[tokio::test]
async fn unreadable_ancestor_ignore_does_not_abort_literal_directory_key() {
    let ctx = make_ctx(&[
        (".gitignore", "unused\n"),
        ("ctx/Dockerfile", "FROM scratch\n"),
        ("other/.gitignore", "other\n"),
    ]);
    git_init(ctx.path());
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", "other/.gitignore"],
    );
    std::fs::remove_file(ctx.path().join("other/.gitignore")).unwrap();
    std::fs::write(ctx.path().join(".git/info/exclude"), "star\\*/\n").unwrap();
    std::fs::set_permissions(
        ctx.path().join(".gitignore"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let context = ctx.path().join("ctx");
    let literal = context.join("star*");
    std::fs::create_dir(&literal).unwrap();
    std::fs::write(literal.join("output"), "generated").unwrap();
    let dockerfile = context.join("Dockerfile");
    let before = key(&dockerfile, &BTreeMap::new(), &context).await;
    chmod_directory(&literal);
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), &context).await);
}

/// The temporary worktree must use the same effective excludes source as
/// the original Git listing, even when global config paths are relative or
/// GIT_CONFIG redirects only `git config` to an unrelated alternate file.
#[tokio::test]
async fn literal_directory_preserves_global_and_alternate_config_routing() {
    const FIXTURE: &str = "OUTRIG_LITERAL_CONFIG_FIXTURE";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let ctx = Path::new(&root).join("ctx");
        let before = key(&ctx.join("Dockerfile"), &BTreeMap::new(), &ctx).await;
        chmod_directory(&ctx.join("star*"));
        assert_eq!(
            before,
            key(&ctx.join("Dockerfile"), &BTreeMap::new(), &ctx).await
        );
        return;
    }
    for variable in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG"] {
        let repo = make_ctx(&[
            ("ctx/Dockerfile", "FROM scratch\n"),
            ("other/.gitignore", "x\n"),
        ]);
        git_init(repo.path());
        git(
            repo.path(),
            &["update-index", "--skip-worktree", "other/.gitignore"],
        );
        std::fs::remove_file(repo.path().join("other/.gitignore")).unwrap();
        std::fs::write(repo.path().join("relative.rules"), "star\\*/\n").unwrap();
        std::fs::write(
            repo.path().join("cfg"),
            "[core]\nexcludesFile = relative.rules\n",
        )
        .unwrap();
        std::fs::write(
            repo.path().join("ctx/cfg"),
            "[core]\nexcludesFile = absent.rules\n",
        )
        .unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "image::image_cache_tests::literal_directory_preserves_global_and_alternate_config_routing"])
            .env(FIXTURE, repo.path());
        if variable != "GIT_CONFIG" {
            cmd.env(variable, "cfg");
        } else {
            git(
                repo.path(),
                &["config", "core.excludesFile", "relative.rules"],
            );
            std::fs::write(repo.path().join("alternate"), "").unwrap();
            cmd.env("GIT_CONFIG", repo.path().join("alternate"));
        }
        let literal = repo.path().join("ctx/star*");
        std::fs::create_dir(&literal).unwrap();
        std::fs::write(literal.join("output"), "generated").unwrap();
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{variable}: stdout: {}, stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// The literal-name route must check the directory itself, not append a
/// slash: a child-only rule would otherwise swallow a negated parent.
#[tokio::test]
async fn missing_ignore_negation_retains_literal_wildcard_parent() {
    let ctx = copy_all_ctx(&[(".gitignore", "!/keep\\*/\n/keep\\*/*\n")]);
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", ".gitignore"],
    );
    std::fs::remove_file(ctx.path().join(".gitignore")).unwrap();
    std::fs::write(ctx.path().join(".git/info/exclude"), "/keep\\*/\n").unwrap();
    let parent = ctx.path().join("keep*");
    std::fs::create_dir(&parent).unwrap();
    let dockerfile = ctx.path().join("Dockerfile");
    let before = key(&dockerfile, &BTreeMap::new(), ctx.path()).await;
    std::fs::create_dir(parent.join("child")).unwrap();
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
    chmod_directory(&parent);
    assert_ne!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
}

/// A missing nested ignore source can itself match a literal directory's
/// wildcard-looking pathspec. Its rules cannot affect a sibling directory.
#[tokio::test]
async fn missing_nested_ignore_does_not_hide_literal_sibling_directory() {
    let ctx = copy_all_ctx(&[(".gitignore", "/foo\\*/\n"), ("foo/.gitignore", "out\n")]);
    git(
        ctx.path(),
        &["update-index", "--skip-worktree", "foo/.gitignore"],
    );
    std::fs::remove_file(ctx.path().join("foo/.gitignore")).unwrap();
    let dockerfile = ctx.path().join("Dockerfile");
    let before = key(&dockerfile, &BTreeMap::new(), ctx.path()).await;
    let literal = ctx.path().join("foo*");
    std::fs::create_dir(&literal).unwrap();
    std::fs::write(literal.join("output"), "generated").unwrap();
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
    chmod_directory(&literal);
    assert_eq!(before, key(&dockerfile, &BTreeMap::new(), ctx.path()).await);
}

/// The index-backed fallback must not undo the no-index answer when a
/// tracked filename matches a literal ignored directory name as a glob.
#[tokio::test]
async fn indexed_probe_does_not_hide_a_literal_ignored_directory() {
    let ctx = copy_all_ctx(&[(".gitignore", "/cache\\*/\n"), ("cache-one", "tracked")]);
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    let literal = ctx.path().join("cache*");
    std::fs::create_dir(&literal).unwrap();
    std::fs::write(literal.join("output"), "generated").unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    chmod_directory(&literal);
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// #1002: git reports an unignored directory as ignored when all its
/// children match a rule. The directory stays in the key; its children do not.
#[tokio::test]
async fn ignored_children_do_not_remove_their_unignored_parent_from_the_key() {
    let ctx = copy_all_ctx(&[(".gitignore", "/sessions/*\n")]);
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let sessions = ctx.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    assert_not_ignored(ctx.path(), "sessions");
    let before = key(&dockerfile, &args, ctx.path()).await;
    let cfg = build_cfg(ctx.path());
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .unwrap();

    let child = sessions.join("auto123");
    std::fs::create_dir(&child).unwrap();
    std::fs::write(child.join("session.json"), "one").unwrap();
    assert_ignored(ctx.path(), "sessions/auto123");
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    key_before_build("coding", &cfg, Path::new(""), &BTreeMap::new(), &tag)
        .await
        .expect("an ignored auto session must not invalidate the pre-build rehash");
    std::fs::write(child.join("session.json"), "two").unwrap();
    chmod_directory(&child);
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);

    chmod_directory(&sessions);
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// A nested repository is walked by its own pass, under its own rules; the
/// outer one leaves it alone.
#[tokio::test]
async fn an_empty_directory_in_a_nested_repository_changes_the_key() {
    let ctx = copy_all_ctx(&[]);
    let lib = ctx.path().join("vendor/lib");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(lib.join("lib.txt"), "v1").unwrap();
    git_init(&lib);

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::create_dir(lib.join("cache")).unwrap();
    assert_ne!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "an empty directory inside a nested repository must change the key"
    );
}

/// git warns about a directory it cannot look into and carries on, and so must
/// the key: a root-owned volume in a context does not stop a build that worked.
/// Mode 0o000 cannot be opened; 0o644 can be listed, but nothing in it can be
/// reached, a subdirectory included.
#[tokio::test]
async fn an_inaccessible_directory_does_not_fail_the_key() {
    for mode in [0o000, 0o644] {
        let ctx = copy_all_ctx(&[]);
        let locked = ctx.path().join("locked");
        std::fs::create_dir_all(locked.join("sub")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
        if std::fs::symlink_metadata(locked.join("sub")).is_ok() {
            eprintln!("skipping: permissions are not enforced for this user");
            return;
        }

        let dockerfile = ctx.path().join("Dockerfile");
        let result = CacheKey::compute(&dockerfile, &BTreeMap::new(), ctx.path()).await;

        // So the tempdir can clean up, whatever the result.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap_or_else(|err| panic!("mode {mode:o} must not fail the key: {err}"));
    }
}

#[tokio::test]
async fn subdirectory_context_hashes_its_own_files() {
    let repo = make_ctx(&[
        ("outside.txt", "o"),
        ("images/coding/Dockerfile", "FROM alpine\n"),
        ("images/coding/tracked.txt", "t"),
    ]);
    git_init(repo.path());
    let ctx = repo.path().join("images/coding");
    std::fs::write(ctx.join("untracked.txt"), "v1").unwrap();
    let dockerfile = ctx.join("Dockerfile");
    let args = BTreeMap::new();

    let before = key(&dockerfile, &args, &ctx).await;
    std::fs::write(repo.path().join("outside.txt"), "changed").unwrap();
    std::fs::write(repo.path().join("stray.txt"), "new").unwrap();
    assert_eq!(
        before,
        key(&dockerfile, &args, &ctx).await,
        "files outside the context must not affect the key"
    );

    std::fs::write(ctx.join("untracked.txt"), "v2").unwrap();
    assert_ne!(
        before,
        key(&dockerfile, &args, &ctx).await,
        "an untracked file inside a subdirectory context must count"
    );
}

/// git lists an untracked nested repository as one `dir/` entry. It is hashed
/// by the same rule, in its own repository, so its own `.gitignore` applies.
#[tokio::test]
async fn nested_repo_in_context_is_hashed() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    // The outer commit comes first: `add -A` over an existing nested
    // repository would record it as a gitlink instead of leaving it untracked.
    git_init(ctx.path());
    let lib = ctx.path().join("vendor/lib");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(lib.join("lib.txt"), "v1").unwrap();
    std::fs::write(lib.join(".gitignore"), "build/\n").unwrap();
    git_init(&lib);

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;

    std::fs::create_dir_all(lib.join("build")).unwrap();
    std::fs::write(lib.join("build/out.o"), "artifact").unwrap();
    assert_eq!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "a file the nested repository ignores must not count"
    );

    std::fs::write(lib.join("lib.txt"), "v2").unwrap();
    assert_ne!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "an edit inside a nested repository must change the key"
    );
}

/// An uninitialized submodule is a gitlink over a directory git does not treat
/// as a repository -- no `.git`, or one git rejects, which it looks past to
/// the enclosing repository. Whatever is in that directory reaches buildah,
/// so it counts.
#[tokio::test]
async fn uninitialized_submodule_is_hashed() {
    for marker in ["none", "empty .git directory", "dangling .git link"] {
        let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
        git_init(ctx.path());
        git(
            ctx.path(),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,0123456789abcdef0123456789abcdef01234567,sub",
            ],
        );
        let sub = ctx.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        match marker {
            "empty .git directory" => std::fs::create_dir(sub.join(".git")).unwrap(),
            "dangling .git link" => {
                std::os::unix::fs::symlink("missing", sub.join(".git")).unwrap()
            }
            _ => {}
        }

        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();
        let before = key(&dockerfile, &args, ctx.path()).await;
        std::fs::write(sub.join("stray.txt"), "x").unwrap();
        assert_ne!(
            before,
            key(&dockerfile, &args, ctx.path()).await,
            "{marker}: a file inside the submodule directory must change the key"
        );
    }
}

/// `COPY <link> <dest>` copies what the link points at, resolved with the
/// context as `/`: an absolute target and a `..` past the top both stay
/// inside it. That may be a file or a whole directory git never lists, like
/// the refs under `.git`.
#[tokio::test]
async fn symlink_keys_what_it_resolves_to() {
    for target in [
        ".git/refs/heads/main",
        "/.git/refs/heads/main",
        "../../.git/refs/heads/main",
        ".git/refs",
        "/.git/refs/heads",
    ] {
        let ctx = make_ctx(&[("Dockerfile", "FROM scratch\nCOPY revision /revision\n")]);
        git_init(ctx.path());
        std::os::unix::fs::symlink(target, ctx.path().join("revision")).unwrap();

        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();
        let before = key(&dockerfile, &args, ctx.path()).await;
        git(ctx.path(), &["commit", "-q", "--allow-empty", "-m", "next"]);
        assert_ne!(
            before,
            key(&dockerfile, &args, ctx.path()).await,
            "moving the ref that `revision -> {target}` copies must change the key"
        );
    }
}

/// `COPY <link> <dest>` keeps the permission bits of the file it copies, and
/// that file is not otherwise in the key when git does not list it.
#[tokio::test]
async fn symlink_keys_the_mode_of_what_it_resolves_to() {
    let ctx = make_ctx(&[("Dockerfile", "FROM scratch\nCOPY cfg /cfg\n")]);
    git_init(ctx.path());
    let stamp = ctx.path().join(".git/stamp");
    std::fs::write(&stamp, "x").unwrap();
    std::fs::set_permissions(&stamp, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::os::unix::fs::symlink(".git/stamp", ctx.path().join("cfg")).unwrap();

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::set_permissions(&stamp, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_ne!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "a mode change on the file a link resolves to must change the key"
    );
}

/// buildah resolves every `COPY` source against the build context, so a link
/// inside a nested repository resolves there too, not in the nested root.
#[tokio::test]
async fn symlink_in_a_nested_repo_resolves_against_the_context() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    git_init(ctx.path());
    let lib = ctx.path().join("vendor/lib");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(lib.join("lib.txt"), "v1").unwrap();
    git_init(&lib);
    std::os::unix::fs::symlink("/.git/refs/heads/main", lib.join("revision")).unwrap();

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    git(ctx.path(), &["commit", "-q", "--allow-empty", "-m", "next"]);
    assert_ne!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "moving the context's own ref must change the key"
    );
}

/// A link inside a tree another link copies is followed too: `COPY
/// meta/selected` resolves both links, and lands on a file git never lists.
#[tokio::test]
async fn symlink_inside_a_linked_directory_keys_what_it_resolves_to() {
    let ctx = make_ctx(&[("Dockerfile", "FROM scratch\nCOPY meta/selected /selected\n")]);
    git_init(ctx.path());
    let buildmeta = ctx.path().join(".git/buildmeta");
    std::fs::create_dir(&buildmeta).unwrap();
    std::fs::write(ctx.path().join(".git/stamp"), "v1").unwrap();
    std::os::unix::fs::symlink("/.git/stamp", buildmeta.join("selected")).unwrap();
    std::os::unix::fs::symlink(".git/buildmeta", ctx.path().join("meta")).unwrap();

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(ctx.path().join(".git/stamp"), "v2").unwrap();
    assert_ne!(
        before,
        key(&dockerfile, &args, ctx.path()).await,
        "an edit to the file a nested link resolves to must change the key"
    );
}

/// Nested links under a directory alias resolve relative to the alias for
/// COPY, but their physical parent can select a different ignored file.
#[tokio::test]
async fn linked_directory_nested_relative_link_keys_both_routes() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY meta/selected /selected\n"),
        (".gitignore", "/real/\n/x\n"),
        ("x", "alias-v1"),
        ("real/x", "physical-v1"),
        ("real/sub/.keep", ""),
    ]);
    std::os::unix::fs::symlink("real/sub", ctx.path().join("meta")).unwrap();
    std::os::unix::fs::symlink("../x", ctx.path().join("real/sub/selected")).unwrap();
    git_init(ctx.path());

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    let mut tree = TreeHasher::new(ctx.path());
    tree.listed(Path::new("meta")).unwrap();
    for path in ["x", "real/x", "meta", "real/sub/selected"] {
        assert!(
            tree.stamps.walked.contains_key(&ctx.path().join(path)),
            "{path}"
        );
    }
    std::fs::write(ctx.path().join("x"), "alias-v2").unwrap();
    let alias_changed = key(&dockerfile, &args, ctx.path()).await;
    assert_ne!(before, alias_changed);
    std::fs::write(ctx.path().join("real/x"), "physical-v2").unwrap();
    assert_ne!(alias_changed, key(&dockerfile, &args, ctx.path()).await);
}

/// An alias used as a parent follows its target physically before `..`.
/// The selected link bytes must come from that directory, not its terminal
/// COPY interpretation, and its relative target must retain the alias route.
#[tokio::test]
async fn intermediate_directory_alias_keys_and_stamps_nested_link() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY meta/selected /selected\n"),
        (".gitignore", "/real/\n/a\n/b\n"),
        ("a", "terminal-v1"),
        ("b", "intermediate-v1"),
        ("real/logical/.keep", ""),
        ("real/actual/logical/.keep", ""),
        ("real/actual/sub/.keep", ""),
    ]);
    for (target, link) in [
        ("real/dir/../logical", "meta"),
        ("actual/sub", "real/dir"),
        ("../a", "real/logical/selected"),
        ("../b", "real/actual/logical/selected"),
    ] {
        std::os::unix::fs::symlink(target, ctx.path().join(link)).unwrap();
    }
    git_init(ctx.path());

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(ctx.path().join("b"), "intermediate-v2").unwrap();
    let changed = key(&dockerfile, &args, ctx.path()).await;
    assert_ne!(before, changed);
    std::fs::write(ctx.path().join("a"), "terminal-v2").unwrap();
    assert_ne!(changed, key(&dockerfile, &args, ctx.path()).await);

    let mut tree = TreeHasher::new(ctx.path());
    tree.listed(Path::new("meta")).unwrap();
    for rel in [
        "a",
        "b",
        "real/dir",
        "real/actual/sub",
        "real/actual/logical",
        "real/actual/logical/selected",
    ] {
        assert!(
            tree.stamps.walked.contains_key(&ctx.path().join(rel)),
            "{rel}"
        );
    }

    let cfg = build_cfg(ctx.path());
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .unwrap();
    let no_args = BTreeMap::new();
    let stamped = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
        .await
        .unwrap();
    std::thread::sleep(TIMESTAMP_TICK);
    std::fs::write(ctx.path().join("b"), "temporary").unwrap();
    std::fs::write(ctx.path().join("b"), "intermediate-v2").unwrap();
    assert_eq!(
        tag,
        compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .unwrap()
    );
    assert!(matches!(
        ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &stamped).await,
        Err(OutrigError::BuildContextChanged { .. })
    ));
}

/// A directory alias can be useful only as an intermediate component:
/// terminal resolution may be missing altogether. Exercise both absolute
/// context-rooted targets and links encountered through an outer alias.
#[tokio::test]
async fn intermediate_directory_alias_without_terminal_directory() {
    for routed in [false, true] {
        let ctx = make_ctx(&[
            (
                "Dockerfile",
                "FROM scratch\nCOPY outer/meta/selected /selected\n",
            ),
            (".gitignore", "/hidden/\n/b\n"),
            ("b", "copied-v1"),
            ("hidden/sub/.keep", ""),
            ("hidden/actual/logical/.keep", ""),
            ("hidden/actual/sub/.keep", ""),
        ]);
        std::os::unix::fs::symlink("actual/sub", ctx.path().join("hidden/dir")).unwrap();
        std::os::unix::fs::symlink("../../b", ctx.path().join("hidden/actual/logical/selected"))
            .unwrap();
        if routed {
            std::os::unix::fs::symlink("hidden/sub", ctx.path().join("outer")).unwrap();
            std::os::unix::fs::symlink(
                "/hidden/dir/../logical",
                ctx.path().join("hidden/sub/meta"),
            )
            .unwrap();
        } else {
            std::fs::create_dir(ctx.path().join("outer")).unwrap();
            std::os::unix::fs::symlink("../hidden/dir/../logical", ctx.path().join("outer/meta"))
                .unwrap();
        }
        git_init(ctx.path());
        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();
        let before = key(&dockerfile, &args, ctx.path()).await;
        std::fs::write(ctx.path().join("b"), "copied-v2").unwrap();
        assert_ne!(
            before,
            key(&dockerfile, &args, ctx.path()).await,
            "routed={routed}"
        );
    }
}

/// Session admission must cover the optional directory walk before session
/// metadata changes the key. Nested links must keep the written COPY route.
#[tokio::test]
async fn intermediate_alias_session_paths_are_refused() {
    for nested in [false, true] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM scratch\nCOPY meta /out\n"),
            (".gitignore", "/real/\n/sessions/\n"),
            ("real/logical/keep", "terminal"),
            ("real/actual/sub/keep", ""),
            ("real/actual/logical/keep", "intermediate"),
        ]);
        std::os::unix::fs::symlink("actual/sub", ctx.path().join("real/dir")).unwrap();
        std::os::unix::fs::symlink("real/dir/../logical", ctx.path().join("meta")).unwrap();
        if nested {
            std::os::unix::fs::symlink(
                "../sessions",
                ctx.path().join("real/actual/logical/selected"),
            )
            .unwrap();
        }
        git_init(ctx.path());
        let root = std::fs::canonicalize(ctx.path()).unwrap();
        let dir = root.join(if nested {
            "sessions/new"
        } else {
            "real/actual/logical/new"
        });
        let cfg = session_dir_test_cfg(&root);
        let result =
            refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir).await;
        assert!(
            matches!(result,
                Err(OutrigError::SessionPathViaSymlinkInBuildContext { link, .. })
                if link == root.join("meta")
            ),
            "nested={nested}"
        );
        assert!(!dir.exists(), "probe must undo temporary directories");

        let entry = dir.join("registry-entry");
        assert!(
            super::refuse_session_registry_entry_in_build_context(
                "tool",
                &cfg,
                Path::new("/"),
                &entry,
                &entry
            )
            .await
            .is_err(),
            "registry entry, nested={nested}"
        );
    }
}

/// Buildah can COPY only the terminal directory, so an inaccessible optional
/// intermediate directory that cannot be searched must not abort the key.
/// Changing its permissions must still change the key or invalidate the stamps.
#[tokio::test]
async fn intermediate_alias_unreadable_directory_is_stamped() {
    for (mode, routed) in [(0o000, false), (0o400, false), (0o000, true)] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM scratch\nCOPY meta /out\n"),
            (".gitignore", "/real/\n/sessions/\n"),
            ("real/logical/keep", "terminal"),
            ("real/holder/keep", ""),
            ("real/actual/sub/keep", ""),
            ("real/actual/logical/payload", "optional"),
        ]);
        std::os::unix::fs::symlink("actual/sub", ctx.path().join("real/dir")).unwrap();
        if routed {
            std::os::unix::fs::symlink("real/holder", ctx.path().join("meta")).unwrap();
            std::os::unix::fs::symlink(
                "/real/dir/../logical",
                ctx.path().join("real/holder/alias"),
            )
            .unwrap();
        } else {
            std::os::unix::fs::symlink("real/dir/../logical", ctx.path().join("meta")).unwrap();
        }
        git_init(ctx.path());
        let locked = ctx.path().join("real/actual/logical");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
        let denied = match std::fs::read_dir(&locked) {
            Err(err) => err.kind() == std::io::ErrorKind::PermissionDenied,
            Ok(_) => std::fs::symlink_metadata(locked.join("payload"))
                .is_err_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied),
        };
        if !denied {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!("skipping: permissions are not enforced for this user");
            return;
        }
        // Restore permissions even if an assertion fails, for tempdir cleanup.
        struct Unlock(std::path::PathBuf);
        impl Drop for Unlock {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _unlock = Unlock(locked.clone());
        let cfg = build_cfg(ctx.path());
        let args = BTreeMap::new();
        let tag = compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .unwrap();
        let stamped = key_before_build("coding", &cfg, Path::new(""), &args, &tag)
            .await
            .unwrap();
        assert!(stamped.walked.contains_key(&locked));
        ensure_key_still_holds("coding", &cfg, Path::new(""), &args, &tag, &stamped)
            .await
            .unwrap();
        let dir = ctx.path().join("sessions/new");
        refuse_session_dir_in_build_context("coding", &cfg, Path::new(""), &dir, &dir)
            .await
            .unwrap();
        std::thread::sleep(TIMESTAMP_TICK);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(
            tag,
            compute_tag_for("coding", &cfg, Path::new(""))
                .await
                .unwrap()
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            tag,
            compute_tag_for("coding", &cfg, Path::new(""))
                .await
                .unwrap()
        );
        assert!(matches!(
            ensure_key_still_holds("coding", &cfg, Path::new(""), &args, &tag, &stamped).await,
            Err(OutrigError::BuildContextChanged { .. })
        ));

        // Permission errors in required terminal inputs must still surface.
        let link = ctx
            .path()
            .join(if routed { "real/holder/alias" } else { "meta" });
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/real/actual/logical", &link).unwrap();
        assert!(matches!(
            compute_tag_for("coding", &cfg, Path::new("")).await,
            Err(OutrigError::Path { source, .. })
                if source.kind() == std::io::ErrorKind::PermissionDenied
        ));
    }
}

/// Search permission lets COPY read a named child without listing its parent.
/// An incomplete optional walk must not hide those bytes behind a fixed marker.
#[tokio::test]
async fn intermediate_alias_searchable_incomplete_directory_refuses_key() {
    for (nested, routed) in [(false, false), (false, true), (true, false), (true, true)] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM scratch\nCOPY meta/payload /out\n"),
            (".gitignore", "/real/\n"),
            ("real/logical/keep", "terminal"),
            ("real/holder/keep", ""),
            ("real/actual/sub/keep", ""),
            ("real/actual/logical/payload", "before"),
            ("real/actual/logical/locked/keep", "inaccessible"),
        ]);
        std::os::unix::fs::symlink("actual/sub", ctx.path().join("real/dir")).unwrap();
        if routed {
            std::os::unix::fs::symlink("real/holder", ctx.path().join("meta")).unwrap();
            std::os::unix::fs::symlink(
                "/real/dir/../logical",
                ctx.path().join("real/holder/alias"),
            )
            .unwrap();
            std::fs::write(
                ctx.path().join("Dockerfile"),
                "FROM scratch\nCOPY meta/alias/payload /out\n",
            )
            .unwrap();
        } else {
            std::os::unix::fs::symlink("real/dir/../logical", ctx.path().join("meta")).unwrap();
        }
        git_init(ctx.path());
        let root = ctx.path().join("real/actual/logical");
        let locked = if nested {
            root.join("locked")
        } else {
            root.clone()
        };
        struct Unlock(std::path::PathBuf);
        impl Drop for Unlock {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _unlock = Unlock(locked.clone());
        std::fs::set_permissions(
            &locked,
            std::fs::Permissions::from_mode(if nested { 0o000 } else { 0o100 }),
        )
        .unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!("skipping: permissions are not enforced for this user");
            return;
        }
        let payload = root.join("payload");
        assert_eq!(std::fs::read_to_string(&payload).unwrap(), "before");
        let cfg = build_cfg(ctx.path());
        for content in ["before", "after"] {
            std::fs::write(&payload, content).unwrap();
            assert!(matches!(
                compute_tag_for("coding", &cfg, Path::new("")).await,
                Err(OutrigError::Path { source, .. })
                    if source.kind() == std::io::ErrorKind::PermissionDenied
            ));
        }
    }
}

/// A positive sensitivity scan proves the entire path to its relative link.
/// Cache each ancestor so routed descent does not rescan every suffix.
#[test]
fn intermediate_alias_sensitivity_caches_the_positive_path() {
    let ctx = make_ctx(&[]);
    let mut dirs = vec![std::path::PathBuf::from("payload")];
    for _ in 0..40 {
        dirs.push(dirs.last().unwrap().join("sub"));
    }
    std::fs::create_dir_all(ctx.path().join(dirs.last().unwrap())).unwrap();
    std::os::unix::fs::symlink(
        "missing",
        ctx.path().join(dirs.last().unwrap()).join("link"),
    )
    .unwrap();
    let mut tree = TreeHasher::new(ctx.path());
    assert!(tree.is_route_sensitive(&dirs[0]).unwrap());
    for dir in &dirs {
        assert_eq!(
            tree.route_sensitive.get(dir),
            Some(&true),
            "{}",
            dir.display()
        );
    }
}

/// An absolute link below an alias must not discard the outer written route:
/// COPY cleans the final ../../x against meta/bridge, selecting root x (#1119).
#[tokio::test]
async fn absolute_bridge_preserves_outer_route_in_key_and_stamps() {
    let ctx = make_ctx(&[
        (
            "Dockerfile",
            "FROM scratch\nCOPY meta/bridge/selected /selected\n",
        ),
        (".gitignore", "/real/\n/deep/\n/x\n"),
        ("x", "lexical-v1"),
        ("real/x", "outer-physical"),
        ("deep/x", "inner-physical"),
        ("real/sub/.keep", ""),
        ("deep/a/dir/.keep", ""),
    ]);
    for (target, link) in [
        ("real/sub", "meta"),
        ("/deep/a/dir", "real/sub/bridge"),
        ("../../x", "deep/a/dir/selected"),
    ] {
        std::os::unix::fs::symlink(target, ctx.path().join(link)).unwrap();
    }
    git_init(ctx.path());
    for rel in ["x", "real/x", "deep/x"] {
        assert_ignored(ctx.path(), rel);
    }

    let cfg = build_cfg(ctx.path());
    let args = BTreeMap::new();
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .unwrap();
    let stamped = key_before_build("coding", &cfg, Path::new(""), &args, &tag)
        .await
        .unwrap();
    assert!(stamped.walked.contains_key(&ctx.path().join("x")));
    ensure_key_still_holds("coding", &cfg, Path::new(""), &args, &tag, &stamped)
        .await
        .unwrap();

    std::thread::sleep(TIMESTAMP_TICK);
    std::fs::write(ctx.path().join("x"), "lexical-v2").unwrap();
    assert_ne!(
        tag,
        compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .unwrap()
    );
    std::fs::write(ctx.path().join("x"), "lexical-v1").unwrap();
    assert_eq!(
        tag,
        compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .unwrap()
    );
    assert!(matches!(
        ensure_key_still_holds("coding", &cfg, Path::new(""), &args, &tag, &stamped).await,
        Err(OutrigError::BuildContextChanged { .. })
    ));
}

/// Absolute-link cycles terminate without caching a partial negative result.
/// A relative link reachable from any cycle member makes all of them sensitive.
#[test]
fn absolute_bridge_sensitivity_is_transitive_and_cycle_safe() {
    let ctx = make_ctx(&[("a/.keep", ""), ("b/.keep", ""), ("c/.keep", "")]);
    for (target, link) in [("/b", "a/next"), ("/c", "b/next"), ("/a", "c/next")] {
        std::os::unix::fs::symlink(target, ctx.path().join(link)).unwrap();
    }
    let dirs = ["a", "b", "c"];
    let mut tree = TreeHasher::new(ctx.path());
    assert!(!tree.is_route_sensitive(Path::new("a")).unwrap());
    for dir in dirs {
        assert_eq!(tree.route_sensitive.get(Path::new(dir)), Some(&false));
    }

    std::os::unix::fs::symlink("missing", ctx.path().join("c/relative")).unwrap();
    // Each root gets a fresh scan; cached negatives belong to the old tree.
    for root in dirs {
        let mut tree = TreeHasher::new(ctx.path());
        assert!(tree.is_route_sensitive(Path::new(root)).unwrap());
        for dir in dirs {
            assert!(
                tree.is_route_sensitive(Path::new(dir)).unwrap(),
                "{root}: {dir}"
            );
            assert_eq!(tree.route_sensitive.get(Path::new(dir)), Some(&true));
        }
    }
}

/// The alias route and the physical route are separate slots of a nested
/// link's key. With equal content and mode, which of the two referents
/// exists must still change the key: `COPY meta/selected` reads only the
/// alias one, so a cached image from one state is wrong for the other.
#[tokio::test]
async fn linked_directory_nested_link_keys_which_referent_exists() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY meta/selected /selected\n"),
        (".gitignore", "/real/\n/x\n"),
        ("real/sub/.keep", ""),
    ]);
    std::os::unix::fs::symlink("real/sub", ctx.path().join("meta")).unwrap();
    std::os::unix::fs::symlink("../x", ctx.path().join("real/sub/selected")).unwrap();
    git_init(ctx.path());

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let alias = ctx.path().join("x");
    let physical = ctx.path().join("real/x");
    // Pin the mode so the two referents differ only in where they are.
    let write = |path: &Path| {
        std::fs::write(path, "same").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    };

    write(&alias);
    let alias_only = key(&dockerfile, &args, ctx.path()).await;
    std::fs::remove_file(&alias).unwrap();
    write(&physical);
    let physical_only = key(&dockerfile, &args, ctx.path()).await;
    write(&alias);
    let both = key(&dockerfile, &args, ctx.path()).await;

    assert_ne!(alias_only, physical_only);
    assert_ne!(alias_only, both);
    assert_ne!(physical_only, both);
}

/// Absolute aliases must never read a matching host directory: buildah
/// interprets the absolute name inside the build context instead.
#[tokio::test]
async fn absolute_directory_alias_reads_context_not_host() {
    let host = tempfile::tempdir().unwrap();
    std::fs::write(host.path().join("payload"), "host").unwrap();
    let rel = host.path().strip_prefix("/").unwrap();
    let ctx = make_ctx(&[("Dockerfile", "FROM scratch\nCOPY meta /out\n")]);
    std::fs::create_dir_all(ctx.path().join(rel)).unwrap();
    std::fs::write(ctx.path().join(rel).join("payload"), "context-v1").unwrap();
    std::fs::write(
        ctx.path().join(".gitignore"),
        format!(
            "/{}/\n",
            rel.components()
                .next()
                .unwrap()
                .as_os_str()
                .to_string_lossy()
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink(host.path(), ctx.path().join("meta")).unwrap();
    git_init(ctx.path());
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(host.path().join("payload"), "host-changed").unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    std::fs::write(ctx.path().join(rel).join("payload"), "context-v2").unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// A host-dangling absolute directory alias still uses its written name
/// to resolve relative nested links against the context root.
#[tokio::test]
async fn absolute_directory_alias_keys_nested_lexical_target() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY meta/selected /selected\n"),
        (".gitignore", "/real/\n/x\n"),
        ("x", "v1"),
        ("real/x", "other"),
        ("real/sub/.keep", ""),
    ]);
    std::os::unix::fs::symlink("/real/sub", ctx.path().join("meta")).unwrap();
    std::os::unix::fs::symlink("../x", ctx.path().join("real/sub/selected")).unwrap();
    git_init(ctx.path());
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(ctx.path().join("x"), "v2").unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);
}

#[tokio::test]
async fn directory_referent_does_not_admit_outside_hard_link() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY nested /nested\n"),
        ("nested/real/data", "payload"),
    ]);
    std::os::unix::fs::symlink("real", ctx.path().join("nested/0-link")).unwrap();
    git_init(ctx.path());
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    let outside = tempfile::tempdir().unwrap();
    std::fs::hard_link(
        ctx.path().join("nested/real/data"),
        outside.path().join("partner"),
    )
    .unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// Shared physical subtrees are cached even behind an absolute host-dangling
/// alias, instead of being walked once per incoming DAG edge.
#[tokio::test]
async fn branching_directory_aliases_reuse_physical_digest() {
    let ctx = make_ctx(&[("Dockerfile", "FROM scratch\nCOPY root /out\n")]);
    let mut previous = ctx.path().join("last");
    std::fs::create_dir(&previous).unwrap();
    for n in (0..18).rev() {
        let dir = ctx.path().join(format!("node-{n}"));
        std::fs::create_dir(&dir).unwrap();
        for name in ["a", "b"] {
            std::os::unix::fs::symlink(
                format!("/{}", previous.file_name().unwrap().to_string_lossy()),
                dir.join(name),
            )
            .unwrap();
        }
        previous = dir;
    }
    std::os::unix::fs::symlink("/node-0", ctx.path().join("root")).unwrap();
    git_init(ctx.path());
    let mut tree = TreeHasher::new(ctx.path());
    tree.listed(Path::new("root")).unwrap();
    assert!(
        tree.dir_reads.values().sum::<usize>() < 100,
        "{:?}",
        tree.dir_reads
    );
}

#[tokio::test]
async fn many_ordinary_files_do_not_exhaust_session_route_budget() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY meta /out\n"),
        (".gitignore", "/payload/\n/sessions/\n"),
    ]);
    std::fs::create_dir(ctx.path().join("payload")).unwrap();
    for n in 0..600 {
        std::fs::write(ctx.path().join(format!("payload/{n}")), "x").unwrap();
    }
    std::os::unix::fs::symlink("payload", ctx.path().join("meta")).unwrap();
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    let target = root.join("sessions/new/session");
    let cfg = session_dir_test_cfg(&root);
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &target, &target)
        .await
        .unwrap();
    super::refuse_session_registry_entry_in_build_context(
        "tool",
        &cfg,
        Path::new("/"),
        &target,
        &target,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn many_ordinary_sensitive_subdirectories_do_not_exhaust_route_budget() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY meta /out\n"),
        (".gitignore", "/payload/\n"),
    ]);
    std::fs::create_dir(ctx.path().join("payload")).unwrap();
    for n in 0..520 {
        let dir = ctx.path().join(format!("payload/d{n:03}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("data"), "x").unwrap();
        std::os::unix::fs::symlink("data", dir.join("link")).unwrap();
    }
    std::os::unix::fs::symlink("payload", ctx.path().join("meta")).unwrap();
    git_init(ctx.path());
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(ctx.path().join("payload/d519/data"), "y").unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// buildah cleans a link's target before resolving any of it -- a relative
/// one joined to the link's directory first -- so `alias/..` cancels even
/// though `alias` is a link: `revision` names `./stamp.txt`, not
/// `data/stamp.txt`.
#[tokio::test]
async fn symlink_target_is_cleaned_before_it_is_resolved() {
    for target in ["alias/../stamp.txt", "/alias/../stamp.txt"] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM scratch\nCOPY revision /revision\n"),
            (".gitignore", "stamp.txt\n"),
            ("stamp.txt", "v1"),
            ("data/stamp.txt", "inner"),
            ("data/sub/.keep", ""),
        ]);
        std::os::unix::fs::symlink("data/sub", ctx.path().join("alias")).unwrap();
        std::os::unix::fs::symlink(target, ctx.path().join("revision")).unwrap();
        git_init(ctx.path());

        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();
        let before = key(&dockerfile, &args, ctx.path()).await;
        std::fs::write(ctx.path().join("stamp.txt"), "v2").unwrap();
        assert_ne!(
            before,
            key(&dockerfile, &args, ctx.path()).await,
            "`revision -> {target}` copies ./stamp.txt, so editing it must change the key"
        );
    }
}

/// Exercise the same sorted listing pass as `hash_git_tree`, counting actual
/// file reads rather than elapsed time or distinct stamp paths.
#[tokio::test]
async fn git_walk_hashes_nested_ancestor_referents_once() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let mut deepest = ctx.path().to_path_buf();
    for _ in 0..20 {
        deepest.push("d");
        std::fs::create_dir(&deepest).unwrap();
        std::os::unix::fs::symlink("..", deepest.join("up")).unwrap();
    }
    let payload = deepest.join("payload");
    std::fs::write(&payload, "v1").unwrap();
    git_init(ctx.path());

    let paths = super::ls_files(ctx.path(), &["--cached", "--others", "--exclude-standard"])
        .await
        .unwrap();
    let mut tree = TreeHasher::new(ctx.path());
    for rel in paths {
        tree.listed(Path::new(std::ffi::OsStr::from_bytes(&rel)))
            .unwrap();
    }
    assert_eq!(
        tree.file_reads[payload.strip_prefix(ctx.path()).unwrap()],
        1
    );
    // Distinct lexical routes can require separate directory walks: relative
    // links beneath an alias need not resolve like those beneath its target.
    assert_eq!(tree.dir_reads[Path::new("d")], 1);
    assert!(tree.active.is_empty());

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    std::fs::write(payload, "v2").unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// Get follows links in intermediate components before applying a parent
/// traversal, even though buildah cleans the COPY source's own target first.
#[tokio::test]
async fn intermediate_link_parent_keys_and_stamps_the_physical_referent() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY cfg /cfg\n"),
        (".gitignore", "/hidden/\n"),
        ("hidden/logical/f", "lexical"),
        ("hidden/actual/logical/f", "physical"),
        ("hidden/actual/sub/.keep", ""),
    ]);
    std::os::unix::fs::symlink("actual/sub", ctx.path().join("hidden/dir")).unwrap();
    std::os::unix::fs::symlink("dir/../logical", ctx.path().join("hidden/current")).unwrap();
    std::os::unix::fs::symlink("hidden/current/f", ctx.path().join("cfg")).unwrap();
    git_init(ctx.path());

    let mut stamps = super::Stamps::default();
    assert_eq!(
        super::resolve_in_context(ctx.path(), Path::new("cfg"), &mut stamps),
        Some("hidden/actual/logical/f".into())
    );
    for rel in [
        "hidden/current",
        "hidden/dir",
        "hidden/actual/sub",
        "hidden/actual/logical/f",
    ] {
        assert!(
            stamps.walked.contains_key(&ctx.path().join(rel)),
            "missing stamp: {rel}"
        );
    }
    assert!(
        !stamps
            .walked
            .contains_key(&ctx.path().join("hidden/logical/f"))
    );

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(ctx.path().join("hidden/logical/f"), "changed lexical").unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    std::fs::write(
        ctx.path().join("hidden/actual/logical/f"),
        "changed physical",
    )
    .unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);

    // Even if the bytes return to their old value, the physical referent's
    // stamp must reject an image built while it held different bytes.
    let cfg = build_cfg(ctx.path());
    let no_args = BTreeMap::new();
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .unwrap();
    let stamped = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
        .await
        .unwrap();
    std::thread::sleep(TIMESTAMP_TICK);
    std::fs::write(ctx.path().join("hidden/actual/logical/f"), "other physical").unwrap();
    std::fs::write(
        ctx.path().join("hidden/actual/logical/f"),
        "changed physical",
    )
    .unwrap();
    assert_eq!(
        tag,
        compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .unwrap()
    );
    assert!(matches!(
        ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &stamped).await,
        Err(OutrigError::BuildContextChanged { .. })
    ));
}

/// Buildah cleans the target of each terminal link in a chain, not just the
/// first. In contrast, a link with more path components to walk is physical.
#[tokio::test]
async fn chained_terminal_links_clean_their_targets_before_traversal() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY cfg /cfg\n"),
        (".gitignore", "/hidden/\n"),
        ("hidden/logical/f", "copied"),
        ("hidden/actual/logical/f", "not copied"),
        ("hidden/actual/sub/.keep", ""),
    ]);
    std::os::unix::fs::symlink("actual/sub", ctx.path().join("hidden/dir")).unwrap();
    std::os::unix::fs::symlink("dir/../logical/f", ctx.path().join("hidden/current")).unwrap();
    std::os::unix::fs::symlink("hidden/current", ctx.path().join("cfg")).unwrap();
    git_init(ctx.path());

    let mut stamps = super::Stamps::default();
    assert_eq!(
        super::resolve_in_context(ctx.path(), Path::new("cfg"), &mut stamps),
        Some("hidden/logical/f".into())
    );
    assert!(
        stamps
            .walked
            .contains_key(&ctx.path().join("hidden/logical/f"))
    );
    assert!(!stamps.walked.contains_key(&ctx.path().join("hidden/dir")));
    assert!(
        !stamps
            .walked
            .contains_key(&ctx.path().join("hidden/actual/logical/f"))
    );

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(ctx.path().join("hidden/actual/logical/f"), "changed other").unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    std::fs::write(ctx.path().join("hidden/logical/f"), "changed copied").unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// A terminal link reached through an intermediate link still resolves its
/// relative target against the path written in the COPY source, not the
/// physical directory where that terminal link was found.
#[tokio::test]
async fn terminal_link_after_intermediate_parent_uses_textual_parent() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY cfg /cfg\n"),
        (".gitignore", "/hidden/\n"),
        ("hidden/x", "copied"),
        ("hidden/actual/x", "not copied"),
        ("hidden/actual/sub/.keep", ""),
    ]);
    for path in ["hidden/logical", "hidden/actual/logical"] {
        std::fs::create_dir_all(ctx.path().join(path)).unwrap();
        std::os::unix::fs::symlink("../x", ctx.path().join(path).join("selected")).unwrap();
    }
    std::os::unix::fs::symlink("actual/sub", ctx.path().join("hidden/dir")).unwrap();
    std::os::unix::fs::symlink("dir/../logical", ctx.path().join("hidden/current")).unwrap();
    std::os::unix::fs::symlink("hidden/current/selected", ctx.path().join("cfg")).unwrap();
    git_init(ctx.path());

    let mut stamps = super::Stamps::default();
    assert_eq!(
        super::resolve_in_context(ctx.path(), Path::new("cfg"), &mut stamps),
        Some("hidden/x".into())
    );
    for rel in ["hidden/dir", "hidden/actual/logical/selected", "hidden/x"] {
        assert!(
            stamps.walked.contains_key(&ctx.path().join(rel)),
            "missing {rel}"
        );
    }
    assert!(
        !stamps
            .walked
            .contains_key(&ctx.path().join("hidden/actual/x"))
    );

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(ctx.path().join("hidden/actual/x"), "changed other").unwrap();
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    std::fs::write(ctx.path().join("hidden/x"), "changed copied").unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);

    let cfg = build_cfg(ctx.path());
    let no_args = BTreeMap::new();
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .unwrap();
    let stamped = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
        .await
        .unwrap();
    std::thread::sleep(TIMESTAMP_TICK);
    std::fs::write(ctx.path().join("hidden/x"), "temporary").unwrap();
    std::fs::write(ctx.path().join("hidden/x"), "changed copied").unwrap();
    assert_eq!(
        tag,
        compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .unwrap()
    );
    assert!(matches!(
        ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &stamped).await,
        Err(OutrigError::BuildContextChanged { .. })
    ));
}

/// Each terminal target causes another Get lookup. Rewalking a directory
/// alias chain in each lookup must not exhaust a single global link budget.
#[tokio::test]
async fn terminal_restarts_recharge_intermediate_link_budget() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY cfg /cfg\n"),
        (".gitignore", "/hidden/\n"),
        ("hidden/dir/f", "copied"),
    ]);
    for i in 0..7 {
        let target = if i == 6 {
            "dir".to_string()
        } else {
            format!("p{}", i + 1)
        };
        std::os::unix::fs::symlink(target, ctx.path().join(format!("hidden/p{i}"))).unwrap();
    }
    for i in 0..10 {
        let target = if i == 9 {
            "f".to_string()
        } else {
            format!("t{}", i + 1)
        };
        std::os::unix::fs::symlink(target, ctx.path().join(format!("hidden/dir/t{i}"))).unwrap();
    }
    std::os::unix::fs::symlink("hidden/p0/t0", ctx.path().join("cfg")).unwrap();
    git_init(ctx.path());

    let mut stamps = super::Stamps::default();
    assert_eq!(
        super::resolve_in_context(ctx.path(), Path::new("cfg"), &mut stamps),
        Some("hidden/dir/f".into())
    );
    assert!(stamps.walked.contains_key(&ctx.path().join("hidden/dir/f")));

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::write(ctx.path().join("hidden/dir/f"), "changed copied").unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);

    let cfg = build_cfg(ctx.path());
    let no_args = BTreeMap::new();
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .unwrap();
    let stamped = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
        .await
        .unwrap();
    std::thread::sleep(TIMESTAMP_TICK);
    std::fs::write(ctx.path().join("hidden/dir/f"), "temporary").unwrap();
    std::fs::write(ctx.path().join("hidden/dir/f"), "changed copied").unwrap();
    assert_eq!(
        tag,
        compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .unwrap()
    );
    assert!(matches!(
        ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &stamped).await,
        Err(OutrigError::BuildContextChanged { .. })
    ));
}

/// A link can read a listed file before its own turn in git's name order.
/// Its earlier digest must not be paired with the rewritten file's stamp.
#[test]
fn git_listed_file_rehashes_a_changed_referent() {
    let ctx = make_ctx(&[("z-payload", "old")]);
    std::os::unix::fs::symlink("z-payload", ctx.path().join("a-link")).unwrap();
    let mut tree = TreeHasher::new(ctx.path());
    tree.listed(Path::new("a-link")).unwrap();

    // A different size guarantees a distinct stamp without sleeps or relying
    // on the filesystem's timestamp resolution.
    std::fs::write(ctx.path().join("z-payload"), "new payload").unwrap();
    let (_, super::ContextEntry::File(digest, _)) =
        tree.listed(Path::new("z-payload")).unwrap().unwrap()
    else {
        panic!("expected a regular file");
    };
    assert_eq!(digest, blake3::hash(b"new payload"));
    assert_eq!(tree.file_reads[Path::new("z-payload")], 2);

    // Re-entering through a link must also check the cached metadata.
    std::fs::write(ctx.path().join("z-payload"), "third").unwrap();
    let (_, digest) = tree.referent("z-payload".into()).unwrap().unwrap();
    assert_eq!(digest, blake3::hash(b"third"));
    assert_eq!(tree.file_reads[Path::new("z-payload")], 3);
}

#[tokio::test]
async fn git_acyclic_symlinks_keep_their_key() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        ("d/payload", "v1"),
        (".gitignore", "ignored/\n"),
        ("ignored/sub/payload", "hidden"),
    ]);
    std::os::unix::fs::symlink("d", ctx.path().join("alias")).unwrap();
    std::os::unix::fs::symlink("ignored", ctx.path().join("hidden")).unwrap();
    std::os::unix::fs::symlink("sub", ctx.path().join("ignored/link")).unwrap();
    // Pin modes so the expected key is independent of the test runner's umask.
    for rel in ["", "d", "ignored", "ignored/sub"] {
        std::fs::set_permissions(ctx.path().join(rel), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    for rel in [
        "Dockerfile",
        "d/payload",
        ".gitignore",
        "ignored/sub/payload",
    ] {
        std::fs::set_permissions(ctx.path().join(rel), std::fs::Permissions::from_mode(0o644))
            .unwrap();
    }
    git_init(ctx.path());
    // Updated for route-aware nested symlink hashing (`hidden/link` has an alias
    // route and a physical one, framed as separate slots), with these same fixed
    // modes. Links met in place keep their unframed record.
    assert_eq!(
        key(&ctx.path().join("Dockerfile"), &BTreeMap::new(), ctx.path()).await,
        "ce8aee79ac44bce1"
    );
}

/// A link that leads back into what is already being hashed -- a pair naming
/// each other, a link to the context itself -- ends there instead of hanging
/// or failing the key.
#[tokio::test]
async fn symlink_loops_end() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("d/f.txt", "x")]);
    git_init(ctx.path());
    std::os::unix::fs::symlink("b", ctx.path().join("a")).unwrap();
    std::os::unix::fs::symlink("a", ctx.path().join("b")).unwrap();
    std::os::unix::fs::symlink(".", ctx.path().join("here")).unwrap();
    std::os::unix::fs::symlink("..", ctx.path().join("d/up")).unwrap();

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let k1 = key(&dockerfile, &args, ctx.path()).await;
    let k2 = key(&dockerfile, &args, ctx.path()).await;
    assert_eq!(k1, k2);
}

#[tokio::test]
async fn non_git_context_is_walked_directly() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("a.txt", "alpha")]);
    assert!(
        !ctx.path().join(".git").exists(),
        "fixture must not be a git repo"
    );

    let args = BTreeMap::new();
    let dockerfile = ctx.path().join("Dockerfile");
    let k1 = key(&dockerfile, &args, ctx.path()).await;
    let k2 = key(&dockerfile, &args, ctx.path()).await;
    assert_eq!(
        k1, k2,
        "non-git context hash must be deterministic across runs"
    );

    std::fs::write(ctx.path().join("a.txt"), "beta").unwrap();
    let k3 = key(&dockerfile, &args, ctx.path()).await;
    assert_ne!(k1, k3);
}

#[tokio::test]
async fn non_git_path_key_is_mtime_independent() {
    // Two non-git contexts with byte-identical content. Bump the mtime on
    // every entry of one of them by a year; the walk hashes content and mode,
    // never mtime, so the key must still match.
    let a = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("payload", "data")]);
    let b = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("payload", "data")]);
    for entry in ["Dockerfile", "payload"] {
        let status = Command::new("touch")
            .args(["-d", "2030-06-15T12:00:00"])
            .arg(b.path().join(entry))
            .status()
            .expect("spawn touch");
        assert!(status.success(), "touch failed for {entry}");
    }
    let args = BTreeMap::new();
    let ka = key(&a.path().join("Dockerfile"), &args, a.path()).await;
    let kb = key(&b.path().join("Dockerfile"), &args, b.path()).await;
    assert_eq!(
        ka, kb,
        "non-git context hash must ignore filesystem mtimes (so fresh clones cache-hit)"
    );
}

/// A non-git context that does not exist fails with the path and the
/// underlying I/O error named, not a bare subprocess exit code with an empty
/// stderr tail (#394): the walk is in process, so a missing directory is a
/// `std::fs` error `path_ctx` attaches a path to.
#[tokio::test]
async fn nonexistent_non_git_context_names_the_path() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let missing = ctx.path().join("does-not-exist");
    let dockerfile = ctx.path().join("Dockerfile");

    let err = CacheKey::compute(&dockerfile, &BTreeMap::new(), &missing)
        .await
        .expect_err("a missing context must fail the key");
    match err {
        OutrigError::Path { op, path, .. } => {
            assert_eq!(op, "stat");
            assert_eq!(path, missing);
        }
        other => panic!("expected OutrigError::Path, got {other:?}"),
    }
}

/// buildah keeps the hard links a `COPY .` meets, so a `RUN` that writes one
/// path and reads its twin sees something different from two copies of the
/// same bytes. The key must tell them apart with every byte and mode the same,
/// and tell which files are linked, not only that some are.
#[tokio::test]
async fn key_sees_which_files_are_hard_links() {
    for git_hosted in [false, true] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM alpine\n"),
            ("x/one", "same"),
            ("y/two", "same"),
            ("y/three", "same"),
        ]);
        let (one, two, three) = (
            ctx.path().join("x/one"),
            ctx.path().join("y/two"),
            ctx.path().join("y/three"),
        );
        if git_hosted {
            git_init(ctx.path());
        }
        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();
        let copy_both = || {
            for path in [&two, &three] {
                std::fs::remove_file(path).unwrap();
                std::fs::write(path, "same").unwrap();
            }
        };
        // `linked` becomes a link to `x/one`; the other stays a copy.
        let link_only = |linked: &Path| {
            copy_both();
            std::fs::remove_file(linked).unwrap();
            std::fs::hard_link(&one, linked).unwrap();
        };

        let copies = key(&dockerfile, &args, ctx.path()).await;
        link_only(&two);
        let one_two = key(&dockerfile, &args, ctx.path()).await;
        assert_ne!(
            copies, one_two,
            "linking two identical files must change the key"
        );
        assert_eq!(one_two, key(&dockerfile, &args, ctx.path()).await);

        link_only(&three);
        let one_three = key(&dockerfile, &args, ctx.path()).await;
        assert_ne!(
            one_two, one_three,
            "which file is linked must change the key"
        );

        copy_both();
        assert_eq!(
            copies,
            key(&dockerfile, &args, ctx.path()).await,
            "breaking the links must return the key: only topology changed"
        );
    }
}

/// A file's other links outside the context are not in a `COPY .`, so it is
/// keyed as the plain file it is there.
#[tokio::test]
async fn key_ignores_hard_links_that_leave_the_context() {
    for git_hosted in [false, true] {
        let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), ("data", "same")]);
        let elsewhere = tempfile::tempdir().expect("tempdir");
        if git_hosted {
            git_init(ctx.path());
        }
        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();

        let before = key(&dockerfile, &args, ctx.path()).await;
        std::fs::hard_link(ctx.path().join("data"), elsewhere.path().join("data")).unwrap();
        assert_eq!(
            before,
            key(&dockerfile, &args, ctx.path()).await,
            "a link from outside the context changes nothing `COPY` sees"
        );
    }
}

/// Topology belongs to the entire admitted context, not to an individual
/// repository or blocking walk. Exercise both traversal directions.
#[tokio::test]
async fn git_key_sees_hard_links_across_recursive_boundaries() {
    for boundary in [
        "repository",
        "submodule",
        "plain subtree",
        "ignored subtree",
    ] {
        for outer in ["a", "z"] {
            let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), (outer, "same")]);
            git_init(ctx.path());
            let nested = ctx.path().join("nested");
            std::fs::create_dir(&nested).unwrap();
            std::fs::write(nested.join("data"), "same").unwrap();
            match boundary {
                "repository" | "submodule" => git_init(&nested),
                "ignored subtree" => {
                    std::fs::write(nested.join(".gitignore"), "*\n").unwrap();
                    git_init(&nested);
                }
                _ => {}
            }
            if matches!(boundary, "submodule" | "plain subtree") {
                git(
                    ctx.path(),
                    &[
                        "update-index",
                        "--add",
                        "--cacheinfo",
                        "160000,0123456789abcdef0123456789abcdef01234567,nested",
                    ],
                );
            }
            let dockerfile = ctx.path().join("Dockerfile");
            let args = BTreeMap::new();
            let copies = key(&dockerfile, &args, ctx.path()).await;
            std::fs::remove_file(nested.join("data")).unwrap();
            std::fs::hard_link(ctx.path().join(outer), nested.join("data")).unwrap();
            let linked = key(&dockerfile, &args, ctx.path()).await;
            assert_ne!(copies, linked, "{boundary}, outer={outer}");
            assert_eq!(linked, key(&dockerfile, &args, ctx.path()).await);
            std::fs::remove_file(nested.join("data")).unwrap();
            std::fs::write(nested.join("data"), "same").unwrap();
            assert_eq!(copies, key(&dockerfile, &args, ctx.path()).await);
        }
    }
}

#[tokio::test]
async fn git_key_ignores_a_hard_link_partner_excluded_by_git() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        ("data", "same"),
        (".gitignore", "ignored\n"),
    ]);
    git_init(ctx.path());
    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    std::fs::hard_link(ctx.path().join("data"), ctx.path().join("ignored")).unwrap();
    assert_ignored(ctx.path(), "ignored");
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
}

/// Symlinks may be hashed before their referents' own entries. Resolving one
/// must not turn that entry into a hard link to itself or consume its place.
#[tokio::test]
async fn git_hard_link_topology_ignores_symlink_resolution_order() {
    let mut keys = Vec::new();
    for _ in 0..2 {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM alpine\n"),
            ("nested/a", "same"),
            ("nested/b", "same"),
        ]);
        std::os::unix::fs::symlink("nested/a", ctx.path().join("a-link")).unwrap();
        std::os::unix::fs::symlink("a", ctx.path().join("nested/0-link")).unwrap();
        git_init(ctx.path());
        // Force a whole-subtree walk, which still follows symlink referents.
        git(ctx.path(), &["rm", "--cached", "-r", "nested"]);
        git(
            ctx.path(),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,0123456789abcdef0123456789abcdef01234567,nested",
            ],
        );
        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();
        let copies = key(&dockerfile, &args, ctx.path()).await;
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::hard_link(ctx.path().join("nested/a"), elsewhere.path().join("a")).unwrap();
        assert_eq!(
            copies,
            key(&dockerfile, &args, ctx.path()).await,
            "a symlink referent must not consume the first hard-link slot"
        );
        std::fs::remove_file(ctx.path().join("nested/b")).unwrap();
        std::fs::hard_link(ctx.path().join("nested/a"), ctx.path().join("nested/b")).unwrap();
        let linked = key(&dockerfile, &args, ctx.path()).await;
        assert_ne!(copies, linked);
        keys.push(linked);
    }
    assert_eq!(keys[0], keys[1], "raw inode numbers must not enter the key");
}

/// An ignored referent is absent from git's admitted paths, but COPY link/
/// still preserves the hard links inside it.
#[tokio::test]
async fn git_symlink_referent_keys_hard_link_topology() {
    let mut linked_keys = Vec::new();
    for _ in 0..2 {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM scratch\nCOPY link/ /data/\n"),
            (".gitignore", "ignored/\nignored-partner\n"),
            ("ignored/a", "same"),
            ("ignored/sub/b", "same"),
            ("ignored/sub/c", "same"),
        ]);
        std::os::unix::fs::symlink("ignored", ctx.path().join("link")).unwrap();
        // Reach the nested directory first, so cached content must not hide
        // links crossing its boundary in the larger referent.
        std::os::unix::fs::symlink("ignored/sub", ctx.path().join("a-link")).unwrap();
        git_init(ctx.path());
        assert_ignored(ctx.path(), "ignored/a");
        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();
        let copies = key(&dockerfile, &args, ctx.path()).await;
        let a = ctx.path().join("ignored/a");
        let b = ctx.path().join("ignored/sub/b");
        let c = ctx.path().join("ignored/sub/c");

        // Neither an ignored partner outside the referent nor a partner
        // outside the context changes the topology COPY link/ sees.
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::hard_link(&a, elsewhere.path().join("partner")).unwrap();
        std::fs::hard_link(&a, ctx.path().join("ignored-partner")).unwrap();
        assert_eq!(copies, key(&dockerfile, &args, ctx.path()).await);
        std::fs::remove_file(ctx.path().join("ignored-partner")).unwrap();
        assert_eq!(copies, key(&dockerfile, &args, ctx.path()).await);

        std::fs::remove_file(&b).unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let linked = key(&dockerfile, &args, ctx.path()).await;
        assert_ne!(copies, linked, "a referent's topology must affect its key");
        assert_eq!(linked, key(&dockerfile, &args, ctx.path()).await);
        linked_keys.push(linked.clone());

        std::fs::remove_file(&b).unwrap();
        std::fs::write(&b, "same").unwrap();
        assert_eq!(copies, key(&dockerfile, &args, ctx.path()).await);
        std::fs::remove_file(&c).unwrap();
        std::fs::hard_link(&a, &c).unwrap();
        assert_ne!(linked, key(&dockerfile, &args, ctx.path()).await);
    }
    assert_eq!(
        linked_keys[0], linked_keys[1],
        "inodes must not enter the key"
    );
}

/// A referent-local map must not consume or borrow the admitted context's
/// first links, nor see a partner elsewhere under the ignored parent.
#[tokio::test]
async fn git_symlink_referent_ignores_hard_link_partners_outside_its_tree() {
    for partner in ["admitted", "ignored/outside"] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM scratch\nCOPY link/ /data/\n"),
            (".gitignore", "ignored/\n"),
            ("admitted", "same"),
            ("ignored/outside", "same"),
            ("ignored/sub/data", "same"),
        ]);
        std::os::unix::fs::symlink("ignored/sub", ctx.path().join("link")).unwrap();
        git_init(ctx.path());
        let dockerfile = ctx.path().join("Dockerfile");
        let args = BTreeMap::new();
        let before = key(&dockerfile, &args, ctx.path()).await;
        let data = ctx.path().join("ignored/sub/data");
        std::fs::remove_file(&data).unwrap();
        std::fs::hard_link(ctx.path().join(partner), &data).unwrap();
        assert_eq!(
            before,
            key(&dockerfile, &args, ctx.path()).await,
            "{partner}"
        );
    }
}

#[test]
fn referent_topology_keeps_the_content_walks_stamp() {
    let ctx = make_ctx(&[("dir/data", "old")]);
    let mut tree = TreeHasher::new(ctx.path());
    tree.referent("dir".into()).unwrap();
    let path = ctx.path().join("dir/data");
    let content_stamp = tree.stamps.walked[&path];
    std::fs::write(&path, "new payload").unwrap();
    tree.referent_topology(Path::new("dir")).unwrap();
    assert_eq!(tree.stamps.walked[&path], content_stamp);
}

/// A link to an ancestor leads back into what the walk is already hashing,
/// and a walk of the whole context meets every referent in its own place
/// anyway: it follows no link, so the deepest directory is hashed once, not
/// once more for each link above it. An edit to the referent still changes the
/// key.
#[tokio::test]
async fn non_git_walk_does_not_follow_links_to_ancestors() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let mut deepest = ctx.path().to_path_buf();
    for _ in 0..20 {
        deepest.push("d");
        std::fs::create_dir(&deepest).unwrap();
        std::os::unix::fs::symlink("..", deepest.join("up")).unwrap();
    }
    std::fs::write(deepest.join("payload"), "v1").unwrap();

    let mut whole = TreeHasher::whole(ctx.path());
    whole.dir(Path::new("")).unwrap();
    assert!(whole.done.is_empty(), "no referent should be hashed again");
    // The same tree from a subtree walk does follow, or the check above says nothing.
    let mut subtree = TreeHasher::new(ctx.path());
    subtree.dir(Path::new("")).unwrap();
    assert!(!subtree.done.is_empty());

    let dockerfile = ctx.path().join("Dockerfile");
    let args = BTreeMap::new();
    let before = key(&dockerfile, &args, ctx.path()).await;
    assert_eq!(before, key(&dockerfile, &args, ctx.path()).await);
    std::fs::write(deepest.join("payload"), "v2").unwrap();
    assert_ne!(before, key(&dockerfile, &args, ctx.path()).await);
}

fn build_cfg(ctx: &Path) -> ImageConfig {
    ImageConfig::from_dockerfile(ctx.join("Dockerfile"), ctx)
}

#[tokio::test]
async fn named_build_tag_uses_image_config_name_as_repo() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let cfg = build_cfg(ctx.path());

    // Empty repo_root: dockerfile/context are already absolute, so join is a no-op.
    let tag = compute_tag_for("outrig-standard", &cfg, Path::new(""))
        .await
        .expect("compute_tag_for");

    let (repo, hash) = tag
        .as_str()
        .split_once(':')
        .expect("tag has repo:hash form");
    assert_eq!(repo, "outrig-standard");
    assert_eq!(
        hash.len(),
        16,
        "tag part is the 16-hex cache key, got {hash:?}"
    );
}

#[tokio::test]
async fn named_build_tag_tracks_repo_mcp_labels() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let mut with_fs = build_cfg(ctx.path());
    with_fs.mcp_mut().insert(
        "fs".to_string(),
        McpServerSpec::Short(vec![
            "mcp-server-filesystem".to_string(),
            "/workspace".to_string(),
        ]),
    );
    let mut with_git = build_cfg(ctx.path());
    with_git.mcp_mut().insert(
        "git".to_string(),
        McpServerSpec::Short(vec!["mcp-server-git".to_string()]),
    );

    let fs_tag = compute_tag_for("outrig-standard", &with_fs, Path::new(""))
        .await
        .expect("compute_tag_for");
    let git_tag = compute_tag_for("outrig-standard", &with_git, Path::new(""))
        .await
        .expect("compute_tag_for");

    assert_ne!(fs_tag, git_tag);
}

/// What `ensure_key_still_holds` is asked after a build: does `tag` still name what the inputs
/// hash to, and was nothing they were read from touched since `key_before_build`. Both ways
/// the context is keyed, since each reads the files itself.
#[tokio::test]
async fn a_key_holds_until_the_context_changes() {
    for in_git in [false, true] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM alpine\nCOPY payload /payload\n"),
            ("payload", "one\n"),
        ]);
        if in_git {
            git_init(ctx.path());
        }
        let cfg = build_cfg(ctx.path());
        let tag = compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .expect("compute_tag_for");
        let no_args = BTreeMap::new();
        let keyed = || key_before_build("coding", &cfg, Path::new(""), &no_args, &tag);
        let before = keyed()
            .await
            .unwrap_or_else(|e| panic!("an untouched context keeps its key (git: {in_git}): {e}"));
        let holds =
            || ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &before);

        holds()
            .await
            .unwrap_or_else(|e| panic!("an untouched context keeps its key (git: {in_git}): {e}"));

        let changed = |err: OutrigError| {
            assert!(
                matches!(
                    &err,
                    OutrigError::BuildContextChanged { image, tag: named }
                        if image == "coding" && named == tag.as_str()
                ),
                "git: {in_git}, got {err}"
            );
        };
        // Past the filesystem's timestamp granularity, so the edit's `ctime` is its own.
        std::thread::sleep(TIMESTAMP_TICK);
        std::fs::write(ctx.path().join("payload"), "two\n").expect("edit payload");
        changed(
            holds()
                .await
                .expect_err("an edited context is not the one the key hashed"),
        );
        changed(
            keyed()
                .await
                .expect_err("an edit before the build starts is refused there"),
        );

        // Reverting is the case the stale tag would have been served for: the content hashes
        // to the key again, but a `COPY` between the edit and its undo took the edit (#734).
        std::fs::write(ctx.path().join("payload"), "one\n").expect("revert payload");
        changed(
            holds()
                .await
                .expect_err("an edit undone during a build is still refused"),
        );
        // A build that starts from the reverted context is keyed by it.
        let again = keyed()
            .await
            .unwrap_or_else(|e| panic!("a reverted context holds its key (git: {in_git}): {e}"));
        ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &again)
            .await
            .unwrap_or_else(|e| panic!("an untouched rebuild holds (git: {in_git}): {e}"));
    }
}

/// The stamps cover what the key reads, not the whole directory: writes under an ignored
/// directory, as a concurrent `cargo build` makes in `target/`, do not refuse a build.
#[tokio::test]
async fn writes_under_an_ignored_directory_do_not_refuse_a_build() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\nCOPY . /src\n"),
        (".gitignore", "/target/\n"),
        ("payload", "one\n"),
        ("target/out", "a\n"),
    ]);
    git_init(ctx.path());
    let cfg = build_cfg(ctx.path());
    let no_args = BTreeMap::new();
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .expect("compute_tag_for");
    let before = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
        .await
        .expect("key_before_build");

    std::thread::sleep(TIMESTAMP_TICK);
    std::fs::write(ctx.path().join("target/out"), "b\n").expect("rewrite target/out");
    std::fs::write(ctx.path().join("target/new"), "c\n").expect("add target/new");
    ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &before)
        .await
        .expect("an ignored directory is not a build input");

    // A file created and removed again in a keyed directory is one a `COPY` may have taken.
    std::fs::write(ctx.path().join("extra"), "x\n").expect("add extra");
    std::fs::remove_file(ctx.path().join("extra")).expect("remove extra");
    let err = ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &before)
        .await
        .expect_err("an entry added and removed in a keyed directory is refused");
    assert!(
        matches!(err, OutrigError::BuildContextChanged { .. }),
        "got {err}"
    );
}

/// A link the key does not hash, followed on the way to one it does, is still read by a `COPY`
/// through it: re-pointing it and putting it back is refused like any other undone edit.
#[tokio::test]
async fn a_link_re_pointed_and_put_back_under_an_ignored_directory_is_refused() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\nCOPY cfg /cfg\n"),
        (".gitignore", "/hidden/\n"),
        ("profiles/prod/f", "prod\n"),
        ("profiles/dev/f", "dev\n"),
    ]);
    std::fs::create_dir(ctx.path().join("hidden")).expect("mkdir hidden");
    let current = ctx.path().join("hidden/current");
    std::os::unix::fs::symlink("../profiles/prod", &current).expect("link current");
    std::os::unix::fs::symlink("hidden/current/f", ctx.path().join("cfg")).expect("link cfg");
    git_init(ctx.path());
    let cfg = build_cfg(ctx.path());
    let no_args = BTreeMap::new();
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .expect("compute_tag_for");
    let before = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
        .await
        .expect("key_before_build");

    std::thread::sleep(TIMESTAMP_TICK);
    for profile in ["../profiles/dev", "../profiles/prod"] {
        std::fs::remove_file(&current).expect("unlink current");
        std::os::unix::fs::symlink(profile, &current).expect("re-point current");
    }
    let err = ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &before)
        .await
        .expect_err("a re-pointed link a `COPY` went through is refused");
    assert!(
        matches!(err, OutrigError::BuildContextChanged { .. }),
        "got {err}"
    );
}

/// A rename of an ancestor leaves the referent's bytes and metadata alone.
/// Even ancestors skipped by the git walk must witness a swap across `COPY`.
#[tokio::test]
async fn a_directory_swapped_and_put_back_on_a_link_path_is_refused() {
    for (referent, swapped) in [
        ("hidden/current/f", "hidden/current"),
        ("hidden/a/b/f", "hidden/a"),
        ("hidden/a/b/f", "hidden/a/b"),
        (".git/probe/f", ".git/probe"),
    ] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM alpine\nCOPY cfg /cfg\n"),
            (".gitignore", "/hidden/\n"),
        ]);
        git_init(ctx.path());
        let payload = ctx.path().join(referent);
        std::fs::create_dir_all(payload.parent().unwrap()).expect("mkdir referent parent");
        std::fs::write(&payload, "original\n").expect("write original");
        std::os::unix::fs::symlink(referent, ctx.path().join("cfg")).expect("link cfg");
        let cfg = build_cfg(ctx.path());
        let no_args = BTreeMap::new();
        let tag = compute_tag_for("coding", &cfg, Path::new(""))
            .await
            .expect("compute_tag_for");
        let before = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
            .await
            .expect("key_before_build");

        std::thread::sleep(TIMESTAMP_TICK);
        let current = ctx.path().join(swapped);
        let aside = current.with_file_name("aside");
        std::fs::rename(&current, &aside).expect("move original aside");
        std::fs::create_dir_all(payload.parent().unwrap()).expect("mkdir replacement parent");
        std::fs::write(&payload, "replacement\n").expect("write replacement");
        assert_eq!(
            std::fs::read(ctx.path().join("cfg")).unwrap(),
            b"replacement\n"
        );
        std::fs::remove_dir_all(&current).expect("drop replacement");
        std::fs::rename(&aside, &current).expect("put original back");
        assert_eq!(
            std::fs::read(ctx.path().join("cfg")).unwrap(),
            b"original\n"
        );
        assert_eq!(
            tag,
            compute_tag_for("coding", &cfg, Path::new(""))
                .await
                .unwrap(),
            "the restored content keeps its key"
        );

        let err = ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &before)
            .await
            .expect_err("a directory a COPY went through, swapped and put back, is refused");
        assert!(
            matches!(err, OutrigError::BuildContextChanged { .. }),
            "swapped {swapped}: got {err}"
        );
    }
}

/// Stamping a link's ancestors does not hash their unrelated descendants.
/// Only adding or removing an entry directly on the path costs a rebuild.
#[tokio::test]
async fn unrelated_writes_beside_a_link_referent_do_not_refuse_a_build() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\nCOPY cfg /cfg\n"),
        (".gitignore", "/hidden/\n"),
        ("hidden/current/f", "original\n"),
        ("hidden/current/sibling", "one\n"),
        ("hidden/current/sub/f", "one\n"),
    ]);
    std::os::unix::fs::symlink("hidden/current/f", ctx.path().join("cfg")).expect("link cfg");
    git_init(ctx.path());
    let cfg = build_cfg(ctx.path());
    let no_args = BTreeMap::new();
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .unwrap();
    let before = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
        .await
        .unwrap();

    std::thread::sleep(TIMESTAMP_TICK);
    std::fs::write(ctx.path().join("hidden/current/sibling"), "two\n").unwrap();
    std::fs::write(ctx.path().join("hidden/current/sub/new"), "new\n").unwrap();
    ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &before)
        .await
        .expect("rewriting a sibling or adding an entry off the link path is allowed");

    std::fs::write(ctx.path().join("hidden/current/new"), "new\n").unwrap();
    std::fs::remove_file(ctx.path().join("hidden/current/new")).unwrap();
    let err = ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &before)
        .await
        .expect_err("an entry added and removed directly on the link path is refused");
    assert!(
        matches!(err, OutrigError::BuildContextChanged { .. }),
        "got {err}"
    );
}

/// A Dockerfile in the context that links outside it is stamped as buildah opens it, through
/// the link, as well as the context walk stamps the link itself.
#[tokio::test]
async fn a_linked_dockerfile_edited_and_put_back_is_refused() {
    let outside = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let ctx = make_ctx(&[("payload", "one\n")]);
    let target = outside.path().join("Dockerfile");
    std::os::unix::fs::symlink(&target, ctx.path().join("Dockerfile")).expect("link Dockerfile");
    let cfg = build_cfg(ctx.path());
    let no_args = BTreeMap::new();
    let tag = compute_tag_for("coding", &cfg, Path::new(""))
        .await
        .expect("compute_tag_for");
    let before = key_before_build("coding", &cfg, Path::new(""), &no_args, &tag)
        .await
        .expect("key_before_build");

    std::thread::sleep(TIMESTAMP_TICK);
    std::fs::write(&target, "FROM busybox\n").expect("edit Dockerfile");
    std::fs::write(&target, "FROM alpine\n").expect("revert Dockerfile");
    let err = ensure_key_still_holds("coding", &cfg, Path::new(""), &no_args, &tag, &before)
        .await
        .expect_err("a Dockerfile edited and put back is refused");
    assert!(
        matches!(err, OutrigError::BuildContextChanged { .. }),
        "got {err}"
    );
}

/// Longer than any clock tick a filesystem stamps `ctime` with.
const TIMESTAMP_TICK: std::time::Duration = std::time::Duration::from_millis(50);

#[tokio::test]
async fn unnamed_build_tag_falls_back_to_outrig_cache() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let cfg = build_cfg(ctx.path());

    let named = compute_tag_for(UNNAMED_IMAGE, &cfg, Path::new(""))
        .await
        .expect("compute_tag_for");
    let unnamed = compute_tag(&cfg, Path::new("")).await.expect("compute_tag");

    assert_eq!(named, unnamed);
    assert!(
        named.as_str().starts_with("outrig-cache:"),
        "nameless path keeps the outrig-cache repository, got {}",
        named.as_str()
    );
}

#[tokio::test]
async fn key_length_is_16_hex_chars() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let args = BTreeMap::new();
    let k = key(&ctx.path().join("Dockerfile"), &args, ctx.path()).await;
    assert_eq!(k.len(), 16, "key was {k:?}");
    assert!(
        k.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()),
        "key must be lowercase hex, got {k:?}"
    );
}

#[test]
fn image_tag_reads_back_what_it_was_built_from() {
    let from_str = ImageTag::new("docker.io/library/alpine:3.20");
    let from_string = ImageTag::from("docker.io/library/alpine:3.20".to_string());

    assert_eq!(from_str, from_string);
    assert_eq!(from_str.as_str(), "docker.io/library/alpine:3.20");
    assert_eq!(from_str.to_string(), "docker.io/library/alpine:3.20");
    assert_eq!(from_string.into_string(), "docker.io/library/alpine:3.20");
}

/// A temporary tag stays inside the 128 characters an engine accepts, however
/// long the caller's ref is.
///
/// `build_standalone` hands this whatever ref the project declared, and a
/// 128-character tag is valid. Echoing it back under a nonce would push the
/// *build* over the limit and fail a build that used to succeed, so the
/// echoed part is bounded.
#[test]
fn a_temporary_tag_fits_an_engine_tag_however_long_the_caller_ref_is() {
    const OCI_TAG_LIMIT: usize = 128;

    for key_len in [1, 16, 32, 33, OCI_TAG_LIMIT] {
        let key = "k".repeat(key_len);
        let temp = super::temporary_build_tag(&super::ImageTag::new(format!("rust-dev:{key}")));
        let (repo, tag) = temp
            .as_str()
            .rsplit_once(':')
            .expect("a temporary tag always has a tag part");
        assert_eq!(repo, "rust-dev");
        assert!(
            tag.len() <= OCI_TAG_LIMIT,
            "a {key_len}-character key produced a {}-character tag: {tag}",
            tag.len()
        );
        assert!(
            tag.starts_with("outrig-tmp-"),
            "the temporary shape is what every cleanup selects on, got {tag}"
        );
    }
}

/// A registry port is not a tag separator, and a ref with no tag keeps its
/// own repository rather than landing in `outrig-cache`.
#[test]
fn a_temporary_tag_splits_a_ref_where_the_engine_would() {
    let cases = [
        ("rust-dev:1.0", "rust-dev"),
        ("localhost:5000/team/img", "localhost:5000/team/img"),
        ("rust-dev", "rust-dev"),
    ];
    for (input, expected_repo) in cases {
        let temp = super::temporary_build_tag(&super::ImageTag::new(input));
        let (repo, tag) = temp.as_str().rsplit_once(':').expect("tagged");
        assert_eq!(repo, expected_repo, "for {input}");
        assert!(!tag.contains('/'), "a tag may not contain a slash: {tag}");
    }
}

/// Build-source config whose context is `ctx`, repo_root irrelevant because
/// an absolute context resolves as itself ([`super::resolve_against`]).
fn session_dir_test_cfg(ctx: &Path) -> ImageConfig {
    ImageConfig::from_dockerfile(ctx.join("Dockerfile"), ctx)
}

/// #909: an `image-name` source builds nothing, so it has no context a
/// session directory could collide with.
#[tokio::test]
async fn refuse_session_dir_skips_an_image_name_source() {
    let ctx = make_ctx(&[]);
    let cfg = ImageConfig::from_image_name("ghcr.io/example/tool:1");
    let outside = ctx.path().join("sessions/auto123");

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &outside, &outside)
        .await
        .expect("an image-name source has no context to collide with");
}

/// #909: a directory outside the context entirely is never a conflict, git
/// context or not.
#[tokio::test]
async fn refuse_session_dir_allows_a_directory_outside_the_context() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let elsewhere = tempfile::tempdir().expect("tempdir");
    let dir = elsewhere.path().join("sessions/auto123");

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect("a directory outside the context is never a conflict");
}

/// #909's central case: a non-git context has no ignore mechanism at all, so
/// every directory inside it -- explicit or an auto-allocated one under a
/// session root -- conflicts. The directory need not exist yet: the whole
/// point is to refuse before a fresh session has created it.
#[tokio::test]
async fn refuse_session_dir_refuses_inside_a_non_git_context() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let dir = ctx_canon.join("sessions").join("auto123");
    assert!(!dir.exists(), "the directory must not exist yet");

    let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect_err("a session directory inside an un-ignorable context must be refused");
    assert!(
        matches!(
            &err,
            OutrigError::SessionDirInBuildContext { image, dir: d, context, git_context: false, context_root: false, whole_tree: false }
                if image == "tool" && d == &dir && context == &ctx_canon
        ),
        "got {err}"
    );
}

/// #1022: ignore files have no effect outside Git. Both refusals must offer
/// relocation alone, even after the user adds the previously suggested rule.
#[tokio::test]
async fn session_path_non_git_remedy_only_offers_relocation() {
    for ignore in [None, Some("/sessions/\n/registry/\n")] {
        let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
        if let Some(ignore) = ignore {
            std::fs::write(ctx.path().join(".gitignore"), ignore).unwrap();
        }
        let root = std::fs::canonicalize(ctx.path()).unwrap();
        let cfg = session_dir_test_cfg(&root);
        let dir = root.join("sessions/auto123");
        let entry = root.join("registry/auto123");
        let errors = [
            refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
                .await
                .expect_err("non-Git session directory must be refused"),
            super::refuse_session_registry_entry_in_build_context(
                "tool",
                &cfg,
                Path::new("/"),
                &entry,
                &entry,
            )
            .await
            .expect_err("non-Git registry entry must be refused"),
        ];
        for (err, relocation) in errors
            .into_iter()
            .zip(["--session-dir or --session-root", "--session-root"])
        {
            let message = err.to_string();
            assert_eq!(
                message.split_once("help: ").unwrap().1,
                format!("pass {relocation} outside the build context"),
                "{message}",
            );
        }
    }
}

/// A build context inherits Git ownership from an ancestor, and still offers
/// the ignore remedy even without a `.git` entry at the context root (#1022).
#[tokio::test]
async fn session_path_nested_git_context_retains_ignore_remedy() {
    let repo = make_ctx(&[("context/Dockerfile", "FROM alpine\n")]);
    git_init(repo.path());
    let root = std::fs::canonicalize(repo.path().join("context")).unwrap();
    let cfg = session_dir_test_cfg(&root);
    let dir = root.join("sessions/auto123");
    let entry = root.join("registry/auto123");
    let errors = [
        refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
            .await
            .expect_err("unignored session directory must be refused"),
        super::refuse_session_registry_entry_in_build_context(
            "tool",
            &cfg,
            Path::new("/"),
            &entry,
            &entry,
        )
        .await
        .expect_err("unignored registry entry must be refused"),
    ];
    for err in errors {
        let message = err.to_string();
        assert!(message.contains(".gitignore"), "{message}");
        assert!(message.contains("retain a non-ignored input"), "{message}");
    }
}

/// #909: an explicit `--session-dir` landing exactly on the context root is
/// refused too -- there is no relative path to test a rule against, and
/// nothing excludes a context from its own build.
#[tokio::test]
async fn refuse_session_dir_refuses_the_context_root_itself() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &ctx_canon, &ctx_canon)
        .await
        .expect_err("the context root itself cannot be excluded from its own build");
}

/// #1033: the context root is never subject to ignore rules, even when its
/// repository is an ancestor and the Dockerfile sits outside an empty context.
#[tokio::test]
async fn session_dir_at_git_owned_context_root_only_offers_relocation() {
    let repo = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/context/\n"),
    ]);
    git_init(repo.path());
    let context = repo.path().join("context");
    std::fs::create_dir(&context).unwrap();
    let root = std::fs::canonicalize(&context).unwrap();
    let cfg = ImageConfig::from_dockerfile(repo.path().join("Dockerfile"), &context);

    let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &root, &root)
        .await
        .expect_err("the context root cannot be excluded by Git ignore rules");
    assert!(matches!(
        &err,
        OutrigError::SessionDirInBuildContext {
            git_context: true,
            context_root: true,
            whole_tree: false,
            ..
        }
    ));
    let message = err.to_string();
    assert_eq!(
        message.split_once("help: ").unwrap().1,
        "pass --session-dir or --session-root outside the build context",
        "{message}",
    );
}

/// #909: in a git context, a `.gitignore` rule that excludes the directory
/// takes it out of what is hashed -- the same `--exclude-standard` set
/// [`hash_git_tree`] honors -- and there is nothing to refuse.
#[tokio::test]
async fn refuse_session_dir_allows_a_gitignored_directory() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/sessions/\n"),
    ]);
    git_init(ctx.path());
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    assert_ignored(&ctx_canon, "sessions/auto123");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let dir = ctx_canon.join("sessions").join("auto123");

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect("a gitignored directory is excluded from the context, not a conflict");
}

/// #999: excluding a session path can leave the tree with no admitted input.
/// The first refusal must explain both steps of the remedy, before the user
/// adds the ignore rule and hits the whole-tree fallback on retry.
#[tokio::test]
async fn session_path_ignore_remedy_mentions_non_ignored_input_before_retry() {
    let ctx = make_ctx(&[]);
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    std::fs::write(root.join("Dockerfile"), "FROM alpine\n").unwrap();
    // The only unignored paths are the future session directory and registry entry.
    std::fs::write(
        root.join(".gitignore"),
        "*\n!sessions/\n!sessions/**\n!registry/\n!registry/**\n",
    )
    .unwrap();
    let cfg = session_dir_test_cfg(&root);
    let dir = root.join("sessions/auto123");
    let entry = root.join("registry/auto123");
    assert_not_ignored(&root, "sessions/auto123");
    assert_not_ignored(&root, "registry/auto123");

    let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect_err("unignored session directory must be refused");
    assert!(matches!(
        err,
        OutrigError::SessionDirInBuildContext {
            whole_tree: false,
            ..
        }
    ));
    let message = err.to_string();
    assert!(message.contains("add it to .gitignore"), "{message}");
    assert!(message.contains("retain a non-ignored input"), "{message}");

    let err = super::refuse_session_registry_entry_in_build_context(
        "tool",
        &cfg,
        Path::new("/"),
        &entry,
        &entry,
    )
    .await
    .expect_err("unignored registry entry must be refused");
    assert!(matches!(
        err,
        OutrigError::SessionRegistryEntryInBuildContext {
            whole_tree: false,
            ..
        }
    ));
    let message = err.to_string();
    assert!(
        message.contains("file-shaped entries in .gitignore"),
        "{message}"
    );
    assert!(message.contains("retain a non-ignored input"), "{message}");

    // Following only the ignore advice still fails, with the whole-tree reason.
    std::fs::write(root.join(".gitignore"), "*\n").unwrap();
    let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect_err("all-ignored context hashes the whole tree");
    assert!(matches!(
        err,
        OutrigError::SessionDirInBuildContext {
            whole_tree: true,
            ..
        }
    ));
    let err = super::refuse_session_registry_entry_in_build_context(
        "tool",
        &cfg,
        Path::new("/"),
        &entry,
        &entry,
    )
    .await
    .expect_err("all-ignored context hashes the whole tree");
    assert!(matches!(
        err,
        OutrigError::SessionRegistryEntryInBuildContext {
            whole_tree: true,
            ..
        }
    ));

    // Following the complete advice allows both paths to be excluded.
    std::fs::write(root.join(".gitignore"), "*\n!keep\n").unwrap();
    std::fs::write(root.join("keep"), "context input").unwrap();
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect("ignored session directory with a surviving input is safe");
    super::refuse_session_registry_entry_in_build_context(
        "tool",
        &cfg,
        Path::new("/"),
        &entry,
        &entry,
    )
    .await
    .expect("ignored registry entry with a surviving input is safe");
}

/// #920: ignore matches do not exclude session writes when the hasher
/// falls back to the whole tree. This applies at the context root and at
/// nested repository boundaries, and to file-shaped registry entries too.
#[tokio::test]
async fn session_paths_are_refused_when_all_context_files_are_ignored() {
    for nested in [false, true] {
        for tracked in [false, true] {
            let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
            git_init(ctx.path());
            let ctx_canon = std::fs::canonicalize(ctx.path()).unwrap();
            let tree = if nested {
                let tree = ctx_canon.join("vendor/lib");
                std::fs::create_dir_all(&tree).unwrap();
                tree
            } else {
                ctx_canon.clone()
            };
            if nested {
                std::fs::write(tree.join("input"), "content").unwrap();
                git_init(&tree);
            }
            if !tracked {
                git(&tree, &["rm", "-q", "-r", "--cached", "."]);
            }
            // Even force-added/tracked files are excluded by the hasher.
            std::fs::write(tree.join(".gitignore"), "*\n").unwrap();
            let cfg = session_dir_test_cfg(&ctx_canon);
            let dir = tree.join("sessions/auto123");
            let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
                .await
                .expect_err("the whole-tree fallback includes ignored session writes");
            let message = err.to_string();
            assert!(message.contains("tree is hashed whole"), "{message}");
            assert!(
                message.contains("pass --session-dir or --session-root outside"),
                "{message}"
            );
            assert!(message.contains("retain a non-ignored input"), "{message}");
            assert!(!message.contains("nothing excludes"), "{message}");
            assert!(!message.contains(".gitignore"), "{message}");
            assert!(
                matches!(err, OutrigError::SessionDirInBuildContext { dir: got, whole_tree: true, .. } if got == dir)
            );
            assert!(!tree.join("sessions").exists(), "probe must clean up");

            let entry = tree.join("registry/auto123");
            let err = super::refuse_session_registry_entry_in_build_context(
                "tool",
                &cfg,
                Path::new("/"),
                &entry,
                &entry,
            )
            .await
            .expect_err("the fallback also includes ignored registry symlinks");
            let message = err.to_string();
            assert!(message.contains("tree is hashed whole"), "{message}");
            assert!(message.contains("pass --session-root outside"), "{message}");
            assert!(message.contains("retain a non-ignored input"), "{message}");
            assert!(!message.contains("--session-dir"), "{message}");
            assert!(!message.contains("nothing excludes"), "{message}");
            assert!(!message.contains(".gitignore"), "{message}");
            assert!(
                matches!(err, OutrigError::SessionRegistryEntryInBuildContext { entry: got, whole_tree: true, .. } if got == entry)
            );
            assert!(!tree.join("registry").exists(), "probe must clean up");

            // Exercise the recommended remedy in the tree whose rules were
            // overridden, including when it is a nested repository.
            std::fs::write(tree.join(".gitignore"), "*\n!keep\n").unwrap();
            std::fs::write(tree.join("keep"), "non-ignored build input").unwrap();
            refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
                .await
                .expect("retaining a non-ignored input restores the directory exemption");
            super::refuse_session_registry_entry_in_build_context(
                "tool",
                &cfg,
                Path::new("/"),
                &entry,
                &entry,
            )
            .await
            .expect("retaining a non-ignored input restores the registry exemption");
            assert!(!tree.join("sessions").exists(), "probe must clean up");
            assert!(!tree.join("registry").exists(), "probe must clean up");
        }
    }
}

/// A context beneath an ignored parent also uses the whole-tree fallback.
/// A deleted tracked path must not count as a surviving non-ignored input.
#[tokio::test]
async fn session_guard_fallback_uses_only_existing_context_entries() {
    let repo = make_ctx(&[
        (".gitignore", "/build/\n"),
        ("build/Dockerfile", "FROM alpine\n"),
    ]);
    git_init(repo.path());
    let root = std::fs::canonicalize(repo.path()).unwrap();
    let context = root.join("build");
    let cfg = session_dir_test_cfg(&context);
    let dir = context.join("sessions/auto123");
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect_err("a context ignored by its parent is hashed whole");
    assert!(!context.join("sessions").exists());

    // The index still lists .gitignore, but it is no longer a build input.
    // Only the ignored Dockerfile survives; ignore rules live outside the context.
    std::fs::write(root.join(".git/info/exclude"), "/build/\n/sessions/\n").unwrap();
    std::fs::remove_file(root.join(".gitignore")).unwrap();
    let cfg = session_dir_test_cfg(&root);
    let dir = root.join("sessions/auto123");
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect_err("a vanished index entry cannot disable the whole-tree fallback");
    assert!(!root.join("sessions").exists());
}

/// #909: the same git context with no rule excluding the directory still
/// refuses it -- a `.gitignore` elsewhere in the repo does not reach it.
#[tokio::test]
async fn refuse_session_dir_refuses_an_unignored_directory_in_a_git_context() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/target/\n"),
    ]);
    git_init(ctx.path());
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    assert_not_ignored(&ctx_canon, "sessions/auto123");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let dir = ctx_canon.join("sessions").join("auto123");

    let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect_err("nothing excludes this directory from the context");
    assert!(
        matches!(&err, OutrigError::SessionDirInBuildContext { .. }),
        "got {err}"
    );
}

/// #909 review: an explicit `--session-dir` landing exactly on a
/// directory-only `.gitignore` rule (`/sessions/`, not a wildcard) is
/// excluded, even though it does not exist yet. `git check-ignore` cannot
/// tell a nonexistent path would have been a directory unless it is asked
/// about a real one, which is why `directory_is_ignored` creates it first.
#[tokio::test]
async fn refuse_session_dir_allows_a_gitignored_directory_that_does_not_exist_yet() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/sessions/\n"),
    ]);
    git_init(ctx.path());
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let dir = ctx_canon.join("sessions");
    assert!(!dir.exists(), "the directory must not exist yet");

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect("a gitignored directory is excluded even before it is created");
    assert!(
        !dir.exists(),
        "the probe must not leave behind what it created to ask the question"
    );
}

/// #909 review: a `sessions/*` rule excludes every child of `sessions/`
/// without excluding `sessions` itself, so checking the session root (what
/// an earlier version of this guard did for an auto-allocated session) and
/// checking the actual `<root>/<sid>` child disagree -- the caller has to
/// pass the child, not the root, or every auto-allocated session is refused
/// even though its real directory would have been excluded.
#[tokio::test]
async fn refuse_session_dir_root_and_child_disagree_under_a_wildcard_rule() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/sessions/*\n"),
    ]);
    git_init(ctx.path());
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let root = ctx_canon.join("sessions");
    let child = root.join("20260501T134412-3f2ad11c");
    std::fs::create_dir_all(&child).unwrap();
    assert_not_ignored(&ctx_canon, "sessions");
    assert_ignored(&ctx_canon, "sessions/20260501T134412-3f2ad11c");

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &root, &root)
        .await
        .expect_err("the session root itself is not excluded by a children-only rule");
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &child, &child)
        .await
        .expect("an auto-allocated session's own directory is excluded");
}

/// #909 review: a session directory under an *initialized* nested
/// repository (a submodule, in the shape `nested_repo_in_context_is_hashed`
/// already pins) is excluded by that nested repository's own `.gitignore`,
/// the same rule `hash_git_tree` honors when it recurses into one. Asking
/// the outer repository about a path across that boundary is refused by git
/// itself; the probe has to run from inside the nested one.
#[tokio::test]
async fn refuse_session_dir_allows_a_directory_a_nested_repository_ignores() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    git_init(ctx.path());
    let sub = ctx.path().join("vendor/lib");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("lib.txt"), "v1").unwrap();
    std::fs::write(sub.join(".gitignore"), "/sessions/\n").unwrap();
    git_init(&sub);

    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);
    let dir = ctx_canon.join("vendor/lib/sessions");

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect("a directory the nested repository ignores is excluded");
}

/// #909 review: a session directory whose name begins with `-` is still
/// read as a path, not parsed as a `git` option, because the probe never
/// hands git a dash-leading operand positionally without a `--` ahead of
/// it, and asks the parent directory rather than passing the name as `-C`'s
/// own argument.
#[tokio::test]
async fn refuse_session_dir_handles_a_directory_name_starting_with_a_dash() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/-sessions/\n"),
    ]);
    git_init(ctx.path());
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let dir = ctx_canon.join("-sessions");
    assert!(!dir.exists(), "the directory must not exist yet");
    // A directory-only rule needs a real directory to match against (see
    // `refuse_session_dir_allows_a_gitignored_directory_that_does_not_exist_yet`),
    // so the ground truth is pinned only after this call, which creates and
    // removes it as it asks.
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect("a dash-leading directory name must not be misread as a git option");
    std::fs::create_dir(&dir).unwrap();
    assert_ignored(&ctx_canon, "-sessions");
}

/// #909 review: a session directory whose name begins with `:` is still read
/// as a path, not as pathspec magic (`:(glob)...`, `:!...`) -- `--` stops
/// git reading it as an *option*, but not as *magic*, which is why the probe
/// also prefixes the basename with `./` to force the plain-path reading.
#[tokio::test]
async fn refuse_session_dir_handles_a_directory_name_starting_with_a_colon() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/:sessions/\n"),
    ]);
    git_init(ctx.path());
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let dir = ctx_canon.join(":sessions");
    assert!(!dir.exists(), "the directory must not exist yet");

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect("a colon-leading directory name must not be read as pathspec magic");

    // `assert_ignored` asks with a bare basename, which a leading `:` reads
    // as pathspec magic rather than a path and so misjudges the same way the
    // probe would without its own `./` prefix; ask the way the probe does.
    std::fs::create_dir(&dir).unwrap();
    let status = Command::new("git")
        .current_dir(&ctx_canon)
        .args(["check-ignore", "-q", "--no-index", "--", "./:sessions"])
        .status()
        .expect("spawn git");
    assert!(
        status.success(),
        ":sessions must be gitignored once asked as a literal path"
    );
}

/// #909 review: an ignored directory whose name is itself a glob (`cache*`)
/// must not be answered against some unrelated *tracked* file the glob
/// happens to match -- `cache.txt` here -- which `check-ignore` would
/// otherwise read the question against instead of the untracked directory,
/// and answer "not excluded" because tracked content never is. `--no-index`
/// keeps the question off the index (and so off `cache.txt`) entirely.
#[tokio::test]
async fn refuse_session_dir_is_not_confused_by_a_tracked_file_matching_its_glob() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/cache\\*/\n"),
        ("cache.txt", "tracked, and not what is being asked about\n"),
    ]);
    git_init(ctx.path());
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    let cfg = session_dir_test_cfg(&ctx_canon);

    let dir = ctx_canon.join("cache*");
    assert!(!dir.exists(), "the directory must not exist yet");

    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect("a glob-named directory must be judged on its own ignore rule");

    // The shared `assert_ignored` helper asks the same question the probe
    // must not: a bare `check-ignore -- cache*`, with no `--no-index`, reads
    // the glob against the index, matches the tracked `cache.txt` instead of
    // the untracked directory, and wrongly answers "not ignored" -- which
    // would make this test's ground truth as confused as the bug it pins.
    // `--no-index` is what keeps it honest.
    std::fs::create_dir(&dir).unwrap();
    let status = Command::new("git")
        .current_dir(&ctx_canon)
        .args(["check-ignore", "-q", "--no-index", "--", "./cache*"])
        .status()
        .expect("spawn git");
    assert!(
        status.success(),
        "cache* must be gitignored once --no-index asks honestly"
    );
}

/// #909 review: `check_ignore_cmd`'s own env overrides are part of the
/// command it builds, not contingent on anything about the call site --
/// checked directly, without a `git` to run against.
#[test]
fn check_ignore_cmd_pins_off_all_four_pathspec_magic_modes() {
    let cmd = check_ignore_cmd(Path::new("/some/context"), Path::new("sessions"));
    assert_eq!(
        cmd.hidden_env(),
        [
            ("GIT_LITERAL_PATHSPECS".to_string(), "0".to_string()),
            ("GIT_GLOB_PATHSPECS".to_string(), "0".to_string()),
            ("GIT_NOGLOB_PATHSPECS".to_string(), "0".to_string()),
            ("GIT_ICASE_PATHSPECS".to_string(), "0".to_string()),
        ],
        "every pathspec-magic mode must be pinned off, not left to the ambient environment"
    );
    let argv = cmd.exec_args();
    assert!(
        argv.iter().any(|a| a == "--no-index"),
        "argv must ask off the index: {argv:?}"
    );
    assert!(
        argv.last()
            .is_some_and(|a| a.to_string_lossy().starts_with("./")),
        "the basename must be prefixed, not bare: {argv:?}"
    );
}

/// #909 review: the four `GIT_*_PATHSPECS` variables are each read by `git`
/// itself; `check-ignore` refuses outright (exit 128) if any is on, which an
/// environment outrig's own process did not set itself -- inherited from
/// whatever started it -- could still carry. Proven by running the exact
/// command `check_ignore_cmd` builds in a *child* that has one set, rather
/// than mutating this test binary's own environment, which every other
/// test's own `git` calls would then share.
#[tokio::test]
async fn check_ignore_cmd_still_answers_under_an_inherited_pathspec_mode() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/sessions/\n"),
    ]);
    git_init(ctx.path());
    let ctx_canon = std::fs::canonicalize(ctx.path()).expect("canonicalize ctx");
    std::fs::create_dir(ctx_canon.join("sessions")).unwrap();

    let cmd = check_ignore_cmd(&ctx_canon, Path::new("sessions"));

    for inherited in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        let status = std::process::Command::new(cmd.program)
            .args(cmd.exec_args())
            // Set first, as an inherited setting would already be present
            // before outrig's own overrides are applied; `cmd.hidden_env()`
            // after it is what proves those overrides are the ones that
            // land, whichever order a real spawn applies them in.
            .env(inherited, "1")
            .envs(cmd.hidden_env())
            .status()
            .expect("spawn git");
        assert!(
            status.success(),
            "{inherited}=1 (as if inherited) must not defeat check-ignore's own overrides"
        );
    }
}

/// #919: the registry entry is a symlink, not a directory, even though its
/// target holds the session. Probe missing parents without leaving them behind.
#[tokio::test]
async fn refuse_session_registry_entry_obeys_file_shaped_ignore_rules() {
    for (rule, allowed) in [
        ("", false),
        ("/roots/\n", true),
        ("/roots/*\n", true),
        ("/roots/*/\n", false),
    ] {
        let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), (".gitignore", rule)]);
        git_init(ctx.path());
        let root = std::fs::canonicalize(ctx.path()).unwrap();
        let entry = root.join("roots/auto123");
        let result = super::refuse_session_registry_entry_in_build_context(
            "tool",
            &session_dir_test_cfg(&root),
            Path::new("/"),
            &entry,
            &entry,
        )
        .await;
        assert_eq!(result.is_ok(), allowed, "rule {rule:?}: {result:?}");
        if let Err(err) = result {
            assert!(
                matches!(err, OutrigError::SessionRegistryEntryInBuildContext { entry: path, .. } if path == entry)
            );
        }
        assert!(
            !root.join("roots").exists(),
            "probe must remove missing parents"
        );
    }
}

#[tokio::test]
async fn refuse_session_registry_entry_checks_the_owning_nested_repo() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/nested/roots/\n"),
    ]);
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    let nested = root.join("nested");
    std::fs::create_dir(&nested).unwrap();
    git_init(&nested);
    let entry = nested.join("roots/auto123");
    let cfg = session_dir_test_cfg(&root);
    for (rule, allowed) in [("", false), ("/roots/*\n", true)] {
        std::fs::write(nested.join(".gitignore"), rule).unwrap();
        let result = super::refuse_session_registry_entry_in_build_context(
            "tool",
            &cfg,
            Path::new("/"),
            &entry,
            &entry,
        )
        .await;
        assert_eq!(result.is_ok(), allowed, "rule {rule:?}: {result:?}");
        assert!(!nested.join("roots").exists());
    }
}

#[tokio::test]
async fn refuse_session_registry_entry_skips_external_and_non_build_sources() {
    let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("roots/auto123");
    super::refuse_session_registry_entry_in_build_context(
        "tool",
        &session_dir_test_cfg(&root),
        Path::new("/"),
        &outside,
        &outside,
    )
    .await
    .unwrap();
    let entry = root.join("roots/auto123");
    super::refuse_session_registry_entry_in_build_context(
        "tool",
        &ImageConfig::from_image_name("alpine"),
        Path::new("/"),
        &entry,
        &entry,
    )
    .await
    .unwrap();
    let err = super::refuse_session_registry_entry_in_build_context(
        "tool",
        &session_dir_test_cfg(&root),
        Path::new("/"),
        &entry,
        &entry,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, OutrigError::SessionRegistryEntryInBuildContext { entry: path, .. } if path == entry)
    );
    assert!(!root.join("roots").exists());
}

#[tokio::test]
async fn session_probe_refuses_lexical_nested_target() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM scratch\nCOPY meta/selected /selected\n"),
        (".gitignore", "/real/\n/sessions/\n"),
        ("real/sub/.keep", ""),
    ]);
    std::os::unix::fs::symlink("real/sub", ctx.path().join("meta")).unwrap();
    std::os::unix::fs::symlink("../sessions", ctx.path().join("real/sub/selected")).unwrap();
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    let dir = root.join("sessions/new/session");
    let cfg = session_dir_test_cfg(&root);
    let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .expect_err("lexical referent reaches session writes");
    assert!(
        matches!(err, OutrigError::SessionPathViaSymlinkInBuildContext { .. }),
        "{err}"
    );
}

/// #921: ignoring the session's real path is insufficient when COPY can reach
/// it through a link admitted by git. Probe before creating even the leaf.
#[tokio::test]
async fn session_paths_are_refused_when_reached_by_admitted_symlinks() {
    for (name, target) in [
        ("parent", "sessions"),
        ("exact", "sessions/new/session"),
        ("absolute", "/sessions"),
        ("clamped", "../../sessions"),
        ("chain", "hidden/bridge"),
        ("nested_link", "other"),
    ] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM alpine\n"),
            (".gitignore", "/sessions/\n/hidden/\n"),
        ]);
        git_init(ctx.path());
        let root = std::fs::canonicalize(ctx.path()).unwrap();
        std::fs::create_dir(root.join("hidden")).unwrap();
        std::os::unix::fs::symlink("../sessions", root.join("hidden/bridge")).unwrap();
        std::fs::create_dir(root.join("other")).unwrap();
        std::os::unix::fs::symlink("../sessions", root.join("other/back")).unwrap();
        // In this case the inner link is not independently admitted by git.
        std::fs::write(root.join("other/.gitignore"), "back\n").unwrap();
        std::os::unix::fs::symlink(target, root.join("alias")).unwrap();
        let dir = root.join("sessions/new/session");
        let cfg = session_dir_test_cfg(&root);
        let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
            .await
            .expect_err(name);
        assert!(
            matches!(&err, OutrigError::SessionPathViaSymlinkInBuildContext {
                image, path, link, context,
            } if image == "tool" && path == &dir && link == &root.join("alias") && context == &root),
            "{name}: {err}"
        );
        let message = err.to_string();
        assert!(message.contains(&dir.display().to_string()), "{message}");
        assert!(
            message.contains(&root.join("alias").display().to_string()),
            "{message}"
        );
        assert!(
            !root.join("sessions").exists(),
            "probe must undo temporary directories"
        );
    }
}

#[tokio::test]
async fn session_symlink_probe_honors_nested_repository_boundaries() {
    for whole_tree in [false, true] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM alpine\n"),
            (".gitignore", "/sessions/\n"),
            (
                "nested/.gitignore",
                if whole_tree { "*\n" } else { "unrelated\n" },
            ),
        ]);
        git_init(ctx.path());
        git_init(&ctx.path().join("nested"));
        let root = std::fs::canonicalize(ctx.path()).unwrap();
        std::os::unix::fs::symlink("../sessions", root.join("nested/alias")).unwrap();
        let dir = root.join("sessions/new");
        let err = refuse_session_dir_in_build_context(
            "tool",
            &session_dir_test_cfg(&root),
            Path::new("/"),
            &dir,
            &dir,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, OutrigError::SessionPathViaSymlinkInBuildContext { link, .. }
            if link == root.join("nested/alias"))
        );
        assert!(!root.join("sessions").exists());
    }
}

#[tokio::test]
async fn session_symlink_probe_allows_ignored_unrelated_and_looping_aliases() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/sessions/\n/alias\n/nested/\n"),
    ]);
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    std::os::unix::fs::symlink("sessions", root.join("alias")).unwrap();
    std::os::unix::fs::symlink("unrelated", root.join("dangling")).unwrap();
    std::os::unix::fs::symlink("loop-b", root.join("loop-a")).unwrap();
    std::os::unix::fs::symlink("loop-a", root.join("loop-b")).unwrap();
    std::fs::create_dir(root.join("nested")).unwrap();
    git_init(&root.join("nested"));
    std::os::unix::fs::symlink("../sessions", root.join("nested/alias")).unwrap();
    let dir = root.join("sessions/new");
    refuse_session_dir_in_build_context(
        "tool",
        &session_dir_test_cfg(&root),
        Path::new("/"),
        &dir,
        &dir,
    )
    .await
    .unwrap();
    assert!(!root.join("sessions").exists());
}

#[tokio::test]
async fn session_registry_entry_is_refused_through_an_admitted_alias() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/sessions/*\n"),
    ]);
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    std::os::unix::fs::symlink("sessions", root.join("alias")).unwrap();
    let entry = root.join("sessions/new");
    let err = super::refuse_session_registry_entry_in_build_context(
        "tool",
        &session_dir_test_cfg(&root),
        Path::new("/"),
        &entry,
        &entry,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, OutrigError::SessionPathViaSymlinkInBuildContext { path, link, .. }
        if path == entry && link == root.join("alias"))
    );
    assert!(!root.join("sessions").exists());
}

#[tokio::test]
async fn session_alias_really_includes_ignored_session_writes_in_the_key() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\nCOPY alias /sessions\n"),
        (".gitignore", "/sessions/\n"),
    ]);
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    let dir = root.join("sessions/new");
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink("sessions", root.join("alias")).unwrap();
    let cfg = session_dir_test_cfg(&root);
    let err = refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        OutrigError::SessionPathViaSymlinkInBuildContext { .. }
    ));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    // Without the refusal, session creation after keying invalidates the build.
    let before = key(&root.join("Dockerfile"), &BTreeMap::new(), &root).await;
    std::fs::write(dir.join("session.json"), "{}").unwrap();
    let after = key(&root.join("Dockerfile"), &BTreeMap::new(), &root).await;
    assert_ne!(before, after);
}

/// Assert that a link's absent referent stays absent after session-owned writes.
async fn assert_session_writes_leave_alias_key_stable(target: &str) {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/sessions/\n"),
    ]);
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    std::os::unix::fs::symlink(target, root.join("alias")).unwrap();
    let dir = root.join("sessions/new");
    let cfg = session_dir_test_cfg(&root);
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .unwrap_or_else(|err| panic!("{target}: {err}"));
    assert!(
        !root.join("sessions").exists(),
        "probe must undo temporary directories"
    );
    let before = key(&root.join("Dockerfile"), &BTreeMap::new(), &root).await;
    std::fs::create_dir_all(dir.join("logs")).unwrap();
    std::fs::write(dir.join("session.json"), "{}").unwrap();
    std::fs::write(dir.join("outrig-enter"), "launcher").unwrap();
    std::fs::write(dir.join("logs/container.log"), "build output").unwrap();
    std::fs::write(dir.join("logs/network.jsonl"), "network audit").unwrap();
    std::fs::write(dir.join("logs/fs.stderr"), "MCP stderr").unwrap();
    std::fs::write(dir.join("logs/subagent-parent.log"), "parent transcript").unwrap();
    std::fs::create_dir(dir.join("logs/subagent-parent")).unwrap();
    std::fs::write(
        dir.join("logs/subagent-parent/subagent-child.log"),
        "child transcript",
    )
    .unwrap();
    let after = key(&root.join("Dockerfile"), &BTreeMap::new(), &root).await;
    assert_eq!(
        before, after,
        "{target}: session writes must not change the key"
    );
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &dir, &dir)
        .await
        .unwrap_or_else(|err| panic!("{target} after session writes: {err}"));
}

/// Review of #921: absent children that no session write creates must not
/// defeat an ignore rule.
#[tokio::test]
async fn session_symlink_probe_allows_unwritten_descendants() {
    for target in [
        "sessions/new/unused",
        "sessions/new/logs-unused",
        "sessions/new/session.json/unused",
        "sessions/new/outrig-enter/unused",
    ] {
        assert_session_writes_leave_alias_key_stable(target).await;
    }
}

/// A log file cannot acquire children, even when it does not exist yet.
#[tokio::test]
async fn session_symlink_probe_allows_descendants_of_log_files() {
    for target in [
        "sessions/new/logs/container.log/unused",
        "sessions/new/logs/network.jsonl/unused",
        "sessions/new/logs/fs.stderr/unused",
        "sessions/new/logs/subagent-parent.log/unused",
        "sessions/new/logs/subagent-parent/subagent-child.log/unused",
    ] {
        assert_session_writes_leave_alias_key_stable(target).await;
    }
}

/// TreeHasher::referent treats a failed stat, including ENOTDIR, as absent.
#[tokio::test]
async fn session_symlink_probe_allows_unresolvable_referents() {
    assert_session_writes_leave_alias_key_stable("Dockerfile/x").await;
}

#[tokio::test]
async fn session_symlink_probe_refuses_session_owned_descendants() {
    for child in [
        "session.json",
        "outrig-enter",
        "logs",
        "logs/container.log",
        "logs/network.jsonl",
        "logs/fs.stderr",
        "logs/subagent-parent.log",
        "logs/subagent-parent",
        "logs/subagent-parent/subagent-child.log",
    ] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM alpine\n"),
            (".gitignore", "/sessions/\n"),
        ]);
        git_init(ctx.path());
        let root = std::fs::canonicalize(ctx.path()).unwrap();
        std::os::unix::fs::symlink(format!("sessions/new/{child}"), root.join("alias")).unwrap();
        let dir = root.join("sessions/new");
        let err = refuse_session_dir_in_build_context(
            "tool",
            &session_dir_test_cfg(&root),
            Path::new("/"),
            &dir,
            &dir,
        )
        .await
        .expect_err(child);
        assert!(
            matches!(err, OutrigError::SessionPathViaSymlinkInBuildContext { .. }),
            "{err}"
        );
        assert!(!root.join("sessions").exists());
    }
}

#[tokio::test]
async fn session_symlink_probe_keeps_errors_for_admitted_paths() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        (".gitignore", "/sessions/\n"),
        ("blocked/tracked", "input"),
    ]);
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    std::fs::remove_dir_all(root.join("blocked")).unwrap();
    std::fs::write(root.join("blocked"), "not a directory").unwrap();
    let dir = root.join("sessions/new");
    let err = refuse_session_dir_in_build_context(
        "tool",
        &session_dir_test_cfg(&root),
        Path::new("/"),
        &dir,
        &dir,
    )
    .await
    .expect_err("an admitted path's ENOTDIR is not an absent referent");
    assert!(err.to_string().contains("blocked/tracked"), "{err}");
    assert!(!root.join("sessions").exists());
    CacheKey::compute(&root.join("Dockerfile"), &BTreeMap::new(), &root)
        .await
        .expect_err("the hasher also fails on the admitted path");
}

/// #1026: admission must see the same index-backed rules as the hasher,
/// without letting tracked glob matches answer for a literal session path.
#[tokio::test]
async fn session_admission_honors_missing_skip_worktree_rules() {
    for prefix in ["", "ctx/", "nested/"] {
        for name in [
            "sessions",
            "cache*",
            "[.]gitignore",
            ":sessions",
            "-sessions",
        ] {
            let rule = format!("/{}/\n", name.replace('*', "\\*").replace('[', "\\["));
            let ignore = format!("{prefix}.gitignore");
            let dockerfile = format!("{prefix}Dockerfile");
            let ctx = make_ctx(&[
                ("Dockerfile", "FROM alpine\n"),
                (&dockerfile, "FROM alpine\n"),
                (&ignore, &rule),
                (&format!("{prefix}cache-one"), "tracked glob collision"),
            ]);
            git_init(ctx.path());
            let root = std::fs::canonicalize(ctx.path()).unwrap();
            let tree = root.join(prefix);
            if prefix == "nested/" {
                git(&root, &["rm", "-q", "-r", "--cached", "nested"]);
                git_init(&tree);
            }
            git(&tree, &["update-index", "--skip-worktree", ".gitignore"]);
            std::fs::remove_file(tree.join(".gitignore")).unwrap();
            let index = tree.join(".git/index");
            let index = if index.exists() {
                index
            } else {
                root.join(".git/index")
            };
            let index_before = std::fs::read(&index).unwrap();
            // Exercise a subdirectory context as well as a nested repository.
            let context = if prefix == "ctx/" {
                tree.clone()
            } else {
                root.clone()
            };
            let dir = tree.join(name);
            let before = key(&root.join("Dockerfile"), &BTreeMap::new(), &context).await;
            refuse_session_dir_in_build_context(
                "tool",
                &session_dir_test_cfg(&context),
                Path::new("/"),
                &dir,
                &dir,
            )
            .await
            .expect("index-backed directory rule must admit the session");
            assert!(!dir.exists(), "admission must remove its probe directory");
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("session.json"), "session writes").unwrap();
            assert_eq!(
                before,
                key(&root.join("Dockerfile"), &BTreeMap::new(), &context).await,
                "prefix {prefix:?}, name {name:?}"
            );
            assert_eq!(index_before, std::fs::read(&index).unwrap());
            assert!(!tree.join(".gitignore").exists());
        }
    }
}

#[tokio::test]
async fn session_admission_index_rules_preserve_file_shape_and_negation() {
    for (rule, allowed) in [
        ("/roots/\n", true),
        ("/roots/*\n", true),
        ("/roots/*/\n", false),
    ] {
        let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), (".gitignore", rule)]);
        git_init(ctx.path());
        let root = std::fs::canonicalize(ctx.path()).unwrap();
        git(&root, &["update-index", "--skip-worktree", ".gitignore"]);
        std::fs::remove_file(root.join(".gitignore")).unwrap();
        let entry = root.join("roots/auto123");
        let result = super::refuse_session_registry_entry_in_build_context(
            "tool",
            &session_dir_test_cfg(&root),
            Path::new("/"),
            &entry,
            &entry,
        )
        .await;
        assert_eq!(result.is_ok(), allowed, "{rule:?}: {result:?}");
        assert!(!root.join("roots").exists());
    }
    // A deeper negation wins whether it or its ancestor comes from the index.
    for missing in [".gitignore", "roots/.gitignore"] {
        let ctx = make_ctx(&[
            ("Dockerfile", "FROM alpine\n"),
            (".gitignore", "/roots/*\n"),
            ("roots/.gitignore", "!sessions/\n"),
        ]);
        git_init(ctx.path());
        let root = std::fs::canonicalize(ctx.path()).unwrap();
        git(&root, &["add", "-f", "roots/.gitignore"]);
        git(&root, &["update-index", "--skip-worktree", missing]);
        std::fs::remove_file(root.join(missing)).unwrap();
        let dir = root.join("roots/sessions");
        let result = refuse_session_dir_in_build_context(
            "tool",
            &session_dir_test_cfg(&root),
            Path::new("/"),
            &dir,
            &dir,
        )
        .await;
        assert!(matches!(
            result,
            Err(OutrigError::SessionDirInBuildContext { .. })
        ));
        assert!(!dir.exists());
    }
}

/// Ignore rules never exclude tracked outputs, even while they are deleted.
#[tokio::test]
async fn session_admission_refuses_deleted_tracked_outputs() {
    for indexed_ignore in [false, true] {
        for (output, existing, refused) in [
            ("session.json", false, true),
            ("outrig-enter", false, true),
            ("logs/container.log", false, true),
            ("logs/subagent-parent/subagent-child.log", false, true),
            ("unrelated", false, true),
            ("unrelated", true, false),
            ("session.json/child", true, true),
            ("outrig-enter/child", true, true),
            ("logs/container.log/child", true, true),
            ("logs/subagent-parent/subagent-child.log/child", true, true),
        ] {
            let tracked = format!("sessions/new/{output}");
            let ctx = make_ctx(&[
                ("Dockerfile", "FROM alpine\n"),
                (".gitignore", "/sessions/\n"),
                (&tracked, "old output"),
            ]);
            git_init(ctx.path());
            let root = std::fs::canonicalize(ctx.path()).unwrap();
            git(&root, &["add", "-f", &tracked]);
            std::fs::remove_dir_all(root.join("sessions")).unwrap();
            if indexed_ignore {
                git(&root, &["update-index", "--skip-worktree", ".gitignore"]);
                std::fs::remove_file(root.join(".gitignore")).unwrap();
            }
            let dir = root.join("sessions/new");
            if existing {
                std::fs::create_dir_all(&dir).unwrap();
            }
            let result = refuse_session_dir_in_build_context(
                "tool",
                &session_dir_test_cfg(&root),
                Path::new("/"),
                &dir,
                &dir,
            )
            .await;
            assert_eq!(
                result.is_err(),
                refused,
                "{indexed_ignore}, {output}, existing={existing}: {result:?}"
            );
            if let Err(err) = result {
                assert!(matches!(err, OutrigError::SessionDirInBuildContext { .. }));
            }
            assert_eq!(dir.exists(), existing);
            if existing {
                assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
            } else {
                assert!(!root.join("sessions").exists());
            }
            if !refused {
                let args = BTreeMap::new();
                let before = key(&root.join("Dockerfile"), &args, &root).await;
                std::fs::write(dir.join("session.json"), "new record").unwrap();
                std::fs::create_dir(dir.join("logs")).unwrap();
                std::fs::write(dir.join("logs/container.log"), "new log").unwrap();
                assert_eq!(before, key(&root.join("Dockerfile"), &args, &root).await);
            }
        }
    }
}

/// An outer index must not veto a path owned by a nested repository.
#[tokio::test]
async fn tracked_ancestor_checks_stop_at_the_owning_repository() {
    let ctx = make_ctx(&[
        ("Dockerfile", "FROM alpine\n"),
        ("nested/Dockerfile", "FROM alpine\n"),
        ("nested/.gitignore", "/sessions/\n"),
        ("nested/sessions", "tracked only by the outer repository"),
    ]);
    git_init(ctx.path());
    let root = std::fs::canonicalize(ctx.path()).unwrap();
    let nested = root.join("nested");
    std::fs::remove_file(nested.join("sessions")).unwrap();
    git_init(&nested);
    git(&nested, &["update-index", "--skip-worktree", ".gitignore"]);
    std::fs::remove_file(nested.join(".gitignore")).unwrap();
    let target = nested.join("sessions/new");
    let cfg = session_dir_test_cfg(&nested);
    refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &target, &target)
        .await
        .unwrap();
    super::refuse_session_registry_entry_in_build_context(
        "tool",
        &cfg,
        Path::new("/"),
        &target,
        &target,
    )
    .await
    .unwrap();
    assert!(!nested.join("sessions").exists());
    let args = BTreeMap::new();
    let before = key(&nested.join("Dockerfile"), &args, &nested).await;
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("session.json"), "new record").unwrap();
    assert_eq!(
        before,
        key(&nested.join("Dockerfile"), &args, &nested).await
    );
}

/// Cached ancestors above the configured context are never visited by its
/// hasher. On-disk ancestor rules admit safe writes, but absent indexed
/// ancestor rules above the context do not exclude its future file inputs.
#[tokio::test]
async fn tracked_ancestors_above_subcontext_do_not_veto_session_paths() {
    for cached in ["holder", "holder/ctx"] {
        for indexed_ignore in [false, true] {
            for directory in [true, false] {
                let ctx = make_ctx(&[
                    (".gitignore", "/holder/ctx/sessions/\n"),
                    (
                        cached,
                        "deleted tracked ancestor outside the context listing",
                    ),
                ]);
                git_init(ctx.path());
                let root = std::fs::canonicalize(ctx.path()).unwrap();
                std::fs::remove_file(root.join(cached)).unwrap();
                let context = root.join("holder/ctx");
                std::fs::create_dir_all(&context).unwrap();
                std::fs::write(context.join("Dockerfile"), "FROM alpine\n").unwrap();
                if indexed_ignore {
                    git(&root, &["update-index", "--skip-worktree", ".gitignore"]);
                    std::fs::remove_file(root.join(".gitignore")).unwrap();
                }
                let target = context.join("sessions/new");
                let cfg = session_dir_test_cfg(&context);
                let args = BTreeMap::new();
                let before = key(&context.join("Dockerfile"), &args, &context).await;
                let result = if directory {
                    refuse_session_dir_in_build_context(
                        "tool",
                        &cfg,
                        Path::new("/"),
                        &target,
                        &target,
                    )
                    .await
                } else {
                    super::refuse_session_registry_entry_in_build_context(
                        "tool",
                        &cfg,
                        Path::new("/"),
                        &target,
                        &target,
                    )
                    .await
                };
                assert_eq!(
                    result.is_ok(),
                    !indexed_ignore,
                    "{cached}, directory={directory}: {result:?}"
                );
                assert!(!context.join("sessions").exists());
                if directory {
                    std::fs::create_dir_all(&target).unwrap();
                    std::fs::write(target.join("session.json"), "new record").unwrap();
                } else {
                    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                    std::os::unix::fs::symlink(root.join("external-session"), &target).unwrap();
                }
                assert_eq!(
                    before == key(&context.join("Dockerfile"), &args, &context).await,
                    !indexed_ignore,
                    "{cached}, directory={directory}, indexed={indexed_ignore}"
                );
            }
        }
    }
}

/// Relative Git routing is evaluated at each hasher tree, not the session
/// path's parent. Isolate environment overrides in a subprocess.
#[tokio::test]
async fn cached_session_conflicts_use_the_hashers_relative_git_view() {
    const FIXTURE: &str = "OUTRIG_SESSION_ROUTING_FIXTURE";
    const SHAPE: &str = "OUTRIG_SESSION_ROUTING_SHAPE";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let root = std::fs::canonicalize(root).unwrap();
        let directory = std::env::var(SHAPE).unwrap() == "directory";
        let target = root.join("sessions/new");
        let cfg = session_dir_test_cfg(&root);
        let args = BTreeMap::new();
        let before = key(&root.join("Dockerfile"), &args, &root).await;
        let result = if directory {
            refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &target, &target)
                .await
        } else {
            super::refuse_session_registry_entry_in_build_context(
                "tool",
                &cfg,
                Path::new("/"),
                &target,
                &target,
            )
            .await
        };
        if std::env::var_os("OUTRIG_REJECT_PARENT_ONLY_IGNORE").is_some() {
            assert!(
                result.is_err(),
                "a parent-only routing match is not a hasher exclusion"
            );
            assert!(!target.exists());
            return;
        }
        result.unwrap();
        assert!(!target.exists());
        if directory {
            std::fs::create_dir(&target).unwrap();
            std::fs::write(target.join("session.json"), "new record").unwrap();
        } else {
            std::os::unix::fs::symlink(root.join("external-session"), &target).unwrap();
        }
        assert_eq!(before, key(&root.join("Dockerfile"), &args, &root).await);
        return;
    }
    for directory in [true, false] {
        for (relative_index, relative_git_dir) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let ctx = make_ctx(&[
                ("Dockerfile", "FROM alpine\n"),
                (".gitignore", "/sessions/\n"),
                (
                    "sessions/.gitignore",
                    if directory { "/new/\n" } else { "/new\n" },
                ),
                ("new", "unrelated tracked file"),
            ]);
            git_init(ctx.path());
            std::fs::remove_file(ctx.path().join("new")).unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args([
                "--exact", "image::image_cache_tests::cached_session_conflicts_use_the_hashers_relative_git_view",
            ]).env(FIXTURE, ctx.path())
                .env(SHAPE, if directory { "directory" } else { "registry" })
                .env("GIT_WORK_TREE", ".");
            if relative_index {
                command.env("GIT_INDEX_FILE", ".git/index");
            }
            if relative_git_dir {
                command.env("GIT_DIR", ".git");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "directory={directory}, relative_index={relative_index}, relative_git_dir={relative_git_dir}:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    for directory in [true, false] {
        let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n"), (".gitignore", "")]);
        git_init(ctx.path());
        std::fs::create_dir(ctx.path().join("sessions")).unwrap();
        std::fs::write(
            ctx.path().join(".git/info/exclude"),
            if directory { "/new/\n" } else { "/new\n" },
        )
        .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "image::image_cache_tests::cached_session_conflicts_use_the_hashers_relative_git_view"])
            .env(FIXTURE, ctx.path())
            .env(SHAPE, if directory { "directory" } else { "registry" })
            .env("GIT_WORK_TREE", ".")
            .env("OUTRIG_REJECT_PARENT_ONLY_IGNORE", "1")
            .output().unwrap();
        assert!(
            output.status.success(),
            "directory={directory}:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[tokio::test]
async fn probe_time_whole_tree_veto_survives_cleanup() {
    const FIXTURE: &str = "OUTRIG_PROBE_STATE_FIXTURE";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let root = std::fs::canonicalize(root).unwrap();
        let directory = std::env::var("OUTRIG_PROBE_DIRECTORY").unwrap() == "1";
        let keep_input = std::env::var("OUTRIG_PROBE_KEEP_INPUT").unwrap() == "1";
        let allowed = std::env::var("OUTRIG_PROBE_ALLOWED").unwrap() == "1";
        let target = root.join("sessions/new");
        let cfg = session_dir_test_cfg(&root);
        let args = BTreeMap::new();
        let before = key(&root.join("Dockerfile"), &args, &root).await;
        let index_before = std::fs::read(root.join(".git/index")).unwrap();
        let result = if directory {
            refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &target, &target)
                .await
        } else {
            super::refuse_session_registry_entry_in_build_context(
                "tool",
                &cfg,
                Path::new("/"),
                &target,
                &target,
            )
            .await
        };
        assert_eq!(result.is_ok(), allowed, "{result:?}");
        if let Err(err) = result
            && !keep_input
        {
            assert!(
                matches!(
                    err,
                    OutrigError::SessionDirInBuildContext {
                        whole_tree: true,
                        ..
                    } | OutrigError::SessionRegistryEntryInBuildContext {
                        whole_tree: true,
                        ..
                    }
                ),
                "{err}"
            );
        }
        assert!(!target.exists());
        assert_eq!(root.join("sessions").exists(), keep_input);
        assert_eq!(before, key(&root.join("Dockerfile"), &args, &root).await);
        assert_eq!(
            index_before,
            std::fs::read(root.join(".git/index")).unwrap()
        );
        if allowed {
            if directory {
                std::fs::create_dir(&target).unwrap();
                std::fs::write(target.join("session.json"), "new record").unwrap();
            } else {
                std::os::unix::fs::symlink(root.join("external-session"), &target).unwrap();
            }
            assert_eq!(before, key(&root.join("Dockerfile"), &args, &root).await);
        }
        return;
    }
    for directory in [true, false] {
        for (keep_input, allowed) in [(false, false), (true, false), (true, true)] {
            let ctx = make_ctx(&[
                ("Dockerfile", "FROM alpine\n"),
                (
                    ".gitignore",
                    if allowed {
                        "/sessions/\n"
                    } else if directory {
                        "/new/\n"
                    } else {
                        "/new\n"
                    },
                ),
                ("sessions", "deleted tracked ancestor"),
            ]);
            git_init(ctx.path());
            if allowed {
                git(ctx.path(), &["rm", "-q", "--cached", "sessions"]);
            }
            git(
                ctx.path(),
                &["update-index", "--skip-worktree", ".gitignore"],
            );
            std::fs::remove_file(ctx.path().join(".gitignore")).unwrap();
            std::fs::remove_file(ctx.path().join("sessions")).unwrap();
            if keep_input {
                std::fs::create_dir(ctx.path().join("sessions")).unwrap();
                std::fs::write(ctx.path().join("sessions/Dockerfile"), "FROM alpine\n").unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "image::image_cache_tests::probe_time_whole_tree_veto_survives_cleanup",
                ])
                .env(FIXTURE, ctx.path())
                .env("OUTRIG_PROBE_DIRECTORY", if directory { "1" } else { "0" })
                .env(
                    "OUTRIG_PROBE_KEEP_INPUT",
                    if keep_input { "1" } else { "0" },
                )
                .env("OUTRIG_PROBE_ALLOWED", if allowed { "1" } else { "0" })
                .env("GIT_WORK_TREE", ".")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "directory={directory}, keep_input={keep_input}, allowed={allowed}:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[tokio::test]
async fn real_repository_ancestors_delegate_session_paths_to_their_repository() {
    for gitlink in [true, false] {
        for directory in [true, false] {
            let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
            if !gitlink {
                std::fs::write(ctx.path().join("nested"), "old cached file").unwrap();
            }
            git_init(ctx.path());
            if !gitlink {
                std::fs::remove_file(ctx.path().join("nested")).unwrap();
            }
            let root = std::fs::canonicalize(ctx.path()).unwrap();
            let nested = root.join("nested");
            std::fs::create_dir(&nested).unwrap();
            std::fs::write(nested.join("Dockerfile"), "FROM alpine\n").unwrap();
            std::fs::write(nested.join(".gitignore"), "/sessions/\n").unwrap();
            git_init(&nested);
            if gitlink {
                git(&root, &["add", "nested"]);
            }
            let target = nested.join("sessions/new");
            let cfg = session_dir_test_cfg(&root);
            let args = BTreeMap::new();
            let before = key(&root.join("Dockerfile"), &args, &root).await;
            if directory {
                refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &target, &target)
                    .await
                    .unwrap();
                std::fs::create_dir_all(&target).unwrap();
                std::fs::write(target.join("session.json"), "new record").unwrap();
            } else {
                super::refuse_session_registry_entry_in_build_context(
                    "tool",
                    &cfg,
                    Path::new("/"),
                    &target,
                    &target,
                )
                .await
                .unwrap();
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(root.join("external-session"), &target).unwrap();
            }
            assert_eq!(before, key(&root.join("Dockerfile"), &args, &root).await);
        }
    }
}

#[tokio::test]
async fn overlapping_unmerged_index_routes_all_check_session_exclusion() {
    use std::io::Write as _;
    for directory in [true, false] {
        for ignored_by_inner in [false, true] {
            let ctx = make_ctx(&[("Dockerfile", "FROM alpine\n")]);
            git_init(ctx.path());
            let root = std::fs::canonicalize(ctx.path()).unwrap();
            let a = root.join("a");
            std::fs::create_dir(&a).unwrap();
            std::fs::write(a.join("Dockerfile"), "FROM alpine\n").unwrap();
            std::fs::write(a.join(".gitignore"), "/b/\n").unwrap();
            git_init(&a);
            let b = a.join("b");
            std::fs::create_dir(&b).unwrap();
            std::fs::write(b.join("Dockerfile"), "FROM alpine\n").unwrap();
            std::fs::write(
                b.join(".gitignore"),
                if ignored_by_inner { "/sessions/\n" } else { "" },
            )
            .unwrap();
            git_init(&b);
            let blob = Command::new("git")
                .current_dir(&root)
                .args(["rev-parse", ":Dockerfile"])
                .output()
                .unwrap();
            let commit = Command::new("git")
                .current_dir(&b)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            assert!(blob.status.success() && commit.status.success());
            let blob = String::from_utf8(blob.stdout).unwrap();
            let commit = String::from_utf8(commit.stdout).unwrap();
            let mut index = Command::new("git")
                .current_dir(&root)
                .args(["update-index", "--index-info"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            {
                let mut stdin = index.stdin.take().unwrap();
                writeln!(stdin, "100644 {} 2\ta", blob.trim()).unwrap();
                writeln!(stdin, "160000 {} 3\ta/b", commit.trim()).unwrap();
            }
            assert!(index.wait().unwrap().success());
            let index_before = std::fs::read(root.join(".git/index")).unwrap();
            let target = b.join("sessions/new");
            let cfg = session_dir_test_cfg(&root);
            let args = BTreeMap::new();
            let before = key(&root.join("Dockerfile"), &args, &root).await;
            let result = if directory {
                refuse_session_dir_in_build_context("tool", &cfg, Path::new("/"), &target, &target)
                    .await
            } else {
                super::refuse_session_registry_entry_in_build_context(
                    "tool",
                    &cfg,
                    Path::new("/"),
                    &target,
                    &target,
                )
                .await
            };
            assert_eq!(
                result.is_ok(),
                ignored_by_inner,
                "directory={directory}: {result:?}"
            );
            assert!(!b.join("sessions").exists());
            assert_eq!(
                index_before,
                std::fs::read(root.join(".git/index")).unwrap()
            );
            if directory {
                std::fs::create_dir_all(&target).unwrap();
                std::fs::write(target.join("session.json"), "new record").unwrap();
            } else {
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(root.join("external-session"), &target).unwrap();
            }
            assert_eq!(
                before == key(&root.join("Dockerfile"), &args, &root).await,
                ignored_by_inner
            );
        }
    }
}
