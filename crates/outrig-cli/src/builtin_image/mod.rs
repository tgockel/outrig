//! outrig's built-in default image-config.
//!
//! A session that names no image -- no `--image`, no `agents.<n>.image`, no
//! `default-image` -- used to be a hard error. This module supplies the last
//! rung instead, so `outrig run` works in a directory with no
//! `.agents/outrig/config.toml` at all.
//!
//! The shape lives in [`default.toml`](./default.toml) and is parsed by the
//! same public `Config::load_from_str` a user's file goes through, so the
//! built-in is ordinary config rather than a parallel construction path. Two
//! things TOML cannot carry are applied on top in [`shape`]: the shell image's
//! absolute cache path, and the launcher-absent degradation.
//!
//! This is CLI policy, not library behavior. It is injected into an
//! already-loaded [`Config`] rather than into `Config::load*`, which is
//! supported API of the `outrig` crate -- an embedder must get their file's
//! contents, not the CLI's product opinion.

use std::path::{Path, PathBuf};

use outrig::PUBLIC_DOC_BASE_URL;
use outrig::config::{Config, ImageConfig, SidecarView, SidecarWorkspaceAccess};
use outrig::container::enter;
use outrig::error::Result;

use crate::paths;

/// The image-config a fallen-through cascade resolves to.
pub(crate) const DEFAULT_IMAGE: &str = "outrig-default";
/// Image-config and sidecar block hosting the filesystem server.
pub(crate) const FS_IMAGE: &str = "outrig-default-fs";
/// Image-config and sidecar block hosting the shell server.
pub(crate) const SHELL_IMAGE: &str = "outrig-default-shell";

/// Reserved `[images.<name>]` names.
pub(crate) const RESERVED_IMAGES: [&str; 3] = [DEFAULT_IMAGE, FS_IMAGE, SHELL_IMAGE];
/// Reserved `[sidecars.<name>]` names. `DEFAULT_IMAGE` is not among them --
/// the built-in declares no sidecar by that name, so a user's would not clash.
const RESERVED_SIDECARS: [&str; 2] = [FS_IMAGE, SHELL_IMAGE];

const DEFAULT_TOML: &str = include_str!("default.toml");
const SHELL_DOCKERFILE: &str = include_str!("mcp-shell.dockerfile");

/// The MCP server name dropped when the launcher is unavailable. Matches the
/// key in `default.toml`'s `[images.outrig-default.mcp]`.
const SHELL_SERVER: &str = "shell";

/// Whether `name` is one outrig reserves for the built-in default.
pub(crate) fn is_reserved(name: &str) -> bool {
    RESERVED_IMAGES.contains(&name)
}

/// The banner's image-config row, marked when the name came from the built-in
/// default. Whole row rather than just the marker, because `run` and `mcp`
/// held the label as a literal each and only shared the suffix -- which left
/// the half most likely to drift unshared.
pub(crate) fn banner_image_config_row(container_name: &str, builtin_default: bool) -> String {
    let origin = if builtin_default {
        " (built-in default)"
    } else {
        ""
    };
    format!("[outrig] image-config:  {container_name}{origin}")
}

/// The outcome of [`inject`]. Notes are *held* rather than printed: a repo
/// that never falls through to the built-in should stay silent, and only the
/// caller knows whether the resolved name was ours.
pub(crate) struct Injection {
    /// The image-config name to resolve, or `Err` naming the block that vetoed
    /// injection when nothing usable ended up under [`DEFAULT_IMAGE`]. That
    /// happens when a user declares any reserved name other than
    /// `[images.outrig-default]` without declaring that one too: there is
    /// nothing to fall back to. Returning the name rather than assuming it is
    /// what keeps that case from surfacing as an error about a block the user
    /// never wrote, and carrying the vetoing block lets the error name the one
    /// they did.
    pub(crate) resolved: std::result::Result<&'static str, String>,
    /// The built-in itself is in play, as opposed to a user's block that
    /// happens to sit under the same name. Drives the banner marker and the
    /// `outrig__*` self-documentation tools.
    pub(crate) applied: bool,
    pub(crate) notes: Vec<String>,
}

