//! `outrig image add` -- interactive scaffolding of a new image-config.
//!
//! Walks the user through name, base image, toolchains, and MCP servers, then
//! writes `.agents/outrig/images/<name>/Dockerfile` and appends matching
//! `[images.<name>]` and `[images.<name>.mcp]` blocks to the repo
//! `config.toml`. Curated MCP servers get shared primary-view sidecar image
//! configs, plus a wrapper Dockerfile for git. The TOML mutation goes through
//! `toml_edit` so surrounding comments and formatting survive. An inline
//! `images = { ... }` can't hold those blocks, so it becomes a standard
//! `[images]` table first; comments between its entries are not kept.
//!
//! `run` constructs real terminal I/O; `run_with` is the test seam that takes
//! an arbitrary `PromptSource`.

use std::path::Path;

use heck::ToKebabCase;
use toml_edit::{Array, Decor, DocumentMut, InlineTable, Item, Key, Table, Value, value};

use crate::error::{OutrigError, Result};
use crate::image_setup::render::{self, BaseImage, McpServer, Toolchain};
use crate::init::prompt::{self, Field, PromptSource};
use crate::init::repo as init_repo;
use crate::paths::{
    WriteMode, ignore_repo_config_locks, image_dir, image_dir_rel, repo_config_path,
    resolve_global_config, write_atomic_all_if_unchanged,
};
use outrig::config::{Config, ConfigValidationError, check_build_image_name};
use outrig::error::IoPathExt;

/// CLI entry point. Resolves the repo root from `cwd` (walking up, with a
/// fallback prompt to bootstrap a fresh `.agents/outrig/config.toml` if
/// none is found) before running the interactive image-add flow. One
/// `PromptSource` is threaded through both halves so the user sees a
/// single conversation. `global_override` plumbs `--global-config` into
/// the bootstrap path and the shared-sidecar collision check, so both read
/// the same global config. A bootstrap writes `name` as `default-image`, so
/// a fresh repo defaults to the image added here -- `resolve_or_bootstrap`
/// says whether this call is the one that bootstrapped, rather than a
/// second, separate walk of `cwd` whose answer a `stat` landing between the
/// two could leave disagreeing with the one it actually resolved against.
pub async fn run(
    cwd: &Path,
    global_override: Option<&Path>,
    name: Option<String>,
    force: bool,
) -> Result<()> {
    let mut prompt = prompt::auto();
    let (repo_root, name, bootstraps) =
        init_repo::resolve_or_bootstrap(cwd, global_override, name, &mut prompt).await?;
    run_inner(
        &repo_root,
        global_override,
        name,
        force,
        bootstraps,
        &mut prompt,
        outrig::container::enter::is_available(),
    )
    .await
}

/// Drives the interactive flow against an arbitrary `PromptSource`.
///
/// The config is read and its `images` checked before any prompt. A
/// `name_arg` that can't name a build image is refused next, `--force` or
/// not; one typed at the prompt is asked for again. The idempotency probe
/// (Dockerfile path + existing `[images.<name>]` block) runs right after the
/// name, so neither a config this can't extend nor an accidental re-run
/// burns through the user's input before bailing. Nothing is written until
/// every answer is in. `global_override` selects the same global config as a
/// session; `None` discovers it from XDG/HOME. It is read after the prompts so
/// a global name introduced while they were open is not silently shadowed.
pub async fn run_with(
    repo_root: &Path,
    global_override: Option<&Path>,
    name_arg: Option<String>,
    force: bool,
    prompt: &mut impl PromptSource,
) -> Result<()> {
    run_inner(
        repo_root,
        global_override,
        name_arg,
        force,
        false,
        prompt,
        outrig::container::enter::is_available(),
    )
    .await
}

/// [`run_with`] for the image a bootstrap just made the repo config for: the
/// block that lands is also written as `default-image`, in the same write, so
/// an interrupt before it leaves no config naming an image that isn't there.
pub async fn run_bootstrapped(
    repo_root: &Path,
    global_override: Option<&Path>,
    name_arg: Option<String>,
    force: bool,
    prompt: &mut impl PromptSource,
) -> Result<()> {
    run_inner(
        repo_root,
        global_override,
        name_arg,
        force,
        true,
        prompt,
        outrig::container::enter::is_available(),
    )
    .await
}