/// Add the built-in default's image-configs and sidecars to `cfg`, unless the
/// user already declares one of the reserved names.
pub(crate) fn inject(cfg: &mut Config) -> Injection {
    if let Some(vetoed) = vetoed(cfg) {
        return vetoed;
    }

    let mut notes = Vec::new();
    let launcher = enter::is_available();
    if !launcher {
        notes.push(format!(
            "warning: this build has no `outrig-enter` launcher, so the built-in default's \
             `fs` server falls back to a read-write bind mount of the workspace and its \
             `shell` server is unavailable. Rebuild outrig with the <arch>-unknown-linux-musl \
             target installed, or with the host's static C library -- see \
             {PUBLIC_DOC_BASE_URL}usage/no-musl.html"
        ));
    }

    // Only materialize when the launcher can actually run it; without one the
    // shell is dropped either way, and writing a Dockerfile nothing builds is
    // pointless work in every session.
    let shell_dir = launcher.then(|| shell_dir_or_note(&mut notes)).flatten();

    // `or_insert`, not `extend`: the built-in is the *lowest*-precedence layer,
    // below both config files. `extend` would state the opposite and leave the
    // shadow veto above as the only thing correcting it.
    let built = shape(launcher, shell_dir.as_deref());
    for (name, image) in built.images {
        cfg.images.entry(name).or_insert(image);
    }
    for (name, sidecar) in built.sidecars {
        cfg.sidecars.entry(name).or_insert(sidecar);
    }

    Injection {
        resolved: Ok(DEFAULT_IMAGE),
        applied: true,
        notes,
    }
}

/// What a session that starts no MCP server runs in, `chosen` the image-config the user's
/// configuration names for it: `None` when that names a block of the user's, and otherwise the
/// built-in's primary injected into `cfg` by [`inject_primary`] -- when `chosen` names nothing,
/// or one of the built-in's own names the configuration does not declare, which means the
/// built-in, as it does to `outrig run` and `outrig build`.
pub(crate) fn primary_for(cfg: &mut Config, chosen: Option<&str>) -> Option<Injection> {
    match chosen {
        Some(name) if !is_reserved(name) || cfg.images.contains_key(name) => None,
        _ => Some(inject_primary(cfg)),
    }
}

/// [`inject`] for a session that starts no MCP server: the built-in's primary
/// image-config alone, with no servers and no sidecars. So nothing is
/// materialized, and there is no launcher note about servers that would not
/// have started anyway.
pub(crate) fn inject_primary(cfg: &mut Config) -> Injection {
    if let Some(vetoed) = vetoed(cfg) {
        return vetoed;
    }
    let mut primary = shape(true, None)
        .images
        .remove(DEFAULT_IMAGE)
        .expect("the built-in default declares its primary image-config");
    primary.mcp_mut().clear();
    cfg.images
        .entry(DEFAULT_IMAGE.to_string())
        .or_insert(primary);
    Injection {
        resolved: Ok(DEFAULT_IMAGE),
        applied: true,
        notes: Vec::new(),
    }
}

/// The injection that does not happen because the user declares one of the
/// reserved names, or `None` when nothing is shadowed.
fn vetoed(cfg: &Config) -> Option<Injection> {
    let block = shadowing_block(cfg)?;
    let note = format!(
        "note: {block} shadows outrig's built-in default image-config; the built-in \
         is not in play"
    );
    Some(Injection {
        // Their `[images.outrig-default]` is usable; a shadow from any of the
        // other reserved names leaves nothing to resolve.
        resolved: cfg
            .images
            .contains_key(DEFAULT_IMAGE)
            .then_some(DEFAULT_IMAGE)
            .ok_or(block),
        applied: false,
        notes: vec![note],
    })
}