async fn run_inner(
    repo_root: &Path,
    global_override: Option<&Path>,
    name_arg: Option<String>,
    force: bool,
    set_default: bool,
    prompt: &mut impl PromptSource,
    launcher_available: bool,
) -> Result<()> {
    let cfg_path = repo_config_path(repo_root);
    let (mut doc, source) = load_doc(&cfg_path)?;
    // A bootstrap interrupted after writing its config has no image or
    // default yet. Its first successful image add must finish the job, even
    // when this is a later invocation (including a re-run of `init`).
    // Existing repos with images, or an explicit default, keep their choice.
    let no_default = doc.get("default-image").is_none();
    let images = images_table(&mut doc, &cfg_path)?;
    let set_default = set_default || (no_default && images.is_empty());

    let name = match name_arg {
        Some(n) => {
            check_name(&n).map_err(OutrigError::from)?;
            n
        }
        None => ask_name(prompt, repo_root).await?,
    };
    // These names are shared image-configs, not primary image names. Reserve
    // both before server prompts or overwrite checks, regardless of the selected MCPs.
    if McpServer::ALL
        .iter()
        .any(|server| server.image_name() == name)
    {
        return Err(OutrigError::Configuration(format!(
            "image name {name:?} is reserved for a curated MCP sidecar; \
             choose another primary image name (--force does not replace shared sidecars)"
        ))
        .into());
    }
    // The key as the config spells it: quoted when the name holds a `.`.
    let key = Key::new(name.as_str());

    let dockerfile_path = image_dir(repo_root, &name).join("Dockerfile");

    if !force {
        if dockerfile_path.exists() {
            return Err(OutrigError::Configuration(format!(
                "{} already exists; pass --force to overwrite.",
                dockerfile_path.display()
            ))
            .into());
        }
        if images.contains_key(&name) {
            return Err(OutrigError::Configuration(format!(
                "[images.{key}] already exists in {}; pass --force to overwrite.",
                cfg_path.display()
            ))
            .into());
        }
    }

    let base_idx = prompt.ask_select(&BASE_FIELD, 0).await?;
    let base = BaseImage::ALL[base_idx];

    let toolchain_indices = prompt.ask_multiselect(&TOOLCHAIN_FIELD, &[]).await?;
    let toolchains: Vec<Toolchain> = toolchain_indices
        .iter()
        .map(|&i| Toolchain::ALL[i])
        .collect();

    // Defaults to `fs` only -- the most-defensible v0 minimum.
    let default_mcps: Vec<usize> = vec![DEFAULT_MCP_INDEX];
    let mcp_indices = prompt.ask_multiselect(&MCP_FIELD, &default_mcps).await?;
    let mcps: Vec<McpServer> = mcp_indices.iter().map(|&i| McpServer::ALL[i]).collect();

    if !launcher_available && !mcps.is_empty() {
        return Err(OutrigError::Configuration(
            "curated fs/git sidecars require the embedded outrig-enter launcher, which this build \
             lacks; use a launcher-enabled OutRig build (install the matching \
             <arch>-unknown-linux-musl target before building), or select no MCP servers. \
             No image files or image-config entries were written"
                .into(),
        )
        .into());
    }
    check_operator_sidecar_names(global_override, &mcps)?;
    let sidecar_files = prepare_sidecars(repo_root, images, &mcps)?;
    let dockerfile = render::render(base, &toolchains);
    insert_image_block(images, &name, &mcps);
    if set_default {
        doc["default-image"] = value(name.as_str());
    }
    // Staging failures (including a config directory) leave the Dockerfile
    // untouched. Publication can still fail after the Dockerfile lands; the
    // config never names one that isn't there. Without --force, publication
    // must refuse a Dockerfile created while the prompts were open.
    ignore_repo_config_locks(repo_root)?;
    let config = doc.to_string();
    let mut writes: Vec<_> = sidecar_files
        .iter()
        .map(|(path, contents)| (path.as_path(), contents.as_str(), WriteMode::CreateOnly))
        .collect();
    writes.push((
        &dockerfile_path,
        &dockerfile,
        if force {
            WriteMode::Replace
        } else {
            WriteMode::CreateOnly
        },
    ));
    writes.push((&cfg_path, &config, WriteMode::Replace));
    write_atomic_all_if_unchanged(&writes, &cfg_path, source.as_deref())?;
    for (path, _) in &sidecar_files {
        eprintln!("[outrig] wrote {}", display_rel(path, repo_root));
    }
    eprintln!(
        "[outrig] wrote {}",
        display_rel(&dockerfile_path, repo_root)
    );
    eprintln!(
        "[outrig] added [images.{key}] block to {}",
        display_rel(&cfg_path, repo_root)
    );
    if mcps.is_empty() {
        eprintln!("[outrig] [images.{key}.mcp] is empty");
    } else {
        let names: Vec<&str> = mcps.iter().map(|m| m.as_str()).collect();
        eprintln!(
            "[outrig] added [images.{key}.mcp] entries: {}",
            names.join(", ")
        );
    }

    Ok(())
}

// ---- prompt fields --------------------------------------------------------

const NAME_FIELD: Field = Field {
    name: "Image name",
    description: "Names the image-config: its [images.<name>] key, its directory under \
                  .agents/outrig/images/, and the repository of the image built from it. \
                  Lowercase letters and digits, separated by one `.`, one or two `_`, or \
                  a run of `-`, e.g. `rust-dev`.",
    options: &[],
    doc_link: "doc/usage/image.md",
};

const BASES: &[(&str, &str)] = &[
    (
        BaseImage::DebianBookwormSlim.as_str(),
        BaseImage::DebianBookwormSlim.description(),
    ),
    (
        BaseImage::Ubuntu24_04.as_str(),
        BaseImage::Ubuntu24_04.description(),
    ),
    (
        BaseImage::AlpineLatest.as_str(),
        BaseImage::AlpineLatest.description(),
    ),
    (
        BaseImage::Node24BookwormSlim.as_str(),
        BaseImage::Node24BookwormSlim.description(),
    ),
    (
        BaseImage::Python3_12Slim.as_str(),
        BaseImage::Python3_12Slim.description(),
    ),
];

const BASE_FIELD: Field = Field {
    name: "Base image",
    description: "The Dockerfile's `FROM` line. Pick one of the curated starting points.",
    options: BASES,
    doc_link: "doc/usage/image.md",
};

const TOOLCHAINS: &[(&str, &str)] = &[
    (
        "rust",
        "rustup + stable toolchain (cargo, rustfmt, clippy).",
    ),
    ("node", "Node 24 LTS via NodeSource (apk on Alpine)."),
    ("python", "CPython 3 with pip and venv."),
    ("go", "Go 1.27."),
    ("none", "Just the base image -- nothing extra installed."),
];

const TOOLCHAIN_FIELD: Field = Field {
    name: "Language toolchains",
    description: "Pick zero or more language toolchains to install in the image. \
                  The Dockerfile template adds the corresponding install steps; \
                  you can edit the file afterwards.",
    options: TOOLCHAINS,
    doc_link: "doc/usage/image.md",
};

const MCPS: &[(&str, &str)] = &[
    (McpServer::Fs.as_str(), McpServer::Fs.description()),
    (McpServer::Git.as_str(), McpServer::Git.description()),
];

const MCP_FIELD: Field = Field {
    name: "MCP servers",
    description: "Pick zero or more primary-view MCP sidecars. Their image-configs and \
                  matching [images.<name>.mcp] entries are appended to config.toml; \
                  MCP packages are not installed in the primary image.",
    options: MCPS,
    doc_link: "doc/concepts/mcp-servers.md",
};

/// Slice of every `Field` declared in this module, for `prompt_doc_sync.rs`.
#[cfg_attr(not(feature = "internal-test-api"), allow(dead_code))]
pub const DOC_SYNC_FIELDS: &[&Field] = &[&NAME_FIELD, &BASE_FIELD, &TOOLCHAIN_FIELD, &MCP_FIELD];

/// Index into `McpServer::ALL` of the default selection (the `fs`
/// filesystem server). A `const` rather than a runtime `position()` lookup
/// since `ALL`'s order is itself a deliberate stable contract.
const DEFAULT_MCP_INDEX: usize = 0;
const _: () = assert!(matches!(McpServer::ALL[DEFAULT_MCP_INDEX], McpServer::Fs));

// ---- helpers --------------------------------------------------------------