/// The materialized shell build context, or `None` with a note appended. A
/// cache directory that cannot be written drops the shell server; it must not
/// make the session unstartable.
fn shell_dir_or_note(notes: &mut Vec<String>) -> Option<PathBuf> {
    let dir = paths::builtin_image_dir(SHELL_IMAGE);
    match materialize(&dir) {
        Ok(()) => Some(dir),
        Err(err) => {
            notes.push(format!(
                "warning: could not write the built-in shell image under {}: {err} -- the \
                 built-in default's `shell` server is unavailable",
                dir.display()
            ));
            None
        }
    }
}

/// Write the embedded Dockerfile into `dir`, skipping the write when the
/// bytes already match. Rewriting every session would be harmless for the
/// content hash -- the non-git context walk hashes content and mode, not
/// mtime or ownership -- but it is pointless I/O on a path every run takes.
fn materialize(dir: &Path) -> Result<()> {
    let path = dir.join("Dockerfile");
    if std::fs::read_to_string(&path).is_ok_and(|current| current == SHELL_DOCKERFILE) {
        return Ok(());
    }
    paths::write_atomic(&path, SHELL_DOCKERFILE)
}

/// The built-in shape for one set of run-time facts. Pure, so both launcher
/// modes are testable on a host that does have the launcher.
///
/// `shell_dir` is the materialized build context, or `None` when the shell
/// server is unavailable -- no launcher to run it, or nowhere to write it.
fn shape(launcher: bool, shell_dir: Option<&Path>) -> Config {
    let mut cfg = Config::load_from_str(DEFAULT_TOML)
        .expect("built-in default config is a compile-time constant, and a test parses it");

    match shell_dir {
        // Set in Rust rather than substituted into the TOML: an absolute cache
        // path is not guaranteed to be TOML-safe (a backslash is a legal byte
        // in a Linux path and an escape in a TOML basic string).
        Some(dir) => {
            cfg.images.insert(
                SHELL_IMAGE.to_string(),
                ImageConfig::from_dockerfile(dir.join("Dockerfile"), dir),
            );
        }
        None => {
            cfg.sidecars.remove(SHELL_IMAGE);
            if let Some(primary) = cfg.images.get_mut(DEFAULT_IMAGE) {
                primary.mcp_mut().remove(SHELL_SERVER);
            }
        }
    }

    // A bind mount is the honest degradation for `fs`: reading and writing the
    // workspace is the same operation either way. It is not honest for a
    // shell, which is why `shell` is dropped above rather than demoted.
    if !launcher && let Some(fs) = cfg.sidecars.get_mut(FS_IMAGE) {
        fs.view = SidecarView::None;
        fs.workspace = SidecarWorkspaceAccess::Rw;
    }

    cfg
}