/// Asks for the image-config name, suggesting [`default_image_name`], until
/// the answer is one [`check_name`] accepts, so a typo costs a retype rather
/// than the run. The bootstrap in `init::repo` asks through here too, since
/// it writes the answer as `default-image`.
pub(crate) async fn ask_name(prompt: &mut impl PromptSource, repo_root: &Path) -> Result<String> {
    let default = default_image_name(repo_root);
    loop {
        let name = prompt.ask_string(&NAME_FIELD, &default).await?;
        match check_name(&name) {
            Ok(()) => return Ok(name),
            Err(e) => eprintln!("[outrig] {e}"),
        }
    }
}

/// `<repo-folder-kebab>-standard`, so the image (and `default-image`)
/// carries the repo's identity by default. Falls back to plain
/// `"standard"` when that isn't a name the image can take: the path has
/// no usable last component, or the folder's name holds a letter outside
/// ASCII, as `café` does. The prompt would refuse such a default, and
/// Enter would never get past it.
fn default_image_name(repo_root: &Path) -> String {
    repo_root
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| format!("{}-standard", s.to_kebab_case()))
        .filter(|name| check_build_image_name(name).is_ok())
        .unwrap_or_else(|| "standard".to_string())
}

/// Refuses a name the block `image add` writes can't be keyed by, with the
/// error a load of the config would give, so the two explain a name alike.
/// A name that passes is also one component of the path it names under
/// `.agents/outrig/images/`.
pub(crate) fn check_name(name: &str) -> std::result::Result<(), ConfigValidationError> {
    check_build_image_name(name)
        .map_err(|reason| ConfigValidationError::build_image_name_invalid(name, reason))
}

fn display_rel<'a>(path: &'a Path, root: &Path) -> std::path::Display<'a> {
    path.strip_prefix(root).unwrap_or(path).display()
}

fn load_doc(cfg_path: &Path) -> Result<(DocumentMut, Option<String>)> {
    let source = match std::fs::read_to_string(cfg_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).path_ctx("read", cfg_path).map_err(Into::into),
    };
    let doc = source
        .as_deref()
        .unwrap_or_default()
        .parse::<DocumentMut>()
        .map_err(|e| OutrigError::Configuration(format!("parsing {}: {e}", cfg_path.display())))?;
    Ok((doc, source))
}

/// The `images` table both the duplicate check and [`insert_image_block`]
/// work on, created when absent. `[images.<name>]` can't nest inside an
/// inline table, so an inline `images = { ... }` becomes a standard
/// `[images]` table holding the same entries, with the comments above and
/// after its line moved to the header. Anything else `images` could be is
/// refused.
fn images_table<'d>(doc: &'d mut DocumentMut, cfg_path: &Path) -> Result<&'d mut Table> {
    if let Some((mut key, item)) = doc.get_key_value_mut("images")
        && let Item::Value(Value::InlineTable(slot)) = item
    {
        let inline = std::mem::take(slot);
        // Left on the key, `images = `'s decor would render inside the
        // brackets, as `[images ]`.
        let line = std::mem::take(key.leaf_decor_mut());
        let mut decor = Decor::default();
        // Nothing above the line parses as an explicit empty prefix, which
        // would take away the blank line a header gets by default.
        if let Some(above) = line.prefix().filter(|p| p.as_str() != Some("")) {
            decor.set_prefix(above.clone());
        }
        if let Some(after) = inline.decor().suffix() {
            decor.set_suffix(after.clone());
        }
        let mut table = inline.into_table();
        *table.decor_mut() = decor;
        *item = Item::Table(table);
    }
    match doc.entry("images").or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true);
        Item::Table(t)
    }) {
        Item::Table(images) => Ok(images),
        other => Err(OutrigError::Configuration(format!(
            "`images` in {} must be a table of image-configs; got {}",
            cfg_path.display(),
            other.type_name()
        ))
        .into()),
    }
}

fn insert_image_block(images: &mut Table, name: &str, mcps: &[McpServer]) {
    let rel = image_dir_rel(name);
    let dockerfile = rel.join("Dockerfile").to_string_lossy().into_owned();
    let context = rel.to_string_lossy().into_owned();

    let mut entry = Table::new();
    entry.insert("dockerfile", Item::Value(Value::from(dockerfile)));
    entry.insert("context", Item::Value(Value::from(context)));

    let mut mcp = Table::new();
    for server in mcps {
        mcp.insert(server.as_str(), mcp_value(*server));
    }
    entry.insert("mcp", Item::Table(mcp));

    images.insert(name, Item::Table(entry));
}

fn mcp_value(server: McpServer) -> Item {
    let mut args = Array::new();
    for arg in server.args() {
        args.push(*arg);
    }
    let mut full = InlineTable::new();
    full.insert("image", Value::from(server.image_name()));
    full.insert("view", Value::from("primary"));
    full.insert("args", Value::Array(args));
    Item::Value(Value::InlineTable(full))
}

/// A repo image wins over a global one even when their fields look identical.
/// It can also turn a global server's bare image reference into a repo-config
/// reference, so inspect consumers as well as definitions and the selected
/// user image library. Never scaffold over operator authority; global MCP
/// dependency validation would reject a repo override later.
fn check_operator_sidecar_names(global_override: Option<&Path>, mcps: &[McpServer]) -> Result<()> {
    if mcps.is_empty() {
        return Ok(());
    }
    let Some(path) = resolve_global_config(global_override)? else {
        return Ok(());
    };
    let global = Config::load_global(&path)?;
    let library = crate::image_library::Library::scan(Some(&path));
    library.report();
    for &server in McpServer::ALL.iter().filter(|server| mcps.contains(server)) {
        let name = server.image_name();
        if let Some(owner) = global_image_owner(&global, name) {
            return Err(OutrigError::Configuration(format!(
                "cannot scaffold shared sidecar image {name:?}: global config {} already defines \
                 or references it in [{owner}]; configure this MCP sidecar manually or deselect it \
                 (--force does not override global configuration)",
                path.display()
            ))
            .into());
        }
        if let Some(project) = library.projects.get(name) {
            return Err(OutrigError::Configuration(format!(
                "cannot scaffold shared sidecar image {name:?}: user image library project {} \
                 already owns this name; configure this MCP sidecar manually or deselect it \
                 (--force does not override the user image library)",
                project.dir.join("image.toml").display()
            ))
            .into());
        }
    }
    Ok(())
}

fn global_image_owner(global: &Config, name: &str) -> Option<String> {
    if global.images.contains_key(name) {
        return Some(format!("images.{name}"));
    }
    // Covers both top-level MCP servers and image-local servers that use a
    // named global sidecar, as well as sidecars with no current MCP consumer.
    for (sidecar, spec) in &global.sidecars {
        if spec.image == name {
            return Some(format!("sidecars.{sidecar}"));
        }
    }
    for (server, spec) in &global.mcp {
        if spec.image() == Some(name) {
            return Some(format!("mcp.{server}"));
        }
    }
    for (image, spec) in &global.images {
        for (server, mcp) in spec.mcp() {
            if mcp.image() == Some(name) {
                return Some(format!("images.{image}.mcp.{server}"));
            }
        }
    }
    None
}