/// The first reserved block the user already declares, if any, labeled for a
/// message: `` `[images.<name>]` (declared in <path>) `` or
/// `` `[sidecars.<name>]` ``.
///
/// Injection is all-or-nothing. Partial injection produces broken configs: a
/// user `[images.outrig-default]` alongside our `[sidecars.outrig-default-fs]`
/// leaves that block's `args` unreachable, which is a hard
/// `SidecarArgsWithoutEntrypoint` for every command in that repo.
fn shadowing_block(cfg: &Config) -> Option<String> {
    let declared_in = |image: &ImageConfig| {
        image
            .config_source()
            .map(|source| format!(" (declared in {})", source.config_path().display()))
            .unwrap_or_default()
    };

    RESERVED_IMAGES
        .iter()
        .find_map(|name| {
            cfg.images
                .get(*name)
                .map(|image| format!("`[images.{name}]`{}", declared_in(image)))
        })
        .or_else(|| {
            RESERVED_SIDECARS
                .iter()
                .find(|name| cfg.sidecars.contains_key(**name))
                .map(|name| format!("`[sidecars.{name}]`"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use outrig::config::SidecarConfig;
    use tempfile::TempDir;

    /// The row both banners print, so the wording is pinned once rather than
    /// in each of `run`'s and `mcp`'s tests. The marker is the only thing
    /// separating a session that fell through to the built-in from one whose
    /// config named `outrig-default` itself, which is what `doc/usage/run.md`
    /// and `doc/usage/mcp.md` tell a reader to look for.
    #[test]
    fn the_image_config_row_marks_only_what_outrig_supplied() {
        assert_eq!(
            banner_image_config_row("outrig-default", true),
            "[outrig] image-config:  outrig-default (built-in default)"
        );
        assert_eq!(
            banner_image_config_row("rust-dev", false),
            "[outrig] image-config:  rust-dev"
        );
    }

    /// A materialized build context, so the shape referencing it validates.
    fn shell_context() -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        materialize(dir.path()).expect("materialize");
        dir
    }

    /// The guard that proves the built-in shape is legal config. It reaches
    /// every rule the shape could trip -- placement conflicts, unreachable
    /// sidecar args, an entrypoint-less `view`, an invalid build-image name,
    /// and a missing Dockerfile.
    #[test]
    fn both_shapes_validate() {
        let ctx = shell_context();
        let repo = TempDir::new().expect("tempdir");

        for (launcher, dir) in [(true, Some(ctx.path())), (false, None)] {
            shape(launcher, dir)
                .validate(Some(repo.path()))
                .unwrap_or_else(|e| panic!("shape(launcher={launcher}) must validate: {e}"));
        }
    }

    /// The load sets aside a key it does not know rather than failing on it,
    /// so a stale key here would no longer stop the parse above. Nothing in the
    /// built-in config may be set aside.
    #[test]
    fn the_built_in_config_has_no_key_a_load_sets_aside() {
        let cfg = Config::load_from_str(DEFAULT_TOML).expect("parses");
        assert_eq!(cfg.warnings(), []);
    }

    /// `outrig`'s `tests/mcp_placement_parity.rs` proves the public API can
    /// build *this* config, which is what makes "entrypoint-stdio in a named
    /// sidecar is reachable" a claim about something outrig ships rather than
    /// about a shape invented for a test. It works from a copy under its own
    /// fixtures, because `outrig` is published with its `tests/` directory and
    /// a path into this crate would not travel into the `.crate`. This is the
    /// guard that the copy is still this file; without it a change here would
    /// leave that test passing against config nothing ships.
    ///
    /// Reaching across crates is safe from here: the `include_str!` sits in a
    /// `#[cfg(test)]` module, which `cargo package`'s verification build -- lib
    /// and bin targets only -- never expands.
    #[test]
    fn the_parity_fixture_is_a_copy_of_this_config() {
        assert_eq!(
            DEFAULT_TOML,
            include_str!("../../../outrig/tests/fixtures/builtin-default.toml"),
            "copy this file over crates/outrig/tests/fixtures/builtin-default.toml",
        );
    }

    #[test]
    fn with_launcher_both_servers_run_against_the_primary_view() {
        let ctx = shell_context();
        let cfg = shape(true, Some(ctx.path()));

        let primary = &cfg.images[DEFAULT_IMAGE];
        assert_eq!(primary.mcp().len(), 2, "fs and shell");
        assert_eq!(primary.mcp()["fs"].sidecar(), Some(FS_IMAGE));
        assert_eq!(primary.mcp()[SHELL_SERVER].sidecar(), Some(SHELL_IMAGE));

        for name in [FS_IMAGE, SHELL_IMAGE] {
            assert_eq!(cfg.sidecars[name].view, SidecarView::Primary, "{name}");
            assert_eq!(
                cfg.sidecars[name].workspace,
                SidecarWorkspaceAccess::None,
                "{name} must not also bind the workspace"
            );
        }
        assert_eq!(cfg.sidecars[FS_IMAGE].args, ["/workspace"]);
        assert!(cfg.images.contains_key(SHELL_IMAGE));
    }

    #[test]
    fn without_launcher_fs_degrades_to_a_bind_mount_and_shell_is_dropped() {
        let cfg = shape(false, None);

        let fs = &cfg.sidecars[FS_IMAGE];
        assert_eq!(fs.view, SidecarView::None);
        assert_eq!(fs.workspace, SidecarWorkspaceAccess::Rw);
        assert_eq!(
            fs.args,
            ["/workspace"],
            "args name the same tree either way"
        );

        assert!(!cfg.sidecars.contains_key(SHELL_IMAGE));
        assert!(!cfg.images.contains_key(SHELL_IMAGE));
        assert!(!cfg.images[DEFAULT_IMAGE].mcp().contains_key(SHELL_SERVER));
    }

    /// The launcher is present but the cache directory was not writable.
    #[test]
    fn shell_is_dropped_without_a_context_even_when_the_launcher_is_present() {
        let cfg = shape(true, None);

        assert!(!cfg.images.contains_key(SHELL_IMAGE));
        assert!(!cfg.images[DEFAULT_IMAGE].mcp().contains_key(SHELL_SERVER));
        assert_eq!(
            cfg.sidecars[FS_IMAGE].view,
            SidecarView::Primary,
            "fs keeps the view; only the shell depended on the context"
        );
    }

    #[test]
    fn materialize_writes_once_and_is_idempotent() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("Dockerfile");

        materialize(dir.path()).expect("first");
        let first = std::fs::metadata(&path).expect("written").modified().ok();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SHELL_DOCKERFILE);

        materialize(dir.path()).expect("second");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("still there")
                .modified()
                .ok(),
            first,
            "matching bytes must not be rewritten"
        );
    }

    #[test]
    fn materialize_replaces_stale_content() {
        let dir = TempDir::new().expect("tempdir");
        paths::write_atomic(&dir.path().join("Dockerfile"), "FROM scratch\n").expect("stale");

        materialize(dir.path()).expect("refresh");

        let written = std::fs::read_to_string(dir.path().join("Dockerfile")).unwrap();
        assert_eq!(written, SHELL_DOCKERFILE);
    }

    /// Two ways this Dockerfile can rot silently. An unpinned `npm install -g`
    /// changes what the built-in runs between one session and the next; and
    /// the repo's own `mcp-shell` image is the only place this content is
    /// proved against a real session, so the two copies must agree on both the
    /// pin and the `ENTRYPOINT` the launcher requires be a real binary rather
    /// than a `#!` console script.
    #[test]
    fn the_embedded_dockerfile_is_pinned_and_matches_the_dogfooded_image() {
        // `fn` rather than closures: these tie the returned slice's lifetime to
        // the input, which a closure cannot express without annotation.
        fn pin(text: &str) -> &str {
            text.split_once("mcp-server-commands@")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .expect("`mcp-server-commands` must be pinned with `@<version>`")
        }
        fn entrypoint_interpreter(text: &str) -> &str {
            text.split_once("ENTRYPOINT [")
                .and_then(|(_, rest)| rest.split('"').nth(1))
                .expect("an ENTRYPOINT naming the interpreter")
        }

        let dogfood = include_str!("../../../../.agents/outrig/images/mcp-shell/Dockerfile");
        let embedded = pin(SHELL_DOCKERFILE);
        assert!(
            embedded.starts_with(|c: char| c.is_ascii_digit()),
            "expected a version after `mcp-server-commands@`, got {embedded:?}"
        );
        assert_eq!(
            embedded,
            pin(dogfood),
            "pin drifted from the dogfooded image"
        );
        assert_eq!(
            entrypoint_interpreter(SHELL_DOCKERFILE),
            entrypoint_interpreter(dogfood),
            "ENTRYPOINT drifted from the dogfooded image"
        );
    }

    #[test]
    fn injection_is_skipped_when_a_reserved_image_name_is_taken() {
        for name in RESERVED_IMAGES {
            let mut cfg = Config::default();
            cfg.images
                .insert(name.to_string(), ImageConfig::from_image_name("mine:1"));

            let injection = inject(&mut cfg);

            assert!(!injection.applied, "{name}");
            assert_eq!(cfg.images.len(), 1, "{name}: nothing else was added");
            assert!(cfg.sidecars.is_empty(), "{name}: no sidecars were added");
            assert!(
                injection.notes[0].contains(name),
                "{name}: named in the note"
            );
        }
    }

    #[test]
    fn injection_is_skipped_when_a_reserved_sidecar_name_is_taken() {
        for name in RESERVED_SIDECARS {
            let mut cfg = Config::default();
            cfg.sidecars
                .insert(name.to_string(), SidecarConfig::new("mine:1"));

            let injection = inject(&mut cfg);

            assert!(!injection.applied, "{name}");
            assert!(cfg.images.is_empty(), "{name}: nothing was added");
            assert_eq!(cfg.sidecars.len(), 1, "{name}");
            assert!(
                injection.notes[0].contains(name),
                "{name}: named in the note"
            );
        }
    }

    /// What a veto leaves behind, which `doc/usage/mcp.md` and
    /// `doc/reference/cli.md` state: an `[images.outrig-default]` of the
    /// user's own still resolves, so the session runs on it, while the other
    /// four reserved names leave nothing to fall through to and startup ends.
    /// The docs claimed for three releases that only a sidecar block could
    /// veto at all, and the error that ends startup went on blaming one; the
    /// `Err` carries the block that actually did it.
    #[test]
    fn a_veto_leaves_only_a_users_own_default_image_resolvable() {
        let mut cfg = Config::default();
        cfg.images.insert(
            DEFAULT_IMAGE.to_string(),
            ImageConfig::from_image_name("mine:1"),
        );
        let injection = inject(&mut cfg);
        assert!(!injection.applied);
        assert_eq!(
            injection.resolved,
            Ok(DEFAULT_IMAGE),
            "a user's own [images.{DEFAULT_IMAGE}] is still usable"
        );

        for name in RESERVED_SIDECARS {
            let mut cfg = Config::default();
            cfg.images
                .insert(name.to_string(), ImageConfig::from_image_name("mine:1"));
            assert_eq!(inject(&mut cfg).resolved, Err(format!("`[images.{name}]`")));

            let mut cfg = Config::default();
            cfg.sidecars
                .insert(name.to_string(), SidecarConfig::new("mine:1"));
            assert_eq!(
                inject(&mut cfg).resolved,
                Err(format!("`[sidecars.{name}]`"))
            );
        }
    }

    /// `[sidecars.outrig-default]` is deliberately *not* reserved: the
    /// built-in declares no sidecar by that name, so a user's cannot clash
    /// with it and there is nothing to step aside for.
    #[test]
    fn a_sidecar_named_for_the_default_image_is_not_a_veto() {
        let mut cfg = Config::default();
        cfg.sidecars
            .insert(DEFAULT_IMAGE.to_string(), SidecarConfig::new("mine:1"));

        let injection = inject(&mut cfg);

        assert!(
            injection.applied,
            "`[sidecars.{DEFAULT_IMAGE}]` is not a reserved name"
        );
        assert_eq!(injection.resolved, Ok(DEFAULT_IMAGE));
    }

    #[test]
    fn reserved_names_are_exactly_the_ones_injected() {
        let ctx = shell_context();
        let cfg = shape(true, Some(ctx.path()));

        for name in cfg.images.keys() {
            assert!(is_reserved(name), "{name} is injected but not reserved");
        }
        for name in cfg.sidecars.keys() {
            assert!(
                RESERVED_SIDECARS.contains(&name.as_str()),
                "{name} is injected but not reserved"
            );
        }
    }

    /// `run-new` starts no MCP server, so it takes the built-in's primary alone:
    /// the same image, with no servers, no sidecars, nothing materialized, and
    /// no note about servers it would not have started.
    #[test]
    fn the_primary_alone_brings_no_server_and_no_sidecar() {
        let mut cfg = Config::default();
        let injection = inject_primary(&mut cfg);

        assert_eq!(injection.resolved, Ok(DEFAULT_IMAGE));
        assert!(injection.applied, "the built-in is in play");
        assert!(injection.notes.is_empty(), "{:?}", injection.notes);
        assert_eq!(cfg.images.keys().collect::<Vec<_>>(), [DEFAULT_IMAGE]);
        assert!(cfg.images[DEFAULT_IMAGE].mcp().is_empty());
        assert_eq!(
            cfg.images[DEFAULT_IMAGE].image_name(),
            shape(true, None).images[DEFAULT_IMAGE].image_name(),
        );
        assert!(cfg.sidecars.is_empty());
    }
}