/// Shared recipes can be reused, but never overwrite an operator's sidecar
/// config or wrapper, even with --force (which applies only to the primary).
fn prepare_sidecars(
    repo_root: &Path,
    images: &mut Table,
    mcps: &[McpServer],
) -> Result<Vec<(std::path::PathBuf, String)>> {
    let mut files = Vec::new();
    for &server in McpServer::ALL.iter().filter(|server| mcps.contains(server)) {
        let name = server.image_name();
        let fields = server.image_config();
        if let Some(existing) = images.get(name) {
            let matches = existing.as_table_like().is_some_and(|table| {
                table.len() == fields.len()
                    && fields.iter().all(|(key, value)| {
                        table.get(key).and_then(Item::as_str) == Some(value.as_str())
                    })
            });
            if !matches {
                return Err(OutrigError::Configuration(format!(
                    "[images.{name}] already exists with a different sidecar recipe; rename it or \
                     configure the MCP sidecar manually (--force does not replace shared sidecars)"
                ))
                .into());
            }
        } else {
            let mut entry = Table::new();
            for (key, field) in fields {
                entry.insert(key, value(field));
            }
            images.insert(name, Item::Table(entry));
        }
        if let Some(contents) = server.dockerfile() {
            let path = image_dir(repo_root, name).join("Dockerfile");
            match std::fs::read_to_string(&path) {
                Ok(existing) if existing == contents => {}
                Ok(_) => {
                    return Err(OutrigError::Configuration(format!(
                        "{} already exists with different contents; move it or configure the MCP \
                     sidecar manually (--force does not replace shared sidecars)",
                        path.display()
                    ))
                    .into());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    files.push((path, contents.to_owned()));
                }
                Err(e) => return Err(e).path_ctx("read", path).map_err(Into::into),
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use outrig::config::{BuildImageNameError, Config};

    use crate::init::prompt::format_field_help;

    use super::*;

    #[tokio::test]
    async fn missing_launcher_refuses_sidecars_before_writing_but_allows_no_mcps() {
        use tokio::io::{AsyncWriteExt, BufReader};
        for (script, succeeds) in [("\n\nfs,git\n", false), ("\n\nnone\n", true)] {
            let root = tempfile::tempdir().unwrap();
            let cfg = repo_config_path(root.path());
            std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
            std::fs::write(&cfg, "# original\n").unwrap();
            let (input, mut writer) = tokio::io::duplex(1024);
            writer.write_all(script.as_bytes()).await.unwrap();
            drop(writer);
            let mut prompt = prompt::TerminalPrompt::new(BufReader::new(input), tokio::io::sink());
            let result = run_inner(
                root.path(),
                Some(Path::new("/dev/null")),
                Some("coding".into()),
                false,
                false,
                &mut prompt,
                false,
            )
            .await;
            if succeeds {
                result.unwrap();
                assert!(
                    image_dir(root.path(), "coding")
                        .join("Dockerfile")
                        .is_file()
                );
                assert!(!std::fs::read_to_string(&cfg).unwrap().contains("view ="));
            } else {
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("outrig-enter") && err.contains("select no MCP servers"),
                    "{err}"
                );
                assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "# original\n");
                assert!(!root.path().join(".agents/outrig/images").exists());
            }
        }
    }

    #[test]
    fn picker_help_carries_every_blurb() {
        for field in [&BASE_FIELD, &TOOLCHAIN_FIELD, &MCP_FIELD] {
            let help = format_field_help(field);
            for (_, blurb) in field.options {
                assert!(help.contains(blurb), "missing {blurb:?}");
            }
        }
    }

    /// What `run_with` appends for `coding` with the default `fs` server.
    const CODING: &str = "\n[images.mcp-filesystem]\n\
        image-name = \"docker.io/mcp/filesystem:latest\"\n\
        \n[images.coding]\n\
        dockerfile = \".agents/outrig/images/coding/Dockerfile\"\n\
        context = \".agents/outrig/images/coding\"\n\
        \n\
        [images.coding.mcp]\n\
        fs = { image = \"mcp-filesystem\", view = \"primary\", args = [\"/workspace\"] }\n";

    /// #186's config with its inline `images` rewritten, `coding` aside.
    const REWRITTEN: &str = "default-image = \"base\"\n\
        \n\
        [images]\n\
        base = { image-name = \"debian\" }\n";

    fn add_coding(seed: &str) -> String {
        let mut doc = seed.parse::<DocumentMut>().expect("seed parses");
        let images = images_table(&mut doc, Path::new("config.toml")).expect("images is a table");
        prepare_sidecars(Path::new("."), images, &[McpServer::Fs]).unwrap();
        insert_image_block(images, "coding", &[McpServer::Fs]);
        doc.to_string()
    }

    /// A refused name is the error a config load would give, carrying the
    /// reason `check_build_image_name` found rather than a recomputed one.
    #[test]
    fn a_refused_name_carries_the_reason_it_was_refused_for() {
        let err = check_name("RustDev").expect_err("an uppercase name is refused");
        match &err {
            ConfigValidationError::BuildImageNameInvalid { image, reason, .. } => {
                assert_eq!(image, "RustDev");
                assert_eq!(
                    reason,
                    &BuildImageNameError::InvalidCharacter { character: 'R' }
                );
            }
            other => panic!("expected BuildImageNameInvalid, got: {other:?}"),
        }
        assert_eq!(
            err.to_string(),
            "image \"RustDev\": a build image's name becomes its repository, which can't hold 'R': \
             only lowercase letters, digits, `.`, `_`, and `-`"
        );
        assert!(check_name("rust-dev").is_ok());
    }

    /// #186's seed: `images` becomes a standard table after the top-level
    /// keys, set off by a blank line like any header, its entry unchanged.
    /// The rewrite keeps entries, not the layout between them, so a TOML 1.1
    /// multi-line inline table loses the comments between its entries.
    #[test]
    fn an_inline_images_becomes_a_standard_table() {
        for seed in [
            "default-image = \"base\"\n\
             images = { base = { image-name = \"debian\" } }\n",
            "default-image = \"base\"\n\
             images = {\n  \
               # The stock image.\n  \
               base = { image-name = \"debian\" },\n\
             }\n",
        ] {
            assert_eq!(add_coding(seed), format!("{REWRITTEN}{CODING}"), "{seed:?}");
        }
    }

    #[test]
    fn comments_on_an_inline_images_line_move_to_its_header() {
        let seed = "default-image = \"base\"\n\
                    \n\
                    # The stock image.\n\
                    images = { base = { image-name = \"debian\" } } # keep\n";
        let want = "default-image = \"base\"\n\
                    \n\
                    # The stock image.\n\
                    [images] # keep\n\
                    base = { image-name = \"debian\" }\n";
        assert_eq!(add_coding(seed), format!("{want}{CODING}"));
    }

    /// A header can't come before a top-level key, so the table lands after
    /// the last of them -- and still ahead of the tables that followed it.
    #[test]
    fn an_inline_images_moves_after_the_top_level_keys() {
        let seed = "images = { base = { image-name = \"debian\" } }\n\
                    default-image = \"base\"\n\
                    \n\
                    [agents.coder]\n\
                    preamble = \"hi\"\n";
        let tail = "\n[agents.coder]\npreamble = \"hi\"\n";
        assert_eq!(add_coding(seed), format!("{REWRITTEN}{CODING}{tail}"));
    }

    /// Only an inline `images` is rewritten; every other spelling gains the
    /// entry and is otherwise left exactly as written.
    #[test]
    fn a_table_images_is_left_as_written() {
        for seed in [
            "[images.base] # keep\nimage-name = \"debian\"\n",
            "[images]\nbase = { image-name = \"debian\" }\n",
            "images.base.image-name = \"debian\"\n",
        ] {
            assert_eq!(add_coding(seed), format!("{seed}{CODING}"), "{seed:?}");
        }
    }

    /// However `images` is spelled, the loader reads back the entries the
    /// seed had, unchanged, with `coding` beside them.
    #[test]
    fn every_spelling_of_images_loads_with_the_new_entry() {
        for seed in [
            "[images.base]\nimage-name = \"debian\"\n",
            "[images]\nbase = { image-name = \"debian\" }\n",
            "images.base.image-name = \"debian\"\n",
            "images = { base = { image-name = \"debian\" } }\n",
            "images = {\n  # The stock image.\n  base = { image-name = \"debian\" },\n}\n",
            "images = { base.image-name = \"debian\" }\n",
            "images = {}\n",
        ] {
            let before = Config::load_from_str(seed).expect("the seed loads");
            let text = add_coding(seed);
            let mut after =
                Config::load_from_str(&text).unwrap_or_else(|e| panic!("{seed:?}: {e}\n{text}"));
            after
                .validate(None)
                .unwrap_or_else(|e| panic!("{seed:?}: {e}\n{text}"));
            let coding = after.images.remove("coding").expect("coding is added");
            assert!(coding.mcp().contains_key("fs"), "{seed:?}:\n{text}");
            after.images.remove("mcp-filesystem").unwrap();
            assert_eq!(after.images, before.images, "{seed:?}:\n{text}");
        }
    }

    /// A folder whose name can't make one falls back to `standard`, or the
    /// prompt would refuse its own default and Enter would never get past it.
    #[test]
    fn the_default_image_name_is_one_the_prompt_accepts() {
        for (folder, want) in [
            ("/src/My Project", "my-project-standard"),
            ("/src/hello_outrig", "hello-outrig-standard"),
            ("/src/café", "standard"),
            ("/src/___", "standard"),
            ("/", "standard"),
        ] {
            assert_eq!(default_image_name(Path::new(folder)), want, "{folder:?}");
        }
    }

    /// `-standard` is 9 characters, so a folder of 228 is the longest that
    /// keeps its name, and one of 229 falls back.
    #[test]
    fn the_default_image_name_stays_within_the_length_limit() {
        let keeps = format!("/src/{}", "a".repeat(228));
        assert_eq!(default_image_name(Path::new(&keeps)).len(), 237);
        let falls_back = format!("/src/{}", "a".repeat(229));
        assert_eq!(default_image_name(Path::new(&falls_back)), "standard");
    }

    #[test]
    fn check_name_refuses_a_name_over_the_length_limit() {
        assert!(check_name(&"a".repeat(237)).is_ok());
        assert!(check_name(&"a".repeat(238)).is_err());
    }
}
