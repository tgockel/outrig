//! Image build via buildah with content-addressed cache.
//!
//! The cache-key helper produces a deterministic 16-hex-char key over
//! `(Dockerfile bytes, resolved build-args, OutRig labels, context content)`.
//! Built images are tagged `<image-config-name>:<key>` (the nameless library
//! path falls back to `outrig-cache:<key>`). [`ensure_image`] probes that tag
//! first; on miss it shells out to `buildah build`. Buildah's own layer cache
//! still helps speed up the build itself when we miss; the project-level tag
//! cache exists so a *hit* skips buildah entirely.
//!
//! A build's inputs are hashed again just before buildah starts and once it
//! finishes, and the build is discarded rather than tagged if the key moved or
//! anything it read was touched in between ([`OutrigError::BuildContextChanged`]).

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt::{self, Write as _};
use std::io::ErrorKind;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::config::{ImageConfig, ImageSourceRef, ResolvedEnvValue, resolve_against};
use crate::container::embedded::{self, mcp_config_to_labels, merged_mcp_config_to_labels};
use crate::engine_env;
use crate::error::{IoPathExt, OutrigError, Result};
use crate::process::{self, Cmd, Transcript};
use crate::supervise::{CLEANUP_RETRIES, CleanupGuard, RETRY_BACKOFF, Reissue};

/// Repository used for build-type images that have no image-config name (the
/// nameless library path: [`crate::Outrig::launch`] with a raw build spec).
/// Named call paths use the image-config name as the repository instead, so a
/// built image reads as `<image-config-name>:<hash>` in `podman images`.
const TAG_PREFIX: &str = "outrig-cache";
const KEY_HEX_LEN: usize = 16;
const UNNAMED_IMAGE: &str = "<image>";
const DOCKER_TRANSPORT_PREFIX: &str = "docker://";
const UNSUPPORTED_REMOTE_TRANSPORTS: &[&str] = &[
    "containers-storage:",
    "dir:",
    "docker-archive:",
    "docker-daemon:",
    "oci:",
    "oci-archive:",
];

/// How long a stopped `buildah build` gets to reach its own ending before
/// `SIGKILL` follows.
///
/// A `SIGTERM` reaching buildah mid-`RUN` is forwarded to the command in the
/// stage container and escalated there; the build then fails and unwinds
/// through its own stage cleanup. So the grace has to cover buildah's
/// escalation *plus* the removal of every working container the build made,
/// not merely the time to deliver a signal. The drop returns at once and a
/// reap task pays the grace; [`with_build_cleanup`] waits for that task when
/// the caller must keep its runtime alive. Erring long costs a process that
/// lingers, and erring short costs the
/// leak this exists to prevent. Measured on buildah 1.33.7, the whole unwind
/// takes about 200 ms.
pub(crate) const BUILD_TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(any(test, feature = "e2e"))]
tokio::task_local! {
    /// Set for the duration of one [`ungraceful_build_termination`] call.
    ///
    /// Task-local rather than a process-wide flag: the override then belongs
    /// to the call being tested instead of to whichever test happens to be
    /// running, and needs no lock, no reset, and no guard against a panicking
    /// test leaving it on.
    static FORCE_UNGRACEFUL_BUILD: ();
}

/// How a cancelled `buildah build` is stopped.
///
/// The only command outrig asks to stop rather than killing outright. Its
/// per-stage working containers carry no mark outrig can put on them and no
/// mark `buildah containers --filter` could select by, so the sole process
/// able to prove which ones belong to this build is buildah, which holds
/// their ids. A `SIGTERM` reaching it during a `RUN` fails the build, and the
/// build unwinds through its own stage cleanup on the way out.
///
/// Not a guarantee, and deliberately not described as one. Outside a `RUN`
/// -- during a pull, a `COPY`, the final commit, or the seam between two
/// `RUN`s -- buildah has no handler registered and dies where it stands, and
/// so does it if outrig's runtime goes away inside the grace, which a caller
/// that [abandons](crate::Abandonable) the build rather than dropping it waits
/// out. What is left over is what `outrig clean --build-containers` exists to
/// collect.
fn build_termination() -> process::Termination {
    #[cfg(any(test, feature = "e2e"))]
    if FORCE_UNGRACEFUL_BUILD.try_with(|()| ()).is_ok() {
        return process::Termination::Kill;
    }
    process::Termination::TermThenKill(BUILD_TERM_GRACE)
}

/// Run a future and wait for graceful build-process stops it initiates before
/// returning its result. Wrap the cancellation race, not just the build: the
/// race must drop the build while this scope is still active.
///
/// This lets a command shut its Tokio runtime down without cutting short the
/// bounded grace given to buildah. Only builds polled directly in this task
/// are covered, not builds in spawned tasks. Dropping this future itself
/// retains the usual detached cleanup behavior; temporary-tag removal is
/// detached independently and need not finish before this function returns.
pub async fn with_build_cleanup<F: std::future::Future>(future: F) -> F::Output {
    process::with_graceful_cleanup(future).await
}

/// Run `build` with a cancellation killing buildah outright, as it did before
/// the graceful stop existed.
///
/// Exists so a live-engine test can *show* the working-container leak come
/// back when the stop is taken away, rather than assume the assertion that
/// passes would have failed without it. Compiled only for tests and the `e2e`
/// feature, so it is not part of the shipped surface.
#[cfg(any(test, feature = "e2e"))]
pub async fn ungraceful_build_termination<F: std::future::Future>(build: F) -> F::Output {
    FORCE_UNGRACEFUL_BUILD.scope((), build).await
}

/// Repository name for a build-type image: the image-config name, falling back
/// to [`TAG_PREFIX`] for the nameless library path ([`UNNAMED_IMAGE`]).
fn tag_repo(image: &str) -> &str {
    if image == UNNAMED_IMAGE {
        TAG_PREFIX
    } else {
        image
    }
}

/// A resolved image reference -- either a registry name (`docker.io/x:1`) or a
/// build-type cache tag (`<repo>:<key>`). The wrapped `String` is private so a
/// future tag form, or validation of one, stays a crate-internal change;
/// [`ImageTag::as_str`] and [`Display`](fmt::Display) are the read paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageTag(String);

impl ImageTag {
    /// Wrap an already-resolved image reference. Nothing is validated: the
    /// only producers are this module's tag computation and a caller naming an
    /// image podman will resolve.
    pub fn new(tag: impl Into<String>) -> Self {
        Self(tag.into())
    }

    /// The reference as podman and buildah want it on a command line.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the tag for its reference, for callers that hand a `String`
    /// onward rather than borrowing it.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<String> for ImageTag {
    fn from(tag: String) -> Self {
        Self(tag)
    }
}

/// The engine's own content id for one image, as podman reports it: the
/// `sha256:` digest of its config, which names a fixed set of layers and
/// labels for as long as that image exists on the machine.
///
/// A tag is a *pointer*: `registry/x:latest` means whatever the last pull put
/// there, and a pull between a container starting and something asking about
/// its image moves it. An id does not move, so a read addressed by one is a
/// read of the image that is actually running. The field is private and there
/// is no `From<String>`, so the only way to have one is [`image_id`] taking it
/// out of what the engine printed -- without that, "the image" is a `String`
/// like any other and every fallback that produces one, a tag included,
/// type-checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageId(String);

impl ImageId {
    /// The id as podman wants it where it takes an image.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ImageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Length of the hex digest in an image id, `sha256:` prefix excluded.
const IMAGE_DIGEST_LEN: usize = 64;

/// The image id in what `podman inspect --format {{.Image}}` printed, if what
/// it printed is one.
///
/// Podman writes the bare 64-character digest; an engine that writes the
/// `sha256:`-prefixed form is read too, since podman accepts either where it
/// takes an image. Anything else -- a tag, a short id, an empty field, an
/// error -- is `None` rather than something to address an image by: the
/// caller's alternative is the tag it is trying not to use, so a lenient read
/// here would put the moving pointer back on the path it was taken off.
pub(crate) fn image_id(printed: &str) -> Option<ImageId> {
    let trimmed = printed.trim();
    let digest = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
    (digest.len() == IMAGE_DIGEST_LEN
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
    .then(|| ImageId(trimmed.to_string()))
}

impl fmt::Display for ImageTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of [`ensure_image`]: the resolved tag plus whether the buildah
/// step was skipped (the tag was already cached). Callers use the flag to
/// drive output -- a cache hit can print a one-line summary, a miss wants
/// the verbose header + buildah stream.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ImageBuildOutcome {
    pub tag: ImageTag,
    pub cache_hit: bool,
}

/// Where a cache-miss `buildah build` or `podman pull` writes its output
/// while it runs. See [`ensure_tagged_image_for_with_output`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildOutput {
    /// Held in memory. A failure carries the last 1 MiB of stderr.
    Captured,
    /// Each line to this process's stderr as `[buildah] <line>` (or
    /// `[podman] <line>` for a pull) as it arrives, so a build that takes
    /// minutes is seen to be running. Once: a [`Transcript`] that already
    /// mirrors to stderr suppresses the live copy. A failure carries no
    /// stderr tail, because the lines are already above it.
    Stderr,
}

pub(crate) struct CacheKey;

impl CacheKey {
    /// Hash `(Dockerfile bytes, sorted build-args, context content)` into a
    /// 16-hex-char blake3 prefix. The build-args must already be resolved to
    /// concrete values. Caller passes absolute paths; `ensure_image` resolves
    /// relative-to-repo-root before calling. Repo-local builds use
    /// [`CacheKey::compute_with_labels`] instead.
    #[cfg(test)]
    pub(crate) async fn compute(
        dockerfile: &Path,
        build_args: &BTreeMap<String, String>,
        context: &Path,
    ) -> Result<String> {
        Self::compute_with_labels(dockerfile, build_args, context, &BTreeMap::new()).await
    }

    /// Hash the same build inputs as [`CacheKey::compute`], plus the labels
    /// OutRig will stamp onto repo-local build images. Label changes therefore
    /// produce new tags instead of stale `org.outrig.mcp` metadata. No labels
    /// key the same as [`CacheKey::compute`]. Builds use [`CacheKey::stamped`].
    #[cfg(test)]
    pub(crate) async fn compute_with_labels(
        dockerfile: &Path,
        build_args: &BTreeMap<String, String>,
        context: &Path,
        labels: &BTreeMap<String, String>,
    ) -> Result<String> {
        Ok(Self::stamped(dockerfile, build_args, context, labels)
            .await?
            .0)
    }

    /// [`CacheKey::compute_with_labels`], with the [`Stamps`] of every path the
    /// key read.
    pub(crate) async fn stamped(
        dockerfile: &Path,
        build_args: &BTreeMap<String, String>,
        context: &Path,
        labels: &BTreeMap<String, String>,
    ) -> Result<(String, Stamps)> {
        let mut hasher = blake3::Hasher::new();
        let mut stamps = Stamps::default();

        hash_dockerfile(dockerfile, &mut hasher, &mut stamps).await?;

        hash_pairs(build_args, &mut hasher);
        if !labels.is_empty() {
            hasher.update(b"\n[outrig-labels]\n");
            hash_pairs(labels, &mut hasher);
        }

        hash_context(context, &mut hasher, &mut stamps).await?;
        // buildah is handed the context's path, and follows any link in it.
        stamps.record_followed(context)?;

        let hex = hasher.finalize().to_hex();
        Ok((hex.as_str()[..KEY_HEX_LEN].to_string(), stamps))
    }
}

/// How each path a cache key read looked when it was read: by absolute path,
/// its device and inode, mode, size, and modification and change times.
///
/// A key compares content at the moment it is hashed, and buildah reads the
/// context at each `COPY`, in between two such moments. An edit made after
/// one hash and undone before the next is invisible to both, yet a `COPY`
/// between them may have taken it (#734). Stamps see it: a write, a rename
/// over a file, or an entry added to or removed from a directory advances
/// `ctime`, which nothing but the kernel's clock sets, so the undo cannot
/// put it back. Comparing the stamps taken before a build with those after
/// refuses any such change -- including one that left the content as it
/// was, like a `git stash` and `git stash pop`, or an ignored file created
/// in a keyed directory. Those cost a rebuild; a stale key costs a wrong
/// image.
///
/// Paths reached by following symlinks -- the Dockerfile and the context
/// directory, which buildah opens through any link -- are kept apart from the
/// context walk's own, which stats a link rather than what it points to: a
/// Dockerfile in the context that links elsewhere is stamped both ways.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Stamps {
    walked: BTreeMap<PathBuf, Stamp>,
    followed: BTreeMap<PathBuf, Stamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

impl Stamps {
    /// `path` as the context walk met it, `meta` from a `stat` that does not
    /// follow a link.
    fn record(&mut self, path: &Path, meta: &std::fs::Metadata) {
        self.walked.insert(path.to_path_buf(), Stamp::of(meta));
    }

    fn extend(&mut self, other: Stamps) {
        self.walked.extend(other.walked);
        self.followed.extend(other.followed);
    }

    /// Stamp `path` as opening it reaches it: each symlink resolved on the way,
    /// in any component, and what it ends at. A link re-pointed and put back
    /// is a new link, so the undo shows here even where the file it ends at
    /// never changed.
    fn record_followed(&mut self, path: &Path) -> Result<()> {
        // The kernel's own limit on links followed in one lookup.
        const MAX_LINKS: usize = 40;
        let start = std::path::absolute(path).path_ctx("resolve", path)?;
        let mut resolved = PathBuf::new();
        // Still to walk, next component last.
        let mut pending: Vec<PathBuf> = Vec::new();
        let push = |pending: &mut Vec<PathBuf>, path: &Path| {
            pending.extend(path.components().rev().map(|c| c.as_os_str().into()));
        };
        push(&mut pending, &start);
        let mut links = 0;
        while let Some(component) = pending.pop() {
            match component.components().next() {
                Some(Component::CurDir) | None => continue,
                // `resolved` holds no links, so this is the directory above.
                Some(Component::ParentDir) => {
                    resolved.pop();
                    continue;
                }
                _ => {}
            }
            // An absolute component (a link's target) replaces `resolved`.
            let next = resolved.join(&component);
            let meta = std::fs::symlink_metadata(&next).path_ctx("stat", &next)?;
            if !meta.file_type().is_symlink() {
                resolved = next;
                continue;
            }
            links += 1;
            if links > MAX_LINKS {
                // A loop: the kernel's own refusal names it.
                std::fs::metadata(path).path_ctx("stat", path)?;
                return Ok(());
            }
            self.followed.insert(next.clone(), Stamp::of(&meta));
            let target = std::fs::read_link(&next).path_ctx("read", &next)?;
            // Relative to the link's directory, which `resolved` still is.
            push(&mut pending, &target);
        }
        let meta = std::fs::metadata(&resolved).path_ctx("stat", &resolved)?;
        self.followed.insert(resolved, Stamp::of(&meta));
        Ok(())
    }
}

/// `pairs` as the lines a cache key hashes: `key=value` and a newline each, in key order.
///
/// A backslash or newline in a key or value is written `\\` or `\n`, so a line holds one pair
/// and a value cannot spell the next. A pair with neither is written as it always was. A key
/// holding `=` needs no escape: buildah splits `--build-arg` at the first one, so `A=1`/`x` and
/// `A`/`1=x` reach it as the same argument.
fn pairs_block(pairs: &BTreeMap<String, String>) -> String {
    let escape = |s: &str| s.replace('\\', r"\\").replace('\n', r"\n");
    let mut block = String::new();
    for (k, v) in pairs {
        let _ = writeln!(block, "{}={}", escape(k), escape(v));
    }
    block
}

/// Hash `pairs` as [`pairs_block`] writes them, after a `0xFF` byte if it escaped anything.
///
/// Escaping writes a newline as a backslash and an `n`, and a backslash as two. Those are the
/// bytes a release before the escaping hashed for a backslash and an `n`, and for two backslashes.
/// The image store outlives an upgrade and a cache probe asks only whether a tag exists, so a key
/// computed from them would reuse the image built for the other value. That release hashed only
/// UTF-8 text here, which never holds `0xFF`, so the byte keeps an escaped block from matching
/// anything it hashed. A backslash gets into the block only as an escape, so a block without one
/// is hashed as it always was, and an image whose pairs hold neither character keeps its tag.
/// Read `dockerfile` and hash its content's digest, not the bytes themselves, into `hasher`.
///
/// A 32-byte blake3 digest is fixed-width, so it frames the Dockerfile unambiguously from
/// whatever `hasher` is fed next -- the resolved build-args block, in both callers. Hashing the
/// raw bytes left no boundary between the two: a Dockerfile ending `# A=1\n`, built with no
/// build args, fed the hasher the same bytes as one ending `# ` with no trailing newline, built
/// with `A=1`, and the second build reused the first's image with `ARG A` unset. See #583.
async fn hash_dockerfile(
    dockerfile: &Path,
    hasher: &mut blake3::Hasher,
    stamps: &mut Stamps,
) -> Result<()> {
    stamps.record_followed(dockerfile)?;
    let dockerfile_bytes = tokio::fs::read(dockerfile)
        .await
        .path_ctx("read", dockerfile)?;
    hasher.update(blake3::hash(&dockerfile_bytes).as_bytes());
    Ok(())
}

fn hash_pairs(pairs: &BTreeMap<String, String>, hasher: &mut blake3::Hasher) {
    let block = pairs_block(pairs);
    if block.contains('\\') {
        hasher.update(b"\xff");
    }
    hasher.update(block.as_bytes());
}

/// Resolve `build-args` for an image-config. Literal values pass through;
/// `${VAR}` references are read from the host environment and framed with the
/// image name plus the build-arg key on failure. Each keeps its source, so the
/// build passes a reference by name and shows it as `KEY=${VAR}`.
pub(crate) fn resolve_build_args(
    image: &str,
    cfg: &ImageConfig,
) -> Result<BTreeMap<String, ResolvedEnvValue>> {
    let mut resolved = BTreeMap::new();
    for (key, value) in cfg.build_args() {
        let value = ResolvedEnvValue::resolve(value.clone()).map_err(|source| {
            OutrigError::BuildArgResolveFailed {
                image: image.to_string(),
                key: key.clone(),
                source,
            }
        })?;
        resolved.insert(key.clone(), value);
    }
    Ok(resolved)
}

fn repo_build_cache_labels(cfg: &ImageConfig) -> Result<BTreeMap<String, String>> {
    // Sidecar-placed entries run in other containers; they neither belong in
    // this image's label nor affect its cache key.
    let mut labels = cfg.project_labels.clone();
    labels.extend(mcp_config_to_labels(&embedded::primary_scoped_mcp(
        cfg.mcp(),
    ))?);
    Ok(labels)
}

/// Compute the deterministic `<repo>:<key>` tag for `cfg` without touching
/// buildah. For image-name configs, the tag is the literal `image-name` value.
/// This resolves `build-args` first because the cache key tracks the concrete
/// values passed to buildah. Useful when a caller wants to print the tag
/// *before* deciding whether to build (e.g. the `outrig build` CLI's verbose
/// header in `doc/usage/build.md`). This nameless variant uses the
/// `outrig-cache` repository; prefer [`compute_tag_for`] when the image-config
/// name is known so the built image is self-describing.
pub async fn compute_tag(cfg: &ImageConfig, repo_root: &Path) -> Result<ImageTag> {
    compute_tag_for(UNNAMED_IMAGE, cfg, repo_root).await
}

/// Named-image variant of [`compute_tag`]. The image-config name becomes the
/// repository of a build-type tag (`<name>:<key>`) so `podman images` shows
/// where the image came from. Also used when config-derived build args may
/// need `${VAR}` resolution so errors can identify the source image-config.
pub async fn compute_tag_for(image: &str, cfg: &ImageConfig, repo_root: &Path) -> Result<ImageTag> {
    match cfg.source() {
        ImageSourceRef::Image { image_name } => Ok(ImageTag::new(image_name)),
        ImageSourceRef::Build { .. } => {
            let build_args = resolve_build_args(image, cfg)?;
            compute_tag_with_build_args(tag_repo(image), cfg, repo_root, &build_args).await
        }
    }
}

async fn compute_tag_with_build_args(
    repo: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    build_args: &BTreeMap<String, ResolvedEnvValue>,
) -> Result<ImageTag> {
    Ok(stamped_tag(repo, cfg, repo_root, build_args).await?.0)
}

/// [`compute_tag_with_build_args`], with the [`Stamps`] of what it read.
async fn stamped_tag(
    repo: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    build_args: &BTreeMap<String, ResolvedEnvValue>,
) -> Result<(ImageTag, Stamps)> {
    let (dockerfile, context) = cfg.resolved_build_paths(repo_root);
    let labels = repo_build_cache_labels(cfg)?;
    // The key covers the values buildah receives, however each is passed.
    let values = build_args
        .iter()
        .map(|(key, value)| (key.clone(), value.value().to_owned()))
        .collect();
    let (key, stamps) = CacheKey::stamped(&dockerfile, &values, &context, &labels).await?;
    Ok((ImageTag::new(format!("{repo}:{key}")), stamps))
}

/// The [`Stamps`] of `cfg`'s inputs as `buildah build` is about to read them, refusing if they
/// no longer hash to `tag`.
///
/// `tag` may have been computed long before -- a caller prints it, probes the cache, and only
/// then builds -- so it is checked here, against the same walk the stamps come from. Hand the
/// result to [`ensure_key_still_holds`] once buildah finishes.
async fn key_before_build(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    build_args: &BTreeMap<String, ResolvedEnvValue>,
    tag: &ImageTag,
) -> Result<Stamps> {
    let (now, stamps) = stamped_tag(tag_repo(image), cfg, repo_root, build_args).await?;
    if now == *tag {
        return Ok(stamps);
    }
    Err(context_changed(image, tag))
}

/// Refuse to name a finished build `tag` if its inputs changed while buildah ran.
///
/// buildah reads the context as each `COPY` runs rather than when the build starts. A file
/// saved while an earlier `RUN` was still going is one the image holds and the key does not
/// hash, and under that key the image would be served the next time the old content came back
/// (#392). Hashing again catches an edit that lasts to the end of the build; comparing the
/// [`Stamps`] [`key_before_build`] took with this walk's also catches one undone before the end,
/// which a `COPY` in between may still have taken (#734). Called after `buildah build` and
/// before anything is named `tag`, so the temporary image [`into_temp_tag`] removes on the
/// error is all that exists. The same check also trips on an edit after the last `COPY`, which
/// no key can tell from one before it.
async fn ensure_key_still_holds(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    build_args: &BTreeMap<String, ResolvedEnvValue>,
    tag: &ImageTag,
    before: &Stamps,
) -> Result<()> {
    let after = key_before_build(image, cfg, repo_root, build_args, tag).await?;
    if after == *before {
        return Ok(());
    }
    Err(context_changed(image, tag))
}

fn context_changed(image: &str, tag: &ImageTag) -> OutrigError {
    OutrigError::BuildContextChanged {
        image: image.to_string(),
        tag: tag.to_string(),
    }
}

/// Refuse before any build work starts if `session_dir` -- the directory a
/// fresh session is about to write `session.json`, `logs/`, and (with `-v`) a
/// live transcript into -- lies inside `cfg`'s build context and nothing
/// excludes it there. Keying the build and writing the session before the
/// build runs (`ensure_key_still_holds`) catches an edit the hash missed
/// only after the whole build is thrown away; this runs earlier, before
/// [`compute_tag_for`] hashes anything, so the directory's own future writes
/// never reach a hash or a `buildah build` invocation at all (#909).
///
/// `session_dir` is passed already resolved to its *logical* path -- existing
/// components canonicalized, a not-yet-created tail appended as written --
/// because the caller checks this before the directory (or, for an
/// auto-allocated session, its final `<sid>` component) necessarily exists.
/// It is the caller's job to pass the directory that will actually be
/// created: an auto-allocated session's own `<root>/<sid>`, not the session
/// root above it, whose own ignore status can differ from a child's (a
/// `sessions/*` rule excludes every child without excluding `sessions`
/// itself).
///
/// `Ok(())` for an `image-name` source, which builds nothing and so has no
/// context to collide with; for a context that does not resolve (the build
/// that follows reports that with a clearer error); and for a directory
/// outside the context, or inside it but excluded by an ignore rule a git
/// context honors -- including a nested repository's own rule over a
/// directory under it, as `hash_git_tree` honors. A non-git context has no
/// ignore mechanism at all, so there every directory inside it conflicts.
/// An ignored path also conflicts when the hasher falls back to the whole
/// tree because every file is ignored, at any repository boundary (#920),
/// tracked entries expose directory creation or session-output shape changes, or
/// an admitted symlink reaches it through a whole-referent walk (#921).
pub async fn refuse_session_dir_in_build_context(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    session_dir: &Path,
    session_dir_logical: &Path,
) -> Result<()> {
    refuse_session_path_in_build_context(
        image,
        cfg,
        repo_root,
        session_dir,
        session_dir_logical,
        true,
    )
    .await
}

/// Refuse a fresh session's registry symlink inside an unignored build context.
///
/// Like [`refuse_session_dir_in_build_context`], but probes a file-shaped entry:
/// directory-only ignore rules for the final component do not exclude a symlink.
/// `entry_logical` must resolve the entry's parent, not follow an existing entry
/// to its target. Missing parents are temporarily created to query their owning
/// repository's ignore rules and removed even if the future is canceled.
/// Call before [`compute_tag_for`] and before creating the session record.
pub async fn refuse_session_registry_entry_in_build_context(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    entry: &Path,
    entry_logical: &Path,
) -> Result<()> {
    refuse_session_path_in_build_context(image, cfg, repo_root, entry, entry_logical, false).await
}

async fn refuse_session_path_in_build_context(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    session_path: &Path,
    session_path_logical: &Path,
    directory: bool,
) -> Result<()> {
    let ImageSourceRef::Build { .. } = cfg.source() else {
        return Ok(());
    };
    let (_, context) = cfg.resolved_build_paths(repo_root);
    let Ok(context_canon) = tokio::fs::canonicalize(&context).await else {
        return Ok(());
    };
    if session_path_logical != context_canon && !session_path_logical.starts_with(&context_canon) {
        return Ok(());
    }
    // The context root itself: nothing excludes a context from its own
    // build, so there is no rule to even ask about.
    let probe = if session_path_logical == context_canon {
        SessionPathIgnore::default()
    } else if directory {
        directory_is_ignored(&context_canon, session_path_logical).await?
    } else {
        registry_entry_is_ignored(&context_canon, session_path_logical).await?
    };
    let ignored = probe.ignored;
    if ignored
        && probe.honors_ignore
        && context_honors_ignore_at(&context_canon, session_path_logical).await?
    {
        if let Some(link) =
            session_path_via_symlink(&context_canon, session_path_logical, directory).await?
        {
            return Err(OutrigError::SessionPathViaSymlinkInBuildContext {
                image: image.to_string(),
                path: session_path.to_path_buf(),
                link: context_canon.join(link),
                context,
            });
        }
        return Ok(());
    }
    let git_context = is_git_context(&context_canon).await?;
    Err(if directory {
        OutrigError::SessionDirInBuildContext {
            image: image.to_string(),
            dir: session_path.to_path_buf(),
            context,
            git_context,
            context_root: session_path_logical == context_canon,
            whole_tree: ignored,
        }
    } else {
        OutrigError::SessionRegistryEntryInBuildContext {
            image: image.to_string(),
            entry: session_path.to_path_buf(),
            context,
            git_context,
            whole_tree: ignored,
        }
    })
}

/// An ignore match is an exemption only if every tree the hasher enters on
/// the way to `path` uses ignore rules. An all-ignored tree (including a nested
/// repository) or a plain-tree submodule is hashed whole instead (#920).
async fn context_honors_ignore_at(context: &Path, path: &Path) -> Result<bool> {
    Ok(context_git_trees_at(context, path)
        .await?
        .is_some_and(|views| views.honors_ignore))
}

/// Every containing Git view the hasher independently visits, including
/// overlapping directory entries from an unmerged index. Leaves need their
/// own ignore answer; a sibling route's ignore rule cannot exempt them.
struct ContextGitTrees {
    entered: Vec<PathBuf>,
    leaves: Vec<PathBuf>,
    honors_ignore: bool,
}

async fn context_git_trees_at(context: &Path, path: &Path) -> Result<Option<ContextGitTrees>> {
    if !is_git_context(context).await? {
        return Ok(None);
    }
    let mut views = ContextGitTrees {
        entered: Vec::new(),
        leaves: Vec::new(),
        honors_ignore: true,
    };
    let mut pending = vec![context.to_path_buf()];
    let mut seen = HashSet::new();
    while let Some(tree) = pending.pop() {
        if !seen.insert(tree.clone()) {
            continue;
        }
        views.entered.push(tree.clone());
        let listing = git_tree_listing(&tree).await?;
        if listing.whole_tree {
            views.honors_ignore = false;
            views.leaves.push(tree);
            continue;
        }
        let containing: Vec<_> = listing
            .entries
            .into_iter()
            .filter_map(|(rel, meta)| {
                let candidate = tree.join(OsStr::from_bytes(&rel));
                (meta.is_dir() && path.starts_with(&candidate)).then_some(candidate)
            })
            .collect();
        if containing.is_empty() {
            views.leaves.push(tree);
            continue;
        }
        let mut plain_tree = false;
        for nested in containing {
            if is_worktree_root(&nested).await? {
                pending.push(nested);
            } else {
                plain_tree = true;
            }
        }
        if plain_tree {
            views.honors_ignore = false;
            views.leaves.push(tree);
        }
    }
    Ok(Some(views))
}

/// Find an admitted link whose referent walk can include session writes.
/// Use the hasher's repository boundaries and resolver, not host canonicalize:
/// COPY resolves absolute targets and `..` against the context root. Referents
/// are walked whole, including ignored paths and further links. No file content
/// is read, and a dangling target can still name a future session directory.
async fn session_path_via_symlink(
    context: &Path,
    session_path: &Path,
    directory: bool,
) -> Result<Option<PathBuf>> {
    let mut trees = vec![PathBuf::new()];
    #[derive(Default)]
    struct Probe {
        rel: PathBuf,
        via: Option<PathBuf>,
        // Referent roots may fail stat, unlike entries of a traversed tree.
        referent: bool,
        route: Option<PathBuf>,
        // Optional intermediate walks can stop at inaccessible inputs.
        optional: bool,
    }
    let mut seeds = Vec::new();
    while let Some(dir) = trees.pop() {
        let listing = git_tree_listing(&context.join(&dir)).await?;
        if listing.whole_tree {
            // The root fallback was already refused by context_honors_ignore_at.
            // A nested fallback follows links just like TreeHasher::new.
            seeds.push(Probe {
                rel: dir,
                ..Probe::default()
            });
            continue;
        }
        for (rel, meta) in listing.entries {
            let rel = dir.join(OsStr::from_bytes(&rel));
            if meta.is_dir() {
                if is_worktree_root(&context.join(&rel)).await? {
                    trees.push(rel);
                } else {
                    seeds.push(Probe {
                        rel,
                        ..Probe::default()
                    });
                }
            } else if meta.file_type().is_symlink() {
                seeds.push(Probe {
                    rel,
                    ..Probe::default()
                });
            }
        }
    }
    let (context, session_path) = (context.to_path_buf(), session_path.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let mut seen = HashSet::new();
        let mut probed_directories = HashSet::new();
        let mut extra_directory_routes = 0;
        let mut stamps = Stamps::default();
        let mut sensitivity = TreeHasher::new(&context);
        while let Some(Probe {
            rel,
            via,
            referent,
            mut route,
            optional,
        }) = seeds.pop()
        {
            let path = context.join(&rel);
            if let Some(link) = &via
                && session_path_is_written(&session_path, &path, directory)
            {
                return Ok(Some(link.clone()));
            }
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(_) if referent => continue,
                Err(err) if optional && err.kind() == ErrorKind::PermissionDenied => continue,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err).path_ctx("stat", &path),
            };
            if meta.is_dir() && route.is_some() && !sensitivity.is_route_sensitive(&rel)? {
                route = None;
            }
            if !seen.insert((rel.clone(), route.clone())) {
                continue;
            }
            if meta.is_dir() && route.is_some() && !probed_directories.insert(rel.clone()) {
                extra_directory_routes += 1;
                if extra_directory_routes > 512 {
                    return Err(std::io::Error::other("too many symlink directory routes"))
                        .path_ctx("probe", &path);
                }
            }
            if meta.file_type().is_symlink() {
                let written = route.as_deref().unwrap_or(&rel);
                let target = match std::fs::read_link(&path) {
                    Err(err) if optional && err.kind() == ErrorKind::PermissionDenied => continue,
                    result => result.path_ctx("read", &path)?,
                };
                let source = via.unwrap_or_else(|| written.to_path_buf());
                let lexical = if route.is_some() {
                    resolve_written_target(&context, written, &target, &mut stamps)
                } else {
                    resolve_in_context(&context, &rel, &mut stamps)
                };
                if let Some(lexical) = &lexical {
                    seeds.push(Probe {
                        rel: lexical.clone(),
                        via: Some(source.clone()),
                        referent: true,
                        route: Some(written.to_path_buf()),
                        optional,
                    });
                }
                // Match the hasher's intermediate-directory slot under the
                // written route. Include missing directories too: session
                // creation can make them newly hashable after this probe.
                if let Some(intermediate) = resolve_context_path(&context, &rel, &mut stamps, false)
                    && lexical.as_ref().is_none_or(|path| *path != intermediate)
                    && std::fs::symlink_metadata(context.join(&intermediate))
                        .map(|meta| meta.is_dir())
                        .unwrap_or(true)
                {
                    seeds.push(Probe {
                        rel: intermediate,
                        via: Some(source.clone()),
                        referent: true,
                        route: Some(written.to_path_buf()),
                        optional: true,
                    });
                }
                if route.is_some()
                    && let Some(physical) = resolve_in_context(&context, &rel, &mut stamps)
                {
                    seeds.push(Probe {
                        rel: physical,
                        via: Some(source),
                        referent: true,
                        route: None,
                        optional,
                    });
                }
            } else if meta.is_dir() {
                let entries = match std::fs::read_dir(&path) {
                    Err(err) if optional && err.kind() == ErrorKind::PermissionDenied => continue,
                    result => result.path_ctx("read", &path)?,
                };
                for entry in entries {
                    let entry = match entry {
                        Err(err) if optional && err.kind() == ErrorKind::PermissionDenied => {
                            continue;
                        }
                        result => result.path_ctx("read", &path)?,
                    };
                    let name = entry.file_name();
                    seeds.push(Probe {
                        rel: rel.join(&name),
                        via: via.clone(),
                        referent: false,
                        route: route.as_ref().map(|r| r.join(name)),
                        optional,
                    });
                }
            }
        }
        Ok(None)
    })
    .await
    .expect("session symlink probe panicked")
}

/// A referent at or above the session path includes its future writes. Below
/// a session directory, only session-owned entries can change: arbitrary
/// dangling children remain absent. Registry entries are file-shaped, so have
/// no writable descendants. Keep these names in sync with the CLI session store.
fn session_path_is_written(session: &Path, referent: &Path, directory: bool) -> bool {
    if session.starts_with(referent) {
        return true;
    }
    let Ok(child) = referent.strip_prefix(session) else {
        return false;
    };
    if !directory {
        return false;
    }
    if child == Path::new("session.json") || child == Path::new("outrig-enter") {
        return true;
    }
    let Ok(log_path) = child.strip_prefix("logs") else {
        return false;
    };
    // Log outputs are files, not directories. Their own paths can change,
    // but descendants remain absent both before and after the files exist.
    // Subagent ancestry directories (subagent-<name>, with no dot) still count.
    let mut parents = log_path.components();
    parents.next_back();
    !parents.any(|component| {
        let name = component.as_os_str().as_bytes();
        name == b"container.log"
            || name == b"network.jsonl"
            || name.ends_with(b".stderr")
            || (name.starts_with(b"subagent-") && name.ends_with(b".log"))
    })
}

/// Keep the ignore answer separate from whether the probe-time hasher tree
/// honors it. Removing temporary directories can change that tree selection;
/// a later post-cleanup check must never erase a veto observed by the probe.
#[derive(Default)]
struct SessionPathIgnore {
    ignored: bool,
    honors_ignore: bool,
}

/// Whether `dir` -- a path inside a build context, possibly not created yet
/// -- is excluded by a `.gitignore`, `core.excludesFile`, or
/// `.git/info/exclude` rule, in whichever repository actually owns it: the
/// build context's own, or a nested one under it, exactly as
/// [`hash_git_tree`]'s own boundary-crossing honors a nested repository's
/// rules over its own tree. `false` for a `dir` no repository at all owns,
/// which [`hash_non_git_context`] hashes whole with no ignore mechanism to
/// ask about.
///
/// `git check-ignore` needs `dir` to exist to answer a directory-only rule
/// (`/sessions/`) correctly -- asked about a path that is not there yet, it
/// cannot tell that path would have been a directory. Run the probe from
/// the containing hasher tree, including nested repositories, so relative
/// Git routing and rule lookup agree with hashing. `dir` (and any missing
/// parent) is created first, asked about by
/// [`check_ignore_at`], and removed back down to whatever already existed,
/// win or lose: this is a read of the context, not a write to it.
async fn directory_is_ignored(context: &Path, dir: &Path) -> Result<SessionPathIgnore> {
    let boundary = deepest_existing_ancestor(dir);
    // Holds the directories this creates for the rest of the function, and
    // removes them on the way out whichever way that happens -- including a
    // caller that races this against a signal and drops the future mid-`await`
    // in `check_ignore_at`, which runs no code of its own after that point for
    // an ordinary return to reach.
    let _guard = if boundary != dir {
        std::fs::create_dir_all(dir).path_ctx("create directory", dir)?;
        Some(CreatedDirGuard {
            dir: dir.to_path_buf(),
            boundary,
        })
    } else {
        None
    };
    check_ignore_at(context, dir, true, _guard.is_some()).await
}

// Only the parent needs to exist: creating the leaf as a directory would
// wrongly let a directory-only ignore rule hide the future registry symlink.
async fn registry_entry_is_ignored(context: &Path, entry: &Path) -> Result<SessionPathIgnore> {
    let Some(parent) = entry.parent() else {
        return Ok(SessionPathIgnore::default());
    };
    let boundary = deepest_existing_ancestor(parent);
    let _guard = if boundary != parent {
        std::fs::create_dir_all(parent).path_ctx("create directory", parent)?;
        Some(CreatedDirGuard {
            dir: parent.to_path_buf(),
            boundary,
        })
    } else {
        None
    };
    check_ignore_at(context, entry, false, false).await
}

/// `dir` itself, or the nearest ancestor already on disk. Always returns
/// something: the walk ends at a root component, which exists whenever `dir`
/// does, and `dir` is always absolute here -- it is `session_dir_logical`,
/// already anchored against the current directory by its caller.
fn deepest_existing_ancestor(dir: &Path) -> PathBuf {
    let mut cur = dir;
    loop {
        if cur.exists() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(parent) => cur = parent,
            None => return cur.to_path_buf(),
        }
    }
}

/// Undoes what [`directory_is_ignored`] created -- `dir` and each empty
/// parent above it, stopping the moment `boundary` (what was already there)
/// is reached -- whenever it drops, ordinary return or an `await` abandoned
/// mid-probe alike. Best-effort: a directory this cannot remove (another
/// process raced in under it, say) is left rather than failing or panicking
/// out of a `Drop`.
struct CreatedDirGuard {
    dir: PathBuf,
    boundary: PathBuf,
}

impl Drop for CreatedDirGuard {
    fn drop(&mut self) {
        let mut cur = self.dir.as_path();
        while cur != self.boundary {
            if std::fs::remove_dir(cur).is_err() {
                break;
            }
            match cur.parent() {
                Some(parent) => cur = parent,
                None => break,
            }
        }
    }
}

/// Query a literal tree-relative session path from the containing hasher
/// tree. Never ask about `.` from inside the candidate: a children-only
/// wildcard rule can match that spelling. Keep discovery, ignore sources,
/// and cached paths in the same effective worktree/index view as hashing,
/// including inherited relative Git routing variables and nested trees.
///
/// `--no-index` avoids tracked glob matches suppressing a literal answer.
/// Missing indexed rules are supplied through a disposable worktree with no
/// tracked-path gate. The four ambient pathspec modes are pinned off, and
/// `./` prevents leading-colon magic even after `--`.
///
/// A directory-shaped leaf must exist so directory-only rules can match;
/// future file/symlink leaves remain absent. `created_directory` records
/// whether the probe created the leaf, for index-safety checks.
async fn check_ignore_at(
    context: &Path,
    dir: &Path,
    directory: bool,
    created_directory: bool,
) -> Result<SessionPathIgnore> {
    let Some(views) = context_git_trees_at(context, dir).await? else {
        return Ok(SessionPathIgnore::default());
    };
    // An entered tree root is itself a visible build input, not an ignored
    // descendant. This also avoids querying "." under relative routing.
    if views.entered.iter().any(|tree| tree == dir) {
        return Ok(SessionPathIgnore::default());
    }
    // A parent listing can retain cached ancestors even when a deeper
    // tree uses a different effective Git worktree. Check every entered
    // view, not just the final one. Whole-tree probes are already vetoed;
    // keep their ignore match only to explain the refusal accurately.
    if views.honors_ignore {
        // Git's untracked listing treats real embedded repositories as
        // opaque, even if the outer cached entry used to be a regular file.
        // A root fabricated solely by GIT_WORK_TREE=. has no such marker:
        // its parent view can still enumerate future session outputs.
        let mut delegated = HashSet::new();
        for nested in views.entered.iter().skip(1) {
            let marker = process::try_capture(
                Cmd::new("git")
                    .arg("-C")
                    .arg(context)
                    .args(["rev-parse", "--resolve-git-dir"])
                    .arg(nested.join(".git")),
            )
            .await?;
            if marker.status.success() {
                delegated.insert(nested.clone());
            }
        }
        for cached_tree in &views.entered {
            if session_path_has_tracked_conflict(
                context,
                cached_tree,
                dir,
                directory,
                created_directory,
                &delegated,
                &views.entered,
            )
            .await?
            {
                return Ok(SessionPathIgnore::default());
            }
        }
    }
    for tree in &views.leaves {
        if !session_path_is_ignored_in_tree(context, tree, dir, directory).await? {
            return Ok(SessionPathIgnore::default());
        }
    }
    Ok(SessionPathIgnore {
        ignored: true,
        honors_ignore: views.honors_ignore,
    })
}

/// Ask each terminal route in its own effective worktree/index view.
async fn session_path_is_ignored_in_tree(
    context: &Path,
    tree: &Path,
    dir: &Path,
    directory: bool,
) -> Result<bool> {
    let relative = dir.strip_prefix(tree).expect("containing hasher tree");
    if let Some(mut sources) =
        missing_ignore_sources(tree, &[relative.as_os_str().as_bytes().to_vec()]).await?
    {
        // ls-files loads on-disk ancestor rules above a subdirectory
        // context, but not absent indexed ancestor ignore files. Do not
        // synthesize rules that its file listing never applies.
        let root = std::fs::canonicalize(&sources.root).path_ctx("resolve", &sources.root)?;
        sources
            .entries
            .retain(|(rel, ..)| root.join(rel).starts_with(context));
        if !sources.entries.is_empty() {
            let ignored =
                check_literal_path(tree, &sources, relative.as_os_str().as_bytes(), directory)
                    .await?;
            return Ok(ignored);
        }
    }
    let cmd = check_ignore_cmd(tree, relative);
    let output = process::try_capture(cmd).await?;
    match output.status.code() {
        // 0: matched, excluded. 1: no rule matched it. Anything else -- no
        // repository owns `dir` at all (no ignore mechanism, so nothing is
        // excluded), or a real git failure -- reads as "not excluded" too: a
        // failure to answer is not itself an answer of "yes", so the probe
        // falls through to the conflict this guards, the safe side for a
        // check that runs before a build rather than blocking one on a `git`
        // that cannot currently say.
        Some(0) => Ok(true),
        _ => Ok(false),
    }
}

/// Check the index separately from symlink-referent reachability. A missing
/// session directory with any tracked descendant joins the hashed directory
/// set when created, even if the tracked leaf stays deleted. Deleted tracked
/// ancestors below the configured context become whole-tree inputs when
/// recreated as directories. Cached entries at or above its root are never
/// visited by the context listing. An existing
/// directory can retain unrelated deleted entries, but tracked entries at or
/// beneath file-shaped outputs can change content or fail stat with ENOTDIR.
/// Session startup owns session.json, outrig-enter, and the entire logs tree;
/// keep these names in sync with the CLI session store.
/// The parent exists while check_ignore_at's caller holds its probe guard.
async fn session_path_has_tracked_conflict(
    context: &Path,
    tree: &Path,
    path: &Path,
    directory: bool,
    created_directory: bool,
    delegated: &HashSet<PathBuf>,
    checked: &[PathBuf],
) -> Result<bool> {
    // Keep both discovery and listing at the containing hasher tree so all
    // inherited Git routing variables select the same worktree and index.
    let root = process::run_capture(
        Cmd::new("git")
            .arg("-C")
            .arg(tree)
            .args(["rev-parse", "--show-toplevel"]),
    )
    .await?;
    let root = PathBuf::from(OsString::from_vec(
        root.stdout
            .strip_suffix(b"\n")
            .unwrap_or(&root.stdout)
            .to_vec(),
    ));
    let root = std::fs::canonicalize(&root).path_ctx("resolve", &root)?;
    let relative = path.strip_prefix(&root).map_err(|_| {
        OutrigError::Configuration(format!(
            "session path {} is outside its Git worktree {}",
            path.display(),
            root.display()
        ))
    })?;
    // Selecting the topmost component includes both deleted indexed
    // ancestors and the candidate subtree. Filter siblings out below.
    // --full-name makes every result relative to this repository, never an
    // enclosing repository that might also have tracked this nested tree.
    let mut pathspec = OsString::from(":(top,literal)");
    pathspec.push(
        relative
            .components()
            .next()
            .expect("nonempty session path")
            .as_os_str(),
    );
    let output = process::run_capture(
        Cmd::new("git")
            .env_hidden("GIT_LITERAL_PATHSPECS", "0")
            .env_hidden("GIT_GLOB_PATHSPECS", "0")
            .env_hidden("GIT_NOGLOB_PATHSPECS", "0")
            .env_hidden("GIT_ICASE_PATHSPECS", "0")
            .arg("-C")
            .arg(tree)
            .args(["ls-files", "--cached", "--stage", "--full-name", "-z", "--"])
            .arg(pathspec),
    )
    .await?;
    let owned = ["session.json", "outrig-enter", "logs"].map(|name| relative.join(name));
    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter(|rel| !rel.is_empty())
        .any(|row| {
            let Some(tab) = row.iter().position(|byte| *byte == b'\t') else {
                return false;
            };
            let tracked = Path::new(OsStr::from_bytes(&row[tab + 1..]));
            // A tracked ancestor is walked whole after it becomes a
            // directory, exposing even otherwise ignored session writes,
            // but only when the configured context's listing can visit it.
            let tracked_path = root.join(tracked);
            (relative.starts_with(tracked)
                && tracked_path != context
                && tracked_path.starts_with(context)
                // Gitlinks and real embedded repositories delegate. A
                // synthetic worktree root alone does not hide the parent's
                // untracked inputs.
                && !(row.starts_with(b"160000 ")
                    && tracked != relative
                    && checked.contains(&tracked_path))
                && !delegated.contains(&tracked_path))
                || (tracked.starts_with(relative)
                    && (!directory
                        || created_directory
                        || owned.iter().any(|output| tracked.starts_with(output))))
        }))
}

/// The literal-path command used by [`check_ignore_at`], split out so its
/// argv and pathspec-mode overrides can be checked independently of Git.
fn check_ignore_cmd(tree: &Path, relative: &Path) -> Cmd {
    let mut literal_name = OsString::from("./");
    literal_name.push(relative.as_os_str());
    Cmd::new("git")
        .env_hidden("GIT_LITERAL_PATHSPECS", "0")
        .env_hidden("GIT_GLOB_PATHSPECS", "0")
        .env_hidden("GIT_NOGLOB_PATHSPECS", "0")
        .env_hidden("GIT_ICASE_PATHSPECS", "0")
        .arg("-C")
        .arg(tree)
        .args(["check-ignore", "--quiet", "--no-index", "--"])
        .arg(literal_name)
}

/// Returns `true` iff `tag` already exists in buildah's local image store.
/// `buildah images --quiet <tag>` prints the image id on a hit, and exits 125
/// with `image not known` on a miss; any failure reads as a miss, and so does
/// a success that printed no id.
pub async fn probe_cached(tag: &ImageTag) -> Result<bool> {
    let probe = process::try_capture(
        Cmd::new("buildah")
            .args(["images", "--quiet"])
            .arg(tag.as_str()),
    )
    .await?;
    Ok(probe.status.success() && !probe.stdout.iter().all(u8::is_ascii_whitespace))
}

/// Logged sibling of [`probe_cached`]. Used by session startup so verbose
/// mode records the cache probe alongside build/start lifecycle commands.
async fn probe_cached_logged(tag: &ImageTag, transcript: Option<&Transcript>) -> Result<bool> {
    let probe = process::try_capture_logged(
        Cmd::new("buildah")
            .args(["images", "--quiet"])
            .arg(tag.as_str()),
        "buildah",
        transcript,
    )
    .await?;
    Ok(probe.status.success() && !probe.stdout.iter().all(u8::is_ascii_whitespace))
}

/// Returns `true` iff `tag` (an image ref) already exists in podman's local
/// image store. Uses `podman image exists <ref>`.
pub async fn probe_pulled(tag: &ImageTag) -> Result<bool> {
    let probe = process::try_capture(
        Cmd::new("podman")
            .args(["image", "exists"])
            .arg(tag.as_str()),
    )
    .await?;
    Ok(probe.status.success())
}

/// Check the shared local image store without turning engine failures into
/// cache misses. Podman's `image exists` exits 0 for a hit, 1 for absence,
/// and 125 for operational errors. Unexpected exits and signals are errors too.
/// Unlike the lenient build-decision probes, this is suitable for diagnostics.
pub async fn probe_local_image(tag: &ImageTag) -> Result<bool> {
    let cmd = Cmd::new("podman")
        .args(["image", "exists"])
        .arg(tag.as_str());
    match process::run_capture(cmd).await {
        Ok(_) => Ok(true),
        Err(OutrigError::Process {
            exit_code: Some(1), ..
        }) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Logged sibling of [`probe_pulled`].
async fn probe_pulled_logged(tag: &ImageTag, transcript: Option<&Transcript>) -> Result<bool> {
    let probe = process::try_capture_logged(
        Cmd::new("podman")
            .args(["image", "exists"])
            .arg(tag.as_str()),
        "podman",
        transcript,
    )
    .await?;
    Ok(probe.status.success())
}

/// Ensure `tag` exists in Podman's local image store without pulling it.
///
/// This is used for raw image references: once a value failed to match an
/// `[images.<name>]` config block, OutRig should behave like `podman run` with
/// `--pull=never` and accept only already-local images. A miss does not say
/// who asked for the ref; [`ensure_local_image_requested_by`] does.
pub async fn ensure_local_image(
    tag: &ImageTag,
    transcript: Option<&Transcript>,
) -> Result<ImageBuildOutcome> {
    ensure_local_image_with_requester(None, tag, transcript).await
}

/// [`ensure_local_image`] whose miss names `requester` -- where the ref was
/// written, such as `--image` or `[sidecars.tools]` -- so the error points at
/// the setting to look at rather than at one the user may never have used.
pub async fn ensure_local_image_requested_by(
    requester: &str,
    tag: &ImageTag,
    transcript: Option<&Transcript>,
) -> Result<ImageBuildOutcome> {
    ensure_local_image_with_requester(Some(requester), tag, transcript).await
}

async fn ensure_local_image_with_requester(
    requester: Option<&str>,
    tag: &ImageTag,
    transcript: Option<&Transcript>,
) -> Result<ImageBuildOutcome> {
    if probe_pulled_logged(tag, transcript).await? {
        tracing::info!(target: "outrig::image", cache_hit = true, "ensured local image {tag}");
        return Ok(ImageBuildOutcome {
            tag: tag.clone(),
            cache_hit: true,
        });
    }
    Err(OutrigError::Configuration(local_image_missing(
        requester, tag,
    )))
}

/// The miss message: what was asked for and by whom, why it was refused, and
/// the command that fixes it. A raw ref is never pulled (see
/// [`ensure_local_image`]), so the fix is the user's to run -- and is meant to
/// be pasted, so the ref is rendered as the one literal argument it is rather
/// than interpolated: a config accepts any nonblank ref, `$(...)` included.
fn local_image_missing(requester: Option<&str>, tag: &ImageTag) -> String {
    let image = tag.as_str();
    let from = requester
        .map(|requester| format!(" (from {requester})"))
        .unwrap_or_default();
    let pull = Cmd::new("podman").arg("pull").arg(image).render();
    format!(
        "image {image:?}{from} is not an [images.<name>] and is not in podman's local image \
         store; outrig does not pull a raw image ref, so run `{pull}` (or build and tag it) \
         first"
    )
}

/// Pull an image by ref via `podman pull`. Stderr is streamed to
/// `tracing::info!` with the `[podman]` prefix.
pub async fn pull_image(tag: &ImageTag) -> Result<()> {
    process::run_streamed_checked(
        Cmd::new("podman").arg("pull").arg(tag.as_str()),
        "podman",
        process::Termination::Kill,
    )
    .await
}

/// Logged sibling of [`pull_image`] for session startup.
async fn pull_image_logged(
    tag: &ImageTag,
    transcript: Option<&Transcript>,
    output: BuildOutput,
) -> Result<()> {
    run_shown_or_captured(
        Cmd::new("podman").arg("pull").arg(tag.as_str()),
        "podman",
        transcript,
        process::Termination::Kill,
        output,
    )
    .await
}

/// The one dispatch on [`BuildOutput`], so the two commands it governs
/// cannot disagree about what each variant means.
async fn run_shown_or_captured(
    cmd: Cmd,
    prefix: &'static str,
    transcript: Option<&Transcript>,
    termination: process::Termination,
    output: BuildOutput,
) -> Result<()> {
    match output {
        BuildOutput::Captured => {
            process::run_capture_logged_terminating(cmd, prefix, transcript, termination, false)
                .await?;
        }
        BuildOutput::Stderr => {
            process::run_capture_shown(cmd, prefix, transcript, termination).await?;
        }
    }
    Ok(())
}

/// Run `buildah build` for `cfg`, tagging the result `tag`, with build-arg
/// resolution errors framed against the selected image-config.
///
/// `tag` is the one [`compute_tag_for`] gave for the same `image`, `cfg` and
/// `repo_root`. A build whose Dockerfile or context no longer hashes to it when
/// buildah finishes is discarded and nothing is tagged; see
/// [`OutrigError::BuildContextChanged`].
pub async fn build_image_for(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    tag: &ImageTag,
    no_cache: bool,
) -> Result<()> {
    let build_args = resolve_build_args(image, cfg)?;
    build_image_with_build_args(image, cfg, repo_root, tag, no_cache, &build_args).await
}

/// Run `build` against a temporary tag, and own that tag whatever happens to
/// it.
///
/// The envelope every build path shares, held in one place because its
/// ordering is the load-bearing part: the guard is armed before the tag can
/// exist, so the store never holds it unowned, and released strictly *after*
/// the awaited cleanup -- and only if that worked, per [`discharge_in_order`] --
/// because a cancellation landing inside that cleanup is the case the guard is
/// for. Three call sites got that right independently; one is easier to keep
/// right.
///
/// `build` is handed the [`Owing`] the tag's removal is held in, and registers in it any
/// working container it creates: buildah will not remove an image a working container was made
/// from, so that container's removal has to come first. Registering it there -- before the
/// command that creates it -- rather than in a guard of the build's own is what lets a
/// *dropped* build future detach the two as one ordered chain; two guards dropping separately
/// run side by side, and the tag's removal can spend its whole retry budget against a
/// container whose own is still in flight. On the paths that do reach the end, the removals
/// are retried here, awaited and in order, so they finish before this returns -- a CLI that
/// exits on the build's error would take a background reaper, and the `rmi` queued behind the
/// `rm`, with it. Only what the retries cannot clear is detached.
async fn into_temp_tag<F>(tag: &ImageTag, transcript: Option<&Transcript>, build: F) -> Result<()>
where
    F: AsyncFnOnce(&ImageTag, &mut Owing) -> Result<()>,
{
    let temp_tag = temporary_build_tag(tag);
    let mut owing = Owing::new(temp_tag_guard(&temp_tag));
    let result = build(&temp_tag, &mut owing).await;
    discharge_in_order(owing, transcript).await;
    result
}

async fn build_image_with_build_args(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    tag: &ImageTag,
    no_cache: bool,
    build_args: &BTreeMap<String, ResolvedEnvValue>,
) -> Result<()> {
    let before = key_before_build(image, cfg, repo_root, build_args, tag).await?;
    into_temp_tag(tag, None, async |temp_tag, owing| {
        process::run_streamed_checked(
            build_image_cmd(cfg, repo_root, temp_tag, no_cache, build_args),
            "buildah",
            build_termination(),
        )
        .await?;
        ensure_key_still_holds(image, cfg, repo_root, build_args, tag, &before).await?;
        stamp_repo_image_labels(image, temp_tag, tag, cfg, no_cache, None, owing).await
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn build_image_logged_with_build_args(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    tag: &ImageTag,
    no_cache: bool,
    transcript: Option<&Transcript>,
    build_args: &BTreeMap<String, ResolvedEnvValue>,
    output: BuildOutput,
) -> Result<()> {
    let before = key_before_build(image, cfg, repo_root, build_args, tag).await?;
    into_temp_tag(tag, transcript, async |temp_tag, owing| {
        run_shown_or_captured(
            build_image_cmd(cfg, repo_root, temp_tag, no_cache, build_args),
            "buildah",
            transcript,
            build_termination(),
            output,
        )
        .await?;
        ensure_key_still_holds(image, cfg, repo_root, build_args, tag, &before).await?;
        stamp_repo_image_labels(image, temp_tag, tag, cfg, no_cache, transcript, owing).await
    })
    .await
}

/// Probe the build tag (`outrig-cache:<key>` for this nameless variant); on
/// miss (or when `no_cache` is set), run `buildah build`. Stderr from buildah
/// is streamed to `tracing::info!` with the `[buildah]` prefix.
pub async fn ensure_image(
    cfg: &ImageConfig,
    repo_root: &Path,
    no_cache: bool,
) -> Result<ImageBuildOutcome> {
    ensure_image_for(UNNAMED_IMAGE, cfg, repo_root, no_cache).await
}

/// Implementation of [`ensure_image`] with build-arg resolution errors framed
/// against the selected image-config.
///
/// A cache miss's pull or build is captured rather than streamed to this
/// process's own stdout/stderr ([`BuildOutput::Captured`], no transcript):
/// this is the one path [`crate::Outrig::launch`] reaches with
/// [`crate::LaunchSource::Build`], and an embedder may be serving its own
/// protocol over the inherited stdout -- `buildah`'s `STEP 1/3 ...` or an
/// image id landing on it would corrupt that stream. `outrig build`, which
/// owns the terminal, goes through [`pull_image`] / [`build_image_for`]
/// instead and keeps the live stream.
async fn ensure_image_for(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    no_cache: bool,
) -> Result<ImageBuildOutcome> {
    match cfg.source() {
        ImageSourceRef::Image { image_name } => {
            let tag = ImageTag::new(image_name);
            if !no_cache && probe_pulled(&tag).await? {
                tracing::info!(target: "outrig::image", cache_hit = true, "ensured image {tag}");
                return Ok(ImageBuildOutcome {
                    tag,
                    cache_hit: true,
                });
            }
            pull_image_logged(&tag, None, BuildOutput::Captured).await?;
            tracing::info!(target: "outrig::image", cache_hit = false, "ensured image {tag}");
            Ok(ImageBuildOutcome {
                tag,
                cache_hit: false,
            })
        }
        ImageSourceRef::Build { .. } => {
            let build_args = resolve_build_args(image, cfg)?;
            let tag =
                compute_tag_with_build_args(tag_repo(image), cfg, repo_root, &build_args).await?;
            if !no_cache && probe_cached(&tag).await? {
                tracing::info!(target: "outrig::image", cache_hit = true, "ensured image {tag}");
                return Ok(ImageBuildOutcome {
                    tag,
                    cache_hit: true,
                });
            }
            build_image_logged_with_build_args(
                image,
                cfg,
                repo_root,
                &tag,
                no_cache,
                None,
                &build_args,
                BuildOutput::Captured,
            )
            .await?;
            tracing::info!(target: "outrig::image", cache_hit = false, "ensured image {tag}");
            Ok(ImageBuildOutcome {
                tag,
                cache_hit: false,
            })
        }
    }
}

/// Ensure an already-computed tag exists, with build-arg resolution errors
/// framed against the selected image-config. This lets session startup
/// write a complete `session.json` and open `logs/container.log` before the
/// buildah probe/build begins, without hashing the Dockerfile/context twice.
///
/// `tag` must be the one [`compute_tag_for`] gave for the same `image`, `cfg`
/// and `repo_root`. A build whose Dockerfile or context changed while it ran
/// is discarded rather than tagged, and fails with
/// [`OutrigError::BuildContextChanged`].
///
/// A cache miss's build or pull is captured; see
/// [`ensure_tagged_image_for_with_output`] to show it as it runs.
pub async fn ensure_tagged_image_for(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    tag: &ImageTag,
    no_cache: bool,
    transcript: Option<&Transcript>,
) -> Result<ImageBuildOutcome> {
    ensure_tagged_image_for_with_output(
        image,
        cfg,
        repo_root,
        tag,
        no_cache,
        transcript,
        BuildOutput::Captured,
    )
    .await
}

/// [`ensure_tagged_image_for`] with a say in where a cache miss's `buildah
/// build` or `podman pull` writes its output while it runs.
///
/// Only that one command honors `output`. The cache probe, the label commit
/// that follows a build, and the `$ <cmd>` echo of each command are recorded
/// by `transcript` alone, so what [`BuildOutput::Stderr`] adds to a plain
/// session is the build itself and nothing a `--verbose` transcript would
/// not also carry.
pub async fn ensure_tagged_image_for_with_output(
    image: &str,
    cfg: &ImageConfig,
    repo_root: &Path,
    tag: &ImageTag,
    no_cache: bool,
    transcript: Option<&Transcript>,
    output: BuildOutput,
) -> Result<ImageBuildOutcome> {
    match cfg.source() {
        ImageSourceRef::Image { .. } => {
            if !no_cache && probe_pulled_logged(tag, transcript).await? {
                tracing::info!(target: "outrig::image", cache_hit = true, "ensured image {tag}");
                return Ok(ImageBuildOutcome {
                    tag: tag.clone(),
                    cache_hit: true,
                });
            }
            pull_image_logged(tag, transcript, output).await?;
            tracing::info!(target: "outrig::image", cache_hit = false, "ensured image {tag}");
            Ok(ImageBuildOutcome {
                tag: tag.clone(),
                cache_hit: false,
            })
        }
        ImageSourceRef::Build { .. } => {
            let build_args = resolve_build_args(image, cfg)?;
            if !no_cache && probe_cached_logged(tag, transcript).await? {
                tracing::info!(target: "outrig::image", cache_hit = true, "ensured image {tag}");
                return Ok(ImageBuildOutcome {
                    tag: tag.clone(),
                    cache_hit: true,
                });
            }
            build_image_logged_with_build_args(
                image,
                cfg,
                repo_root,
                tag,
                no_cache,
                transcript,
                &build_args,
                output,
            )
            .await?;
            tracing::info!(target: "outrig::image", cache_hit = false, "ensured image {tag}");
            Ok(ImageBuildOutcome {
                tag: tag.clone(),
                cache_hit: false,
            })
        }
    }
}

/// Build a standalone image project with buildah, tagging the result `tag` and
/// stamping `labels` (the project's config, serialized to OCI labels) into the
/// image metadata. `dockerfile` and `context` resolve against `project_dir` by
/// the rule every config path follows, so a leading `~` is the home directory.
/// Stderr from buildah is streamed to `tracing::info!` with the `[buildah]`
/// prefix.
///
/// Unlike [`ensure_image`], there is no content-addressed cache probe: a
/// standalone build tags a stable caller-named ref (e.g. `rust-dev`), not a
/// `<name>:<key>` content-hash tag. `no_cache` therefore only forwards
/// `--no-cache` to buildah.
///
/// The build runs into a temporary tag and is renamed on success, the shape
/// the cached paths already use. `tag` is the caller's requested output: it
/// may exist already, and it may belong to something else, so a cancelled
/// build must not be able to remove it. Only the intermediate image is this
/// build's to clean up, and only that is guarded.
pub async fn build_standalone(
    project_dir: &Path,
    dockerfile: &Path,
    context: &Path,
    tag: &ImageTag,
    no_cache: bool,
    labels: &BTreeMap<String, String>,
) -> Result<()> {
    let dockerfile = resolve_against(project_dir, dockerfile);
    let context = resolve_against(project_dir, context);
    // The cleanup `into_temp_tag` runs below is an *untag* on the success
    // path: `tag_image` has by then given the image a second name, so
    // removing the temporary one leaves the image under the caller's. On the
    // path where the build never reached the tag, it is a real delete --
    // which is what the guard is for.
    into_temp_tag(tag, None, async |temp_tag, _owing| {
        // `--label` stays on the build. The cached path commits its labels
        // afterwards because it has to merge the Dockerfile's own against the
        // config's; a standalone project has its whole label set up front.
        process::run_streamed_checked(
            buildah_build_cmd(
                &dockerfile,
                &context,
                temp_tag,
                no_cache,
                &BTreeMap::new(),
                labels,
            ),
            "buildah",
            build_termination(),
        )
        .await?;
        tag_image(temp_tag, tag).await
    })
    .await
}

/// Read the OCI labels off a local image `tag` via `podman image inspect`. This
/// reads image metadata only -- no container runs, and for a local image
/// nothing is pulled. Returns the label map; an image with no labels (podman
/// prints `null`) yields an empty map. A missing tag fails the inspect and
/// surfaces as a process error.
///
/// `transcript`, when present, tees the podman command line and output into the
/// session transcript, matching every other in-session podman call.
pub async fn read_image_labels(
    tag: &ImageTag,
    transcript: Option<&Transcript>,
) -> Result<BTreeMap<String, String>> {
    read_labels_of(tag.as_str(), transcript).await
}

/// [`read_image_labels`], addressed by the engine's image id instead of a tag.
///
/// A tag is a pointer and a pull moves it, so a label read that a running
/// container's behavior depends on goes through the id of the image that
/// container was started from -- see [`crate::container::Container::image_id`].
pub(crate) async fn read_image_labels_by_id(
    id: &ImageId,
    transcript: Option<&Transcript>,
) -> Result<BTreeMap<String, String>> {
    read_labels_of(id.as_str(), transcript).await
}

/// `podman image inspect <image>` for its labels, where `image` is whatever
/// the caller addresses the image by.
async fn read_labels_of(
    image: &str,
    transcript: Option<&Transcript>,
) -> Result<BTreeMap<String, String>> {
    let cmd = Cmd::new("podman")
        .arg("image")
        .arg("inspect")
        .arg(image)
        .arg("--format")
        .arg("{{json .Config.Labels}}");
    let output = process::run_capture_logged(cmd, "podman", transcript).await?;
    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(trimmed).map_err(|source| {
        OutrigError::Configuration(format!(
            "podman image inspect {image}: invalid labels JSON: {source}"
        ))
    })
}

/// Read an idle launch's entrypoint policy and immutable image id in one
/// inspect. Run/create must use this id: resolving the tag again could select
/// a replacement image whose setup entrypoint the helper would bypass.
pub(crate) async fn read_idle_image(
    tag: &ImageTag,
    transcript: Option<&Transcript>,
) -> Result<(ImageId, Vec<String>)> {
    let cmd = Cmd::new("podman")
        .args(["image", "inspect"])
        .arg(tag.as_str())
        .args([
            "--format",
            r#"{"Id":{{json .ID}},"Entrypoint":{{json .Config.Entrypoint}}}"#,
        ]);
    let output = process::run_capture_logged(cmd, "podman", transcript).await?;
    parse_idle_image(tag, &String::from_utf8_lossy(&output.stdout))
}

fn parse_idle_image(tag: &ImageTag, text: &str) -> Result<(ImageId, Vec<String>)> {
    #[derive(serde::Deserialize)]
    struct Inspect {
        #[serde(rename = "Id")]
        id: String,
        #[serde(rename = "Entrypoint")]
        entrypoint: Option<Vec<String>>,
    }
    let inspected: Inspect = serde_json::from_str(text.trim()).map_err(|source| {
        OutrigError::Configuration(format!(
            "podman image inspect {tag}: invalid idle image JSON: {source}"
        ))
    })?;
    let id = image_id(&inspected.id).ok_or_else(|| {
        OutrigError::Configuration(format!(
            "podman image inspect {tag}: no immutable image id in {:?}",
            inspected.id
        ))
    })?;
    Ok((id, inspected.entrypoint.unwrap_or_default()))
}

/// Read a local image's ENTRYPOINT and CMD (OCI `Config.Entrypoint` /
/// `Config.Cmd`) via `podman image inspect`. Either is empty when the image
/// leaves it unset (podman renders the field as `null`). Used to reconstruct
/// the payload command for a `view = "primary"` sidecar, whose real ENTRYPOINT
/// is replaced by the `outrig-enter` launcher. Warns if the same inspection's
/// `Architecture` differs from the embedded launcher; it does not reject an
/// image that the engine may run under emulation.
pub async fn read_image_entrypoint_cmd(
    tag: &ImageTag,
    transcript: Option<&Transcript>,
) -> Result<(Vec<String>, Vec<String>)> {
    let metadata = read_launch_metadata(tag.as_str(), transcript).await?;
    warn_image_architecture(tag.as_str(), &metadata, "outrig-enter");
    Ok((
        metadata.config.entrypoint.unwrap_or_default(),
        metadata.config.cmd.unwrap_or_default(),
    ))
}

/// Only the fields needed to launch a primary-view payload or diagnose the
/// embedded Python's architecture. Keep architecture beside Config so the
/// sidecar's existing inspect is also its pre-create architecture check.
#[derive(serde::Deserialize)]
struct LaunchMetadata {
    #[serde(rename = "Architecture", default)]
    architecture: Option<String>,
    #[serde(rename = "Config")]
    config: LaunchConfig,
}

#[derive(serde::Deserialize)]
struct LaunchConfig {
    #[serde(rename = "Entrypoint", default)]
    entrypoint: Option<Vec<String>>,
    #[serde(rename = "Cmd", default)]
    cmd: Option<Vec<String>>,
}

async fn read_launch_metadata(
    image: &str,
    transcript: Option<&Transcript>,
) -> Result<LaunchMetadata> {
    // Project in podman, before run_capture_logged sees the output. A full
    // inspect includes History.created_by, which can hold resolved build
    // arguments that were never printed or persisted in Config.Env. Ignoring
    // those fields during deserialization is too late for the transcript.
    let cmd = Cmd::new("podman")
        .arg("image")
        .arg("inspect")
        .arg(image)
        .arg("--format")
        .arg(r#"{"Architecture":{{json .Architecture}},"Config":{{json .Config}}}"#);
    let output = process::run_capture_logged(cmd, "podman", transcript).await?;
    parse_launch_metadata(image, &String::from_utf8_lossy(&output.stdout))
}

fn parse_launch_metadata(image: &str, text: &str) -> Result<LaunchMetadata> {
    serde_json::from_str(text.trim()).map_err(|source| {
        OutrigError::Configuration(format!(
            "podman image inspect {image}: invalid launch metadata JSON: {source}"
        ))
    })
}

fn warn_image_architecture(image: &str, metadata: &LaunchMetadata, payload: &str) {
    use crate::container::enter::arch;

    if let Some(architecture) = metadata.architecture.as_deref()
        && arch::mismatches_target(architecture)
    {
        tracing::warn!(target: "outrig::image",
            "image {image} architecture {architecture} differs from embedded {payload} \
             architecture {}; continuing without changing the image platform",
            arch::TARGET_ARCH,
        );
    }
}

/// The primary may have been pulled by `podman run`, and its tag may move.
/// Inspect the image it actually started from, before any embedded Python runs.
pub(crate) async fn warn_python_image_architecture(id: &ImageId) -> Result<()> {
    let metadata = read_launch_metadata(id.as_str(), None).await?;
    warn_image_architecture(id.as_str(), &metadata, "Python");
    Ok(())
}

/// Read a local image's declared environment (OCI `Config.Env`) via `podman
/// image inspect`, as a `KEY` -> `value` map. This reads image metadata only --
/// no container runs, and for a local image nothing is pulled. An image that
/// declares no environment yields an empty map. A missing tag fails the inspect
/// and surfaces as a process error.
///
/// `transcript`, when present, tees the podman command line and output into the
/// session transcript, matching every other in-session podman call.
pub async fn read_image_env(
    tag: &ImageTag,
    transcript: Option<&Transcript>,
) -> Result<BTreeMap<String, String>> {
    let cmd = Cmd::new("podman")
        .arg("image")
        .arg("inspect")
        .arg(tag.as_str())
        .arg("--format")
        .arg("{{json .Config.Env}}");
    let output = process::run_capture_logged(cmd, "podman", transcript).await?;
    parse_env_json(tag, &String::from_utf8_lossy(&output.stdout))
}

/// Split podman's `Config.Env` array into a map.
///
/// An entry without `=` is skipped rather than guessed at -- it names neither a
/// key nor a value. The split is on the *first* `=`, so a value that contains
/// one survives (`FOO=a=b` is `FOO` -> `a=b`), and a repeated key takes the
/// last entry, which is the order a runtime applies the list in anyway.
fn parse_env_json(tag: &ImageTag, text: &str) -> Result<BTreeMap<String, String>> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(BTreeMap::new());
    }
    let entries: Vec<String> = serde_json::from_str(trimmed).map_err(|source| {
        OutrigError::Configuration(format!(
            "podman image inspect {tag}: invalid env JSON: {source}"
        ))
    })?;
    Ok(entries
        .iter()
        .filter_map(|entry| entry.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect())
}

/// Read OCI labels from a registry ref via `skopeo inspect` without pulling
/// image layers. Plain image refs are inspected as `docker://<ref>`, and an
/// already-prefixed `docker://...` ref is accepted. Other explicit skopeo
/// transports are rejected so `outrig image inspect --remote` stays a registry
/// read rather than a generic skopeo wrapper.
pub async fn read_remote_image_labels(image_ref: &str) -> Result<BTreeMap<String, String>> {
    read_remote_image_labels_with_program("skopeo", image_ref).await
}

async fn read_remote_image_labels_with_program(
    program: &'static str,
    image_ref: &str,
) -> Result<BTreeMap<String, String>> {
    let remote_ref = docker_transport_ref(image_ref)?;
    let output = match process::run_capture(
        Cmd::new(program)
            .arg("inspect")
            .arg("--no-tags")
            .arg(&remote_ref),
    )
    .await
    {
        Ok(output) => output,
        Err(OutrigError::Spawn { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Err(OutrigError::Configuration(
                "`outrig image inspect --remote` requires `skopeo` on PATH".to_string(),
            ));
        }
        Err(err) => return Err(err),
    };
    labels_from_skopeo_inspect(&remote_ref, &output.stdout)
}

fn docker_transport_ref(image_ref: &str) -> Result<String> {
    let image_ref = image_ref.trim();
    if image_ref.is_empty() {
        return Err(OutrigError::Configuration(
            "remote image ref must not be empty".to_string(),
        ));
    }
    if image_ref == DOCKER_TRANSPORT_PREFIX {
        return Err(OutrigError::Configuration(
            "remote image ref must include a repository after docker://".to_string(),
        ));
    }
    if image_ref.starts_with(DOCKER_TRANSPORT_PREFIX) {
        return Ok(image_ref.to_string());
    }
    if image_ref.contains("://") || has_unsupported_remote_transport(image_ref) {
        return Err(OutrigError::Configuration(format!(
            "unsupported remote image ref {image_ref:?}; use a registry ref or docker://<ref>"
        )));
    }
    Ok(format!("{DOCKER_TRANSPORT_PREFIX}{image_ref}"))
}

fn has_unsupported_remote_transport(image_ref: &str) -> bool {
    UNSUPPORTED_REMOTE_TRANSPORTS
        .iter()
        .filter_map(|transport| image_ref.strip_prefix(transport))
        .any(|rest| rest.starts_with('/') || rest.starts_with('.') || rest.contains(':'))
}

fn labels_from_skopeo_inspect(remote_ref: &str, stdout: &[u8]) -> Result<BTreeMap<String, String>> {
    let parsed: SkopeoInspect = serde_json::from_slice(stdout).map_err(|source| {
        OutrigError::Configuration(format!(
            "skopeo inspect {remote_ref}: invalid inspect JSON: {source}"
        ))
    })?;
    Ok(parsed.labels.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct SkopeoInspect {
    #[serde(rename = "Labels")]
    labels: Option<BTreeMap<String, String>>,
}

/// Arm the removal of a build's temporary tag.
///
/// The [`discharge_in_order`] after each build is what runs on every path that reaches
/// it; this covers the paths on which that does not remove the tag. A dropped
/// future never gets there, since the cleanup is a statement after an
/// `.await`, and buildah can refuse a removal it does reach. The tag is named
/// before `buildah build` runs, so arming it first leaves no instant at which
/// the store could hold it unowned.
fn temp_tag_guard(temp_tag: &ImageTag) -> CleanupGuard {
    // The tag carries this build's pid and nonce, so it names nothing another
    // build could create -- a retry is safe.
    CleanupGuard::arm(
        Cmd::new("buildah")
            .arg("rmi")
            .arg(temp_tag.as_str())
            // A build cancelled before it creates the tag removes nothing,
            // and that is not a cleanup that failed.
            .absent_is_done("image not known"),
        Reissue::Safe,
    )
}

fn temporary_build_tag(final_tag: &ImageTag) -> ImageTag {
    let raw = final_tag.as_str();
    // Only a `:` after the last `/` introduces a tag. The cached path always
    // hands this a `<repo>:<key>`, but `build_standalone` hands it whatever
    // ref the project asked for -- and `localhost:5000/team/img` split on the
    // last colon yields a "tag" of `5000/team/img`, which no engine accepts.
    // A ref with no tag at all keeps its repository rather than falling back
    // to `outrig-cache`, so the temporary image reads as the caller's.
    let (repo, key) = match raw.rsplit_once(':') {
        Some((repo, key)) if !key.contains('/') => (repo, key),
        _ => (raw, "image"),
    };
    let repo = if repo.is_empty() { TAG_PREFIX } else { repo };
    // The caller's key is carried only so the temporary image is
    // recognizable, so it is bounded rather than trusted: an OCI tag may be
    // 128 characters, and the cached path's 16-hex key always fits while a
    // standalone project's ref is whatever it wants to be. Adding a nonce to
    // a valid 128-character tag would push the *build* over the limit and
    // fail it outright -- a build that used to succeed.
    let key = truncate_chars(key, TEMP_TAG_KEY_LIMIT);
    ImageTag::new(format!(
        "{repo}:outrig-tmp-{}-{:032x}-{key}",
        std::process::id(),
        temp_nonce()
    ))
}

/// How much of the caller's tag a temporary tag echoes back.
///
/// The rest of the name is bounded by construction: `outrig-tmp-` plus a pid,
/// a 32-hex nonce and two separators is at most 55 characters, so this keeps
/// the whole tag inside the 128 an engine accepts.
const TEMP_TAG_KEY_LIMIT: usize = 32;

/// The first `limit` characters of `text`, split on a character boundary so a
/// multi-byte ref cannot be cut in half.
fn truncate_chars(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// Give a built image the name its caller asked for.
///
/// `buildah tag` adds a name to an image that already exists; no layer is
/// copied and the image id is unchanged. Removing the temporary name
/// afterwards is therefore an untag, not a delete -- which is exactly what
/// makes the build's [`CleanupGuard`] safe to leave armed across it.
async fn tag_image(source: &ImageTag, target: &ImageTag) -> Result<()> {
    run_buildah_capture(
        Cmd::new("buildah")
            .arg("tag")
            .arg(source.as_str())
            .arg(target.as_str()),
        // `build_standalone` is the only caller and has no transcript to
        // thread: `outrig image build` streams buildah's output rather than
        // capturing it into a session log.
        None,
    )
    .await
}

fn temporary_builder_name() -> String {
    format!("outrig-label-{}-{}", std::process::id(), temp_nonce())
}

/// A value no other build can share.
///
/// Random rather than a timestamp. `SystemTime::now()` is not distinct per
/// call -- two builds reaching it inside one clock tick get the same reading,
/// and NTP can step it backwards -- and `std::process::id()` does not separate
/// them either, since concurrent builds in one process share a pid. These
/// names are what a *detached* cleanup selects by, sometimes seconds after the
/// build that owned them ended, and a shared one would have each build
/// removing the other's temporary tag or working container. That is also what
/// lets them be `Reissue::Safe`: a selector nothing else can become is one a
/// retry cannot misdirect. Same 128 bits, and the same reasoning, as
/// `container::attempt_token`.
fn temp_nonce() -> u128 {
    use rand::Rng;

    let mut buf = [0_u8; 16];
    rand::rng().fill_bytes(&mut buf);
    u128::from_be_bytes(buf)
}

/// Merge `source_tag`'s own `org.outrig.mcp` label with `config_mcp` and commit
/// the result as `final_tag`.
///
/// `image` is the image-config's name, and it -- not `source_tag` -- is what a
/// label that will not decode is reported against. `source_tag` is this
/// build's temporary tag, which [`into_temp_tag`] removes before the caller
/// sees the error.
async fn stamp_repo_image_labels(
    image: &str,
    source_tag: &ImageTag,
    final_tag: &ImageTag,
    cfg: &ImageConfig,
    no_cache: bool,
    transcript: Option<&Transcript>,
    owing: &mut Owing,
) -> Result<()> {
    let inherited = read_image_labels(source_tag, transcript).await?;
    let mut labels = cfg.project_labels.clone();
    labels.extend(merged_mcp_config_to_labels(image, &inherited, cfg.mcp())?);
    commit_image_with_labels(source_tag, final_tag, &labels, no_cache, transcript, owing).await
}

async fn commit_image_with_labels(
    source_tag: &ImageTag,
    final_tag: &ImageTag,
    labels: &BTreeMap<String, String>,
    no_cache: bool,
    transcript: Option<&Transcript>,
    owing: &mut Owing,
) -> Result<()> {
    let builder = temporary_builder_name();
    // `outrig-label-<pid>-<nonce>`, so likewise this build's alone. Registered
    // with the tag's removal rather than held here, ahead of it: a future
    // dropped anywhere from here on detaches `rm` then `rmi` as one chain.
    // A build cancelled before `buildah from` made the builder removes
    // nothing, which is not a cleanup that failed.
    owing.owe_before_tag(
        CleanupGuard::arm(
            Cmd::new("buildah")
                .arg("rm")
                .arg(&builder)
                .absent_is_done("container not known"),
            Reissue::Safe,
        ),
        "container not known",
    );
    // Whether this call committed `final_tag` itself (`true`) or found another
    // session had already won the race for it (`false`): the two leave the
    // working container in different states, so `result` alone cannot steer
    // the cleanup below.
    let result = async {
        run_buildah_capture(
            Cmd::new("buildah")
                .arg("from")
                .arg("--pull=never")
                .arg("--name")
                .arg(&builder)
                .arg(source_tag.as_str()),
            transcript,
        )
        .await?;

        let mut config = Cmd::new("buildah").arg("config");
        for (key, value) in labels {
            config = config.arg("--label").arg(format!("{key}={value}"));
        }
        config = config.arg(&builder);
        run_buildah_capture(config, transcript).await?;

        commit_builder(&builder, final_tag, no_cache, transcript).await
    }
    .await;

    // `commit --rm` takes the working container on the success path. On
    // every other path -- the race lost above, or a buildah failure -- it is
    // still there, and stays owed: the caller removes it, awaited, ahead of
    // the `rmi` of the image it was made from, which is refused as in use
    // until the container is gone.
    if let Ok(true) = result {
        owing.release_latest();
    }
    result.map(|_| ())
}

/// Commit `builder` to `final_tag` unless another build got there first,
/// retrying a commit that lost a layer under it (#728).
///
/// `Ok(true)` means this call committed, `Ok(false)` that it found `final_tag`
/// already there and left its working container alone for the caller to
/// remove.
///
/// Issue #393: two sessions that miss the content-addressed cache for the same
/// tag at once both reach this commit, and `buildah commit` over an existing
/// tag re-points it rather than refusing -- so the loser would overwrite the
/// winner's image with its own (same-content, later-metadata) copy, leaving the
/// winner's former image dangling with nothing left pointing at it. Re-probing
/// `final_tag` immediately before committing to it cannot close the race
/// outright (the two commits can still interleave), but it does close the far
/// more common case: one build finished first and is already sitting there to
/// be seen. Losing this probe means skipping the commit, not failing the build
/// -- the caller asked for an image at `final_tag`, and one is there.
///
/// A forced rebuild (`no_cache`) skips the probe and always commits: the caller
/// asked to replace whatever is at `final_tag`, stale copied gitignored files
/// and all, and treating another session's unrelated win as this one's own
/// would silently keep it stale. `no_cache` callers are rarer and already pay
/// for a full rebuild, so losing the ordinary race's protection here costs them
/// only the same re-point-over-an-existing-tag outcome `buildah commit` always
/// had.
///
/// The probe is the loop's own first statement rather than something done once
/// before it, so every attempt is the probe-then-commit pair #393 asked for:
/// the backoff below is a window a winner can land in, and a retry that did not
/// look again would re-point the tag it had just been told to leave alone.
///
/// Issue #728, which the retry is for: containers/storage reuses an existing
/// layer when a commit produces one that is already in the store -- two builds
/// of the same content, each committing an identical empty top layer, is the
/// ordinary way to reach that -- and the image record naming it is created
/// afterwards, not under the same lock. A concurrent removal of the image that
/// layer belonged to can land in between, and the record is then refused
/// against a layer that no longer exists. The removals outrig itself issues are
/// of exactly that shape: every build ends by removing its temporary tag, so
/// two `outrig build`s on one store can do this to each other, and so can six
/// e2e tests sharing one.
///
/// A retry clears it rather than hitting it again: the layer the commit tried
/// to reuse is gone from the store now, so the next one creates its own. The
/// working container survives a failed commit -- `--rm` takes it only once the
/// commit has worked -- so the retry is the same command again, against the
/// same container, and is as safe to reissue as the first attempt was. Nothing
/// else is retried: every other failure is one the caller has to see.
async fn commit_builder(
    builder: &str,
    final_tag: &ImageTag,
    no_cache: bool,
    transcript: Option<&Transcript>,
) -> Result<bool> {
    let mut backoff = RETRY_BACKOFF;
    let mut retries_left = COMMIT_RETRIES;
    loop {
        if !no_cache && probe_cached_logged(final_tag, transcript).await? {
            return Ok(false);
        }

        let commit = Cmd::new("buildah")
            .arg("commit")
            .arg("--rm")
            .arg("--quiet")
            .arg(builder)
            .arg(final_tag.as_str());
        match run_buildah_capture(commit, transcript).await {
            Ok(()) => return Ok(true),
            Err(failure) if retries_left > 0 && lost_a_layer(&failure) => {
                retries_left -= 1;
                tracing::warn!(
                    target: "outrig::image",
                    "a concurrent removal took the layer this commit reused; trying again: \
                     {failure}"
                );
                tokio::time::sleep(backoff).await;
                backoff *= 2;
            }
            Err(failure) => return Err(failure),
        }
    }
}

/// Retries a commit gets against the layer race in [`commit_builder`].
///
/// The same shape, and the same reasoning, as [`CLEANUP_RETRIES`]: a transient
/// loss clears on the attempt after it, and a third failure says the answer is
/// not going to change -- a store that lost the layer for some other reason is
/// not one more commits will fix. Separate from it because this is a build's
/// own work rather than a cleanup it owes, and the two are free to diverge.
const COMMIT_RETRIES: u8 = 2;

/// Whether `failure` is buildah refusing to record an image because the layer
/// it would point at went away (measured against buildah 1.33.7, whose wording
/// is `creating image "<id>": layer not known`).
///
/// Matched on the storage layer's sentinel rather than on the whole message:
/// what precedes it names the container and two ids, none of which are known
/// here. Should a later buildah reword it, the retry is skipped and the build
/// fails as it did before this -- never a retry of something else.
fn lost_a_layer(failure: &OutrigError) -> bool {
    matches!(
        failure,
        OutrigError::Process { stderr_tail, .. } if stderr_tail.contains(LAYER_LOST)
    )
}

/// The storage layer's words for an image record that names a layer the store
/// does not have.
const LAYER_LOST: &str = "layer not known";

async fn run_buildah_capture(cmd: Cmd, transcript: Option<&Transcript>) -> Result<()> {
    if transcript.is_some() {
        process::run_capture_logged(cmd, "buildah", transcript).await?;
    } else {
        process::run_capture(cmd).await?;
    }
    Ok(())
}

/// A removal that is owed, and the stderr [`left_nothing`] reads as its target
/// already being gone.
type Owed = (CleanupGuard, &'static str);

/// Every removal a build owes: its working containers, then its temporary tag.
///
/// One owner for all of them, because they are one obligation with an order --
/// buildah refuses to remove the tag of an image while a working container made
/// from it exists. Held separately they drop separately, and a dropped (canceled)
/// build would reissue each on its own schedule, the `rmi` spending its retries
/// against a container whose `rm` has not finished. Dropped together, they are
/// detached as one chain, in order.
///
/// A removal leaves this only through [`Owing::release_latest`] or
/// [`Owing::settle_front`], both after the removal is known to have worked.
struct Owing {
    /// Working containers, in the order they were made.
    before: Vec<Owed>,
    /// The temporary tag, last. `None` once it is settled.
    tag: Option<Owed>,
}

impl Owing {
    fn new(tag: CleanupGuard) -> Self {
        Self {
            before: Vec::new(),
            tag: Some((tag, "image not known")),
        }
    }

    /// Owe `guard`'s removal ahead of the tag's.
    fn owe_before_tag(&mut self, guard: CleanupGuard, absent: &'static str) {
        self.before.push((guard, absent));
    }

    /// The most recent [`Owing::owe_before_tag`] was taken by other means.
    fn release_latest(&mut self) {
        if let Some((guard, _)) = self.before.pop() {
            guard.release();
        }
    }

    /// The next removal owed, and whether it is the tag's.
    fn front(&self) -> Option<(&CleanupGuard, &'static str, bool)> {
        match self.before.first() {
            Some((guard, absent)) => Some((guard, absent, false)),
            None => self
                .tag
                .as_ref()
                .map(|(guard, absent)| (guard, *absent, true)),
        }
    }

    /// [`Owing::front`] is gone: stop owing it.
    fn settle_front(&mut self) {
        let settled = if self.before.is_empty() {
            self.tag.take()
        } else {
            Some(self.before.remove(0))
        };
        if let Some((guard, _)) = settled {
            guard.release();
        }
    }
}

impl Drop for Owing {
    fn drop(&mut self) {
        let guards = self.before.drain(..).chain(self.tag.take()).collect();
        CleanupGuard::detach_chain(guards);
    }
}

/// Run each removal in `owing` awaited, in order, and only then move on to the
/// next. A removal buildah refuses is retried on the schedule
/// [`supervise`](crate::supervise) gives a detached cleanup, except for the
/// tag's own when nothing ahead of it was refused: a lone `rmi` that fails is
/// handed to the reaper, which retries it.
///
/// Each stays in `owing` across its awaits, so a cancellation landing in any of
/// them still detaches what is left as one ordered chain; so does a removal
/// that will not go after its retries, which stops this so that a later one is
/// not raced against an earlier one that is still owed. A cleanup failure is
/// warned about rather than returned: the caller is holding the build's own
/// result, which it must not replace.
async fn discharge_in_order(mut owing: Owing, transcript: Option<&Transcript>) {
    let mut refused = false;
    while let Some((guard, absent, is_tag)) = owing.front() {
        let retries = if is_tag && !refused {
            0
        } else {
            CLEANUP_RETRIES
        };
        let mut backoff = RETRY_BACKOFF;
        let mut gone = false;
        for attempt in 0..=retries {
            match try_remove(guard, absent, transcript).await {
                Ok(()) => {
                    gone = true;
                    break;
                }
                Err(failure) => {
                    refused = true;
                    if attempt == retries {
                        warn_left_behind(&failure);
                    } else {
                        tokio::time::sleep(backoff).await;
                        backoff *= 2;
                    }
                }
            }
        }
        if !gone {
            // Dropping `owing` detaches this and everything after it, in order.
            return;
        }
        owing.settle_front();
    }
}

fn warn_left_behind(failure: &OutrigError) {
    tracing::warn!(
        target: "outrig::image",
        "a build cleanup left its target behind; reissuing it in the background: {failure}"
    );
}

/// One awaited attempt at `guard`'s removal: `Ok` once it left nothing
/// behind, otherwise why it did. The guard is the caller's to release.
async fn try_remove(
    guard: &CleanupGuard,
    absent: &str,
    transcript: Option<&Transcript>,
) -> Result<()> {
    let cmd = guard.removal().clone();
    match process::try_capture_logged(cmd.clone(), "buildah", transcript).await {
        Ok(output) if left_nothing(&output, absent) => Ok(()),
        Ok(output) => Err(cmd.process_error(
            output.status.code(),
            process::tail_string(&output.stderr, process::STDERR_TAIL_LIMIT),
        )),
        Err(e) => Err(e),
    }
}

/// Whether a removal's output shows its target gone: removed now, or never
/// there.
///
/// buildah exits 125 for a target that does not exist, the same code as for
/// every other failure, so the storage layer's "not known" sentinel in stderr
/// is the only thing that tells the two apart (measured against buildah
/// 1.33.7). A presence probe would not avoid the string match: `buildah images
/// --quiet` answers a miss the same way.
///
/// Absence has to count. A build that fails before it creates its tag reaches
/// the `rmi` of that tag every time, and reading the answer as a failure would
/// spend a round of detached retries on nothing. Should a later buildah reword
/// the sentinel, that round is what it costs -- never a leak.
fn left_nothing(output: &std::process::Output, absent: &str) -> bool {
    output.status.success() || String::from_utf8_lossy(&output.stderr).contains(absent)
}

fn build_image_cmd(
    cfg: &ImageConfig,
    repo_root: &Path,
    tag: &ImageTag,
    no_cache: bool,
    build_args: &BTreeMap<String, ResolvedEnvValue>,
) -> Cmd {
    let (dockerfile, context) = cfg.resolved_build_paths(repo_root);
    buildah_build_cmd(
        &dockerfile,
        &context,
        tag,
        no_cache,
        build_args,
        &BTreeMap::new(),
    )
}

/// Assemble a `buildah build --tag <tag> --file <dockerfile> [--no-cache]
/// [--build-arg ...] [--label ...] <context>` command. A build-arg resolved
/// from a `${VAR}` reference is passed by name; see [`engine_env`]. `dockerfile` and
/// `context` are already resolved, through [`resolve_against`]. Used directly
/// by standalone image builds; repo-local builds first build a temporary image,
/// then stamp merged OutRig labels in a final metadata-only commit.
///
/// Labels stamp a standalone image's config (e.g. `org.outrig.mcp`) into OCI
/// metadata. `Cmd` builds argv directly (no shell), so a JSON label value --
/// braces, quotes, spaces -- reaches buildah as one literal argument, and
/// buildah splits `key=value` on the first `=` (JSON has none at the top
/// level).
fn buildah_build_cmd(
    dockerfile: &Path,
    context: &Path,
    tag: &ImageTag,
    no_cache: bool,
    build_args: &BTreeMap<String, ResolvedEnvValue>,
    labels: &BTreeMap<String, String>,
) -> Cmd {
    let mut cmd = Cmd::new("buildah")
        .arg("build")
        .arg("--tag")
        .arg(tag.as_str())
        .arg("--file")
        .arg(dockerfile);
    if no_cache {
        cmd = cmd.arg("--no-cache");
    }
    cmd = engine_env::push_resolved(cmd, "--build-arg", build_args);
    for (k, v) in labels {
        cmd = cmd.arg("--label").arg(format!("{k}={v}"));
    }
    cmd.arg(context)
}

/// Key the build context `ctx`: by [`hash_git_context`] in a git worktree, or
/// by [`hash_non_git_context`], the same in-process walk, outside one.
/// Each path read is recorded in `stamps`.
async fn hash_context(ctx: &Path, hasher: &mut blake3::Hasher, stamps: &mut Stamps) -> Result<()> {
    if is_git_context(ctx).await? {
        hash_git_context(ctx, hasher, stamps).await
    } else {
        hash_non_git_context(ctx, hasher, stamps).await
    }
}

async fn is_git_context(ctx: &Path) -> Result<bool> {
    let output = process::try_capture(
        Cmd::new("git")
            .arg("-C")
            .arg(ctx)
            .args(["rev-parse", "--git-dir"]),
    )
    .await?;
    Ok(output.status.success())
}

/// Whether git takes `dir` as the top of a worktree of its own. `rev-parse
/// --show-prefix` prints an empty prefix there; from a directory an enclosing
/// repository reaches into, it prints that directory's path.
async fn is_worktree_root(dir: &Path) -> Result<bool> {
    let output = process::try_capture(
        Cmd::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "--show-prefix"]),
    )
    .await?;
    Ok(output.status.success() && output.stdout.iter().all(u8::is_ascii_whitespace))
}

/// Hash every file in a git-hosted `ctx` that no ignore rule excludes, tracked
/// or not, each by its context-relative path, `st_mode`, and content, and every
/// directory no rule excludes, empty ones included, by path and `st_mode`.
///
/// buildah is handed the whole directory, so that is the set a `COPY` can
/// reach, less what `.gitignore` excludes: build output (`target/`,
/// `node_modules/`) stays out so it cannot bust the cache. The mode carries
/// both the file type and the permission bits `COPY` preserves. Directories
/// come from [`context_dirs`], not git's listing.
///
/// Where the rules exclude every file -- the context sits under an ignored
/// directory, as `.agents/` kept out of version control would, or every file
/// in it is ignored -- they say nothing about which are build inputs, and the
/// whole tree counts. A file tracked although a rule matches it, force-added
/// or committed before the rule, is excluded all the same.
async fn hash_git_context(
    ctx: &Path,
    hasher: &mut blake3::Hasher,
    stamps: &mut Stamps,
) -> Result<()> {
    hash_git_tree(ctx, Path::new(""), hasher, stamps, &mut HashMap::new()).await
}

/// [`hash_git_context`] for `ctx/dir`, a directory git lists from its own
/// repository: the context itself, or a nested repository in it. Paths are
/// keyed relative to `ctx/dir`, but symlinks resolve against `ctx`, as buildah
/// resolves every `COPY` source. `links` spans the entire context: sorted
/// listings and recursive walks give each admitted file a deterministic first
/// path, even when its partner is owned by a different repository.
async fn hash_git_tree(
    ctx: &Path,
    dir: &Path,
    hasher: &mut blake3::Hasher,
    stamps: &mut Stamps,
    links: &mut HardLinks,
) -> Result<()> {
    let tree = ctx.join(dir);
    let listing = git_tree_listing(&tree).await?;

    // Read all listed content in one blocking pass rather than an async
    // round-trip per file: a context can be a whole checkout.
    let (root, base) = (ctx.to_path_buf(), dir.to_path_buf());
    let (entries, listed_stamps) = tokio::task::spawn_blocking(move || {
        let mut tree = TreeHasher::new(&root);
        let mut entries = Vec::with_capacity(listing.entries.len());
        for (rel, meta) in listing.entries {
            let entry = tree.listed_with_metadata(&base.join(OsStr::from_bytes(&rel)), &meta)?;
            entries.push((rel, meta.mode(), entry));
        }
        Ok::<_, OutrigError>((entries, tree.stamps))
    })
    .await
    .expect("context hashing task panicked")?;
    stamps.extend(listed_stamps);

    // Nothing left, or only what a rule excludes: the whole tree counts, and
    // so does its own mode, which `TreeHasher::dir` leaves to a parent.
    if listing.whole_tree {
        let root = tokio::fs::symlink_metadata(&tree)
            .await
            .path_ctx("stat", &tree)?;
        let digest = hash_whole_tree(ctx, dir, stamps, links).await?;
        update_record(hasher, b"", root.mode(), &digest);
        return Ok(());
    }

    // Asked only here: from a directory below an ignored one, which the
    // whole-tree case above covers, git exits 128.
    let ignored = ls_files(
        &tree,
        &["--others", "--ignored", "--exclude-standard", "--directory"],
    )
    .await?;
    // `ls-files --directory` can report a directory whose *children* are all
    // ignored as `dir/`, even if `dir` itself is not ignored. Ask Git about
    // the directories, not their contents, from the same worktree location
    // used for the listing. A single NUL-delimited query also avoids a Git
    // process per ignored session from earlier launches.
    let mut skip = ignored_directories(&tree, &ignored).await?;
    // A nested repository is walked by its own call, under its own rules.
    skip.extend(
        entries
            .iter()
            .filter(|(.., entry)| matches!(entry, ContextEntry::Dir))
            .map(|(rel, ..)| rel.strip_suffix(b"/").unwrap_or(rel).to_vec()),
    );
    let (dirs, dir_stamps) = tokio::task::spawn_blocking(move || {
        let mut stamps = Stamps::default();
        context_dirs(&tree, &skip, &mut stamps).map(|dirs| (dirs, stamps))
    })
    .await
    .expect("context hashing task panicked")?;
    stamps.extend(dir_stamps);

    for (rel, mode, entry) in entries {
        let digest = match entry {
            ContextEntry::Leaf(digest) => digest,
            ContextEntry::File(digest, identity) => identity
                .and_then(|id| earlier_link(links, &dir.join(OsStr::from_bytes(&rel)), id))
                .map_or(digest, |first| hard_link_digest(&first)),
            ContextEntry::Dir => {
                let sub_dir = dir.join(OsStr::from_bytes(&rel));
                // A nested repository or initialized submodule is hashed by
                // the same rule, in its own repository. Anything else -- an
                // uninitialized submodule, or one whose `.git` git rejects --
                // is hashed as a plain tree: git answers there from the
                // enclosing repository and lists the directory as `./`, so
                // recursing would never end.
                if is_worktree_root(&ctx.join(&sub_dir)).await? {
                    let mut sub = blake3::Hasher::new();
                    Box::pin(hash_git_tree(ctx, &sub_dir, &mut sub, stamps, links)).await?;
                    sub.finalize()
                } else {
                    hash_whole_tree(ctx, &sub_dir, stamps, links).await?
                }
            }
        };
        update_record(hasher, &rel, mode, &digest);
    }
    for (rel, mode) in dirs {
        update_record(hasher, &rel, mode, &NO_CONTENT);
    }
    Ok(())
}

/// Git's admitted paths, with vanished index entries removed before deciding
/// whether there are any non-ignored inputs. Both hashing and the session
/// guard must make this decision over the same set, including tracked files
/// that now match ignore rules and directories naming nested repositories.
struct GitTreeListing {
    entries: Vec<(Vec<u8>, std::fs::Metadata)>,
    whole_tree: bool,
}

async fn git_tree_listing(tree: &Path) -> Result<GitTreeListing> {
    let (paths, excluded) = tokio::try_join!(
        ls_files(tree, &["--cached", "--others", "--exclude-standard"]),
        ls_files(tree, &["--cached", "--ignored", "--exclude-standard"]),
    )?;
    let tree = tree.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut entries = Vec::with_capacity(paths.len());
        for rel in paths {
            let path = tree.join(OsStr::from_bytes(&rel));
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => entries.push((rel, meta)),
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err).path_ctx("stat", path),
            }
        }
        let whole_tree = entries
            .iter()
            .all(|(rel, _)| excluded.binary_search(rel).is_ok());
        Ok(GitTreeListing {
            entries,
            whole_tree,
        })
    })
    .await
    .expect("context listing task panicked")
}

/// Git's collapsed directory listing also includes unignored parents of
/// ignored children. Ask about the directories themselves, using one bulk
/// NUL-delimited query regardless of the number of old session directories.
///
/// Normally `--no-index` avoids the tracked-path glob gate: `./cache*` can
/// name a *literal* directory while also matching a tracked `cache-one`.
/// When an absent skip-worktree `.gitignore` supplies rules from the index,
/// use a temporary index containing only those missing ignore sources. That
/// supplies the complete rule precedence alongside on-disk ignore files and
/// excludes unrelated tracked files from pathspec matching. An index scan to
/// discover missing sources is paid once per tree, not once per directory.
async fn ignored_directories(tree: &Path, listing: &[Vec<u8>]) -> Result<HashSet<Vec<u8>>> {
    let candidates: Vec<Vec<u8>> = listing
        .iter()
        .filter_map(|rel| rel.strip_suffix(b"/"))
        .map(<[u8]>::to_vec)
        .collect();
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }
    let Some(sources) = missing_ignore_sources(tree, &candidates).await? else {
        return check_ignored_directories(tree, &candidates, None).await;
    };
    // A literal wildcard-looking name can match even the retained .gitignore
    // entry as an indexed pathspec. Query those rare names from a disposable
    // worktree with all their ancestor rules instead of using any index.
    let (ordinary, unusual): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|rel| !rel.iter().any(|b| matches!(b, b'*' | b'?' | b'[')));
    let mut ignored = if ordinary.is_empty() {
        HashSet::new()
    } else {
        let sparse_index = make_sparse_ignore_index(tree, &sources).await?;
        let index = sparse_index.path().join("index");
        check_ignored_directories(tree, &ordinary, Some(&index)).await?
    };
    for rel in unusual {
        if check_literal_path(tree, &sources, &rel, true).await? {
            ignored.insert(rel);
        }
    }
    Ok(ignored)
}

/// Missing skip-worktree ignore sources, discovered with one scan of the
/// repository index no matter how many directory candidates need checking.
struct MissingIgnoreSources {
    root: PathBuf,
    git_dir: OsString,
    /// (repository-relative path, index-info record, NUL-terminated path).
    entries: Vec<(PathBuf, Vec<u8>, Vec<u8>)>,
}

async fn missing_ignore_sources(
    tree: &Path,
    candidates: &[Vec<u8>],
) -> Result<Option<MissingIgnoreSources>> {
    let root = process::run_capture(
        Cmd::new("git")
            .arg("-C")
            .arg(tree)
            .args(["rev-parse", "--show-toplevel"]),
    )
    .await?;
    let root = PathBuf::from(OsString::from_vec(
        root.stdout
            .strip_suffix(b"\n")
            .unwrap_or(&root.stdout)
            .to_vec(),
    ));
    // Only ancestor ignore files can affect these exact directory paths.
    // Filter the index listing *before* statting anything: an inaccessible
    // skip-worktree source elsewhere in the repository is not a build input.
    let root_canon = std::fs::canonicalize(&root).path_ctx("resolve", &root)?;
    let tree_canon = std::fs::canonicalize(tree).path_ctx("resolve", tree)?;
    let prefix = tree_canon.strip_prefix(&root_canon).map_err(|_| {
        OutrigError::Configuration(format!(
            "build context {} is outside its Git worktree {}",
            tree.display(),
            root.display()
        ))
    })?;
    let candidate_paths: Vec<_> = candidates
        .iter()
        .map(|rel| prefix.join(OsStr::from_bytes(rel)))
        .collect();
    // Keep Git anchored at the same context as its original listing:
    // GIT_DIR can be relative to that cwd. The top-anchored pathspec still
    // discovers ignore sources above a subdirectory build context.
    let rows = process::run_capture(
        Cmd::new("git")
            .env_hidden("GIT_LITERAL_PATHSPECS", "0")
            .env_hidden("GIT_GLOB_PATHSPECS", "0")
            .env_hidden("GIT_NOGLOB_PATHSPECS", "0")
            .env_hidden("GIT_ICASE_PATHSPECS", "0")
            .arg("-C")
            .arg(tree)
            .args([
                "ls-files",
                "--cached",
                "--full-name",
                "-t",
                "--stage",
                "-z",
                "--",
                ":(top,glob)**/.gitignore",
            ]),
    )
    .await?;
    let mut entries = Vec::new();
    for row in rows.stdout.split(|b| *b == 0).filter(|row| !row.is_empty()) {
        let Some(entry) = row.strip_prefix(b"S ") else {
            continue;
        };
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let path = &entry[tab + 1..];
        if !entry[..tab].ends_with(b" 0")
            || path.rsplit(|b| *b == b'/').next() != Some(b".gitignore")
        {
            continue;
        }
        let source_rel = Path::new(OsStr::from_bytes(path));
        if !source_rel.parent().is_some_and(|parent| {
            candidate_paths
                .iter()
                .any(|candidate| candidate.starts_with(parent) && candidate != parent)
        }) {
            continue;
        }
        let source = root.join(OsStr::from_bytes(path));
        match std::fs::symlink_metadata(&source) {
            Ok(meta) if meta.file_type().is_symlink() => {
                // Git does not follow ignore-file symlinks; a skip-worktree
                // entry can still supply its indexed rules instead.
            }
            Ok(_) => continue,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).path_ctx("stat", &source),
        }
        let mut stage = entry.to_vec();
        stage.push(0);
        let mut name = path.to_vec();
        name.push(0);
        entries.push((PathBuf::from(OsStr::from_bytes(path)), stage, name));
    }
    if entries.is_empty() {
        return Ok(None);
    }
    // Index-info paths are repository-root relative. Pin the effective Git
    // directory before switching cwd: an inherited relative GIT_DIR was
    // resolved against `tree` by the listings above, not against `root`.
    let git_dir = process::run_capture(
        Cmd::new("git")
            .arg("-C")
            .arg(tree)
            .args(["rev-parse", "--absolute-git-dir"]),
    )
    .await?;
    let git_dir = OsString::from_vec(
        git_dir
            .stdout
            .strip_suffix(b"\n")
            .unwrap_or(&git_dir.stdout)
            .to_vec(),
    );
    Ok(Some(MissingIgnoreSources {
        root,
        git_dir,
        entries,
    }))
}

/// Create an index containing only missing ignore files, not tracked build
/// inputs. Scratch writers cannot use Git's split-index setting: its shared
/// base expiry could otherwise delete the active repository index's base.
async fn make_sparse_ignore_index(
    tree: &Path,
    sources: &MissingIgnoreSources,
) -> Result<tempfile::TempDir> {
    let mut stage = Vec::new();
    let mut paths = Vec::new();
    for (_, entry, name) in &sources.entries {
        stage.extend_from_slice(entry);
        paths.extend_from_slice(name);
    }
    let dir = tempfile::tempdir()?;
    let index = dir.path().join("index");
    let mut base = Cmd::new("git")
        .arg("-C")
        .arg(&sources.root)
        .args(["-c", "core.splitIndex=false"])
        .env_hidden("GIT_DIR", &sources.git_dir)
        .env_hidden("GIT_WORK_TREE", &sources.root)
        .env_hidden("GIT_INDEX_FILE", &index);
    if let Some(common) = std::env::var_os("GIT_COMMON_DIR")
        && Path::new(&common).is_relative()
    {
        base = base.env_hidden("GIT_COMMON_DIR", tree.join(common));
    }
    run_git_with_input(
        base.clone().args(["update-index", "-z", "--index-info"]),
        &stage,
        &sources.root,
    )
    .await?;
    run_git_with_input(
        base.args(["update-index", "-z", "--skip-worktree", "--stdin"]),
        &paths,
        &sources.root,
    )
    .await?;
    Ok(dir)
}

/// Run a Git command with a NUL-delimited input without blocking its output
/// reader while writing. Nonzero statuses are errors, not ignore nonmatches.
async fn run_git_with_input(cmd: Cmd, input: &[u8], tree: &Path) -> Result<std::process::Output> {
    let mut child = process::spawn_stdio(cmd.clone()).await?;
    let mut stdin = child.stdin.take().expect("piped git stdin");
    let send = async move {
        use tokio::io::AsyncWriteExt as _;
        stdin.write_all(input).await
    };
    let (written, output) = tokio::join!(send, child.wait_with_output());
    let output = output.path_ctx("wait", tree)?;
    if !output.status.success() {
        return Err(cmd.process_error(
            output.status.code(),
            process::tail_string(&output.stderr, 4096),
        ));
    }
    written.path_ctx("write", tree)?;
    Ok(output)
}

/// For a wildcard-looking *literal* name, even the ignore-only index can
/// match its own `.gitignore` as a tracked glob path and suppress the answer.
/// Reproduce the candidate's ancestor ignore files in a disposable worktree
/// and ask Git with `--no-index`: the full rule precedence is retained, but
/// there are no indexed paths to match the name. This rare route never writes
/// the real worktree or its index. Session admission also uses this for its
/// single candidate, which can be directory-shaped or a future file/symlink.
async fn check_literal_path(
    tree: &Path,
    sources: &MissingIgnoreSources,
    rel: &[u8],
    directory: bool,
) -> Result<bool> {
    let original_root = std::fs::canonicalize(&sources.root).path_ctx("resolve", &sources.root)?;
    let original_tree = std::fs::canonicalize(tree).path_ctx("resolve", tree)?;
    let target = original_tree.join(OsStr::from_bytes(rel));
    let relative = target.strip_prefix(&original_root).map_err(|_| {
        OutrigError::Configuration(format!(
            "build context {} is outside its Git worktree {}",
            tree.display(),
            sources.root.display()
        ))
    })?;
    let temp = tempfile::tempdir()?;
    let parent = relative.parent().unwrap_or(Path::new(""));
    for ancestor in parent.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let dest = temp.path().join(ancestor);
        std::fs::create_dir_all(&dest).path_ctx("create directory", &dest)?;
        let source = original_root.join(ancestor).join(".gitignore");
        let meta = match std::fs::symlink_metadata(&source) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(err).path_ctx("stat", &source),
        };
        let bytes = if meta.as_ref().is_some_and(|meta| meta.is_file()) {
            match std::fs::read(&source) {
                Ok(bytes) => Some(bytes),
                // Git warns and proceeds without a rule when it cannot open
                // an ancestor ignore file; it does not refuse the build key.
                Err(err) if err.kind() == ErrorKind::PermissionDenied => None,
                Err(err) => return Err(err).path_ctx("read", &source),
            }
        } else if meta.is_none()
            || meta
                .as_ref()
                .is_some_and(|meta| meta.file_type().is_symlink())
        {
            let name = ancestor.join(".gitignore");
            if let Some((_, stage, _)) = sources.entries.iter().find(|(path, ..)| path == &name) {
                let oid = stage
                    .split(|b| *b == b' ')
                    .nth(1)
                    .expect("index stage has object id");
                Some(
                    process::run_capture(
                        Cmd::new("git")
                            .arg("-C")
                            .arg(tree)
                            .args(["cat-file", "blob"])
                            .arg(OsStr::from_bytes(oid)),
                    )
                    .await?
                    .stdout,
                )
            } else {
                None
            }
        } else {
            // Git does not read a directory or another nonregular ignore
            // source as a file. In particular, never follow a symlink to a
            // FIFO (or try to read a directory).
            None
        };
        if let Some(bytes) = bytes {
            let file = dest.join(".gitignore");
            std::fs::write(&file, bytes).path_ctx("write", &file)?;
        }
    }
    // A relative core.excludesFile is resolved against the original worktree
    // by Git. Preserve its effective path before pointing Git at `temp`.
    let exclude_cmd = Cmd::new("git")
        // GIT_CONFIG applies only to `git config`, not the ls-files and
        // check-ignore invocations whose effective rules we are mirroring.
        .env_remove_hidden("GIT_CONFIG")
        .arg("-C")
        .arg(tree)
        .args(["config", "--path", "--get", "core.excludesFile"]);
    let exclude = process::try_capture(exclude_cmd.clone()).await?;
    let exclude_path = match exclude.status.code() {
        Some(0) => {
            let path = PathBuf::from(OsString::from_vec(
                exclude
                    .stdout
                    .strip_suffix(b"\n")
                    .unwrap_or(&exclude.stdout)
                    .to_vec(),
            ));
            Some(if path.is_relative() {
                sources.root.join(path)
            } else {
                path
            })
        }
        Some(1) => None,
        _ => {
            return Err(exclude_cmd.process_error(
                exclude.status.code(),
                process::tail_string(&exclude.stderr, 4096),
            ));
        }
    };
    let mut cmd = Cmd::new("git")
        .env_hidden("GIT_DIR", &sources.git_dir)
        .env_hidden("GIT_WORK_TREE", temp.path())
        .env_hidden("GIT_LITERAL_PATHSPECS", "0")
        .env_hidden("GIT_GLOB_PATHSPECS", "0")
        .env_hidden("GIT_NOGLOB_PATHSPECS", "0")
        .env_hidden("GIT_ICASE_PATHSPECS", "0")
        .arg("-C")
        .arg(temp.path());
    if let Some(common) = std::env::var_os("GIT_COMMON_DIR")
        && Path::new(&common).is_relative()
    {
        cmd = cmd.env_hidden("GIT_COMMON_DIR", tree.join(common));
    }
    if let Some(path) = exclude_path {
        let mut override_arg = OsString::from("core.excludesFile=");
        override_arg.push(path);
        cmd = cmd.arg("-c").arg(override_arg);
    }
    for variable in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
        if let Some(path) = std::env::var_os(variable)
            && Path::new(&path).is_relative()
        {
            cmd = cmd.env_hidden(variable, sources.root.join(path));
        }
    }
    cmd = cmd.args(["check-ignore", "--no-index", "-z", "--stdin"]);
    // Directory-only rules need a directory-shaped candidate on disk. For
    // a future registry symlink, leave the leaf absent (file-shaped).
    if directory {
        let candidate = temp.path().join(relative);
        std::fs::create_dir_all(&candidate).path_ctx("create directory", &candidate)?;
    }
    let path = relative.as_os_str().as_bytes().to_vec();
    Ok(
        query_ignored_paths(cmd, std::slice::from_ref(&path), temp.path())
            .await?
            .contains(&path),
    )
}

async fn check_ignored_directories(
    tree: &Path,
    candidates: &[Vec<u8>],
    index: Option<&Path>,
) -> Result<HashSet<Vec<u8>>> {
    let mut cmd = Cmd::new("git")
        .env_hidden("GIT_LITERAL_PATHSPECS", "0")
        .env_hidden("GIT_GLOB_PATHSPECS", "0")
        .env_hidden("GIT_NOGLOB_PATHSPECS", "0")
        .env_hidden("GIT_ICASE_PATHSPECS", "0")
        .arg("-C")
        .arg(tree)
        .arg("check-ignore");
    if let Some(index) = index {
        cmd = cmd.env_hidden("GIT_INDEX_FILE", index);
    } else {
        cmd = cmd.arg("--no-index");
    }
    cmd = cmd.args(["-z", "--stdin"]);
    query_ignored_paths(cmd, candidates, tree).await
}

/// Run `check-ignore` with literal directory spellings. Exit code 1 is an
/// ordinary nonmatch; every other failure propagates.
async fn query_ignored_paths(
    cmd: Cmd,
    candidates: &[Vec<u8>],
    tree: &Path,
) -> Result<HashSet<Vec<u8>>> {
    let mut child = process::spawn_stdio(cmd.clone()).await?;
    let mut stdin = child.stdin.take().expect("piped git stdin");
    let input = async move {
        use tokio::io::AsyncWriteExt as _;
        for rel in candidates {
            stdin.write_all(b"./").await?;
            stdin.write_all(rel).await?;
            stdin.write_all(b"\0").await?;
        }
        Ok::<_, std::io::Error>(())
    };
    let (written, output) = tokio::join!(input, child.wait_with_output());
    let output = output.path_ctx("wait", tree)?;
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(cmd.process_error(
            output.status.code(),
            process::tail_string(&output.stderr, 4096),
        ));
    }
    written.path_ctx("write", tree)?;
    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter_map(|rel| rel.strip_prefix(b"./"))
        .map(<[u8]>::to_vec)
        .collect())
}

/// One entry of the context stream. Everything after the NUL-terminated path is
/// fixed-width, so two different listings cannot feed the same stream.
fn update_record(hasher: &mut blake3::Hasher, rel: &[u8], mode: u32, digest: &blake3::Hash) {
    hasher.update(rel);
    hasher.update(b"\0");
    hasher.update(&mode.to_le_bytes());
    hasher.update(digest.as_bytes());
}

/// The digest of an entry with no content to read: a directory, FIFO, socket,
/// or device.
const NO_CONTENT: blake3::Hash = blake3::Hash::from_bytes([0; 32]);

/// Every directory under `tree`, itself included, that no ignore rule
/// excludes, as its path relative to `tree` (empty for `tree`) and its
/// `st_mode`. Empty ones count: buildah copies them, and git, which tracks
/// files, lists neither them nor any directory's mode.
///
/// `skip` holds the paths, relative to `tree`, that are not walked: directories
/// the rules exclude, and those a nested repository or submodule owns. `.git`
/// and symlinks are not walked either. Each directory listed is recorded in
/// `stamps`.
fn context_dirs(
    tree: &Path,
    skip: &HashSet<Vec<u8>>,
    stamps: &mut Stamps,
) -> Result<Vec<(Vec<u8>, u32)>> {
    let mut dirs = Vec::new();
    // Next to visit last, so names come out sorted.
    let mut pending = vec![Vec::new()];
    while let Some(rel) = pending.pop() {
        let path = tree.join(OsStr::from_bytes(&rel));
        // A directory under one the build user cannot search has no mode to
        // read; its parent's record is all of it that shows.
        let Some(meta) = unless_denied(std::fs::symlink_metadata(&path), "stat", &path)? else {
            continue;
        };
        stamps.record(&path, &meta);
        dirs.push((rel.clone(), meta.mode()));

        // Keyed but not opened, as `git ls-files` does.
        let Some(entries) = unless_denied(std::fs::read_dir(&path), "read", &path)? else {
            continue;
        };
        let mut children = Vec::new();
        for entry in entries {
            let entry = entry.path_ctx("read", &path)?;
            let Some(file_type) = unless_denied(entry.file_type(), "stat", &path)? else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let mut child = rel.clone();
            if !child.is_empty() {
                child.push(b'/');
            }
            child.extend_from_slice(name.as_bytes());
            if !skip.contains(&child) {
                children.push(child);
            }
        }
        children.sort_unstable();
        pending.extend(children.into_iter().rev());
    }
    Ok(dirs)
}

/// `None` for what the build user may not look at. git warns and carries on
/// there, and a root-owned volume in a context must not fail a build that
/// worked.
fn unless_denied<T>(
    result: std::io::Result<T>,
    op: &'static str,
    path: &Path,
) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => Ok(None),
        Err(err) => Err(err).path_ctx(op, path),
    }
}

/// What `git ls-files -z <flags> .` lists in `tree`, sorted and deduplicated.
/// Without `--full-name`, paths come out relative to `tree`, as buildah sees
/// them.
async fn ls_files(tree: &Path, flags: &[&str]) -> Result<Vec<Vec<u8>>> {
    let listing = process::run_capture(
        Cmd::new("git")
            .arg("-C")
            .arg(tree)
            .args(["ls-files", "-z"])
            .args(flags)
            .arg("."),
    )
    .await?;

    // `--cached` and `--others` come out as two runs, each sorted; pin one
    // order. An unmerged path is listed once per stage.
    let mut paths: Vec<Vec<u8>> = listing
        .stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

/// `ctx/dir` whole, ignored files and all, by [`TreeHasher::dir`]. From the
/// context's own root (an empty `dir`) the walk is [`TreeHasher::whole`].
/// `ctx/dir` and everything the walk meets are recorded in `stamps`.
async fn hash_whole_tree(
    ctx: &Path,
    dir: &Path,
    stamps: &mut Stamps,
    links: &mut HardLinks,
) -> Result<blake3::Hash> {
    let (root, dir) = (ctx.to_path_buf(), dir.to_path_buf());
    let first_links = std::mem::take(links);
    let (digest, walked, first_links) = tokio::task::spawn_blocking(move || {
        let mut tree = if dir.as_os_str().is_empty() {
            TreeHasher::whole(&root)
        } else {
            TreeHasher::new(&root)
        };
        tree.hard_links = Some(first_links);
        let top = root.join(&dir);
        let meta = std::fs::symlink_metadata(&top).path_ctx("stat", &top)?;
        tree.stamps.record(&top, &meta);
        Ok::<_, OutrigError>((tree.dir(&dir)?, tree.stamps, tree.hard_links.unwrap()))
    })
    .await
    .expect("context hashing task panicked")?;
    stamps.extend(walked);
    *links = first_links;
    Ok(digest)
}

/// What one listed path contributes to [`hash_git_context`].
enum ContextEntry {
    /// A regular file's content and, if multiply linked, its device and inode.
    /// Topology is applied only when the caller admits the entry, not during
    /// speculative hashing or symlink resolution.
    File(blake3::Hash, Option<(u64, u64)>),
    /// Anything but a regular file or directory, hashed in the blocking pass.
    Leaf(blake3::Hash),
    /// A directory git lists as one entry: a submodule or nested repository.
    Dir,
}

/// Hashes paths under the build context directly, off git's listing: what a
/// symlink resolves to, a directory git lists whole with no repository of its
/// own, and a tree git's ignore rules exclude whole.
///
/// `COPY <link>` copies a link's referent, which git may never list (ignored,
/// or under `.git`) and which may hold more links, so every link is followed
/// wherever it is met. Content is hashed once whether reached through a link
/// or ordinary descent; a link back into a directory still being hashed is a
/// loop, and counts by its text alone. Ordinary descent closing a cycle
/// contributes only the directory's mode.
///
/// A walk of the whole context, [`Self::whole`], follows no link: it meets the
/// referent in its own place anyway, and following into it from every link
/// that points at an ancestor would hash a subtree again for each.
struct TreeHasher<'a> {
    ctx: &'a Path,
    /// Metadata and content digest of each entry hashed so far, by
    /// context-relative path. Never stores hard-link topology digests.
    done: HashMap<PathBuf, (Stamp, blake3::Hash)>,
    /// Multiply linked regular files under each referent directory, in walk
    /// order. Metadata-only summaries can be reused across overlapping
    /// referents; topology digests cannot, since each needs its own first links.
    referent_files: HashMap<PathBuf, LinkedFiles>,
    /// Completed directory digests indexed by physical identity and written route.
    routed_done: HashMap<(PathBuf, PathBuf), blake3::Hash>,
    routed_physical: HashSet<PathBuf>,
    extra_directory_routes: usize,
    route_sensitive: HashMap<PathBuf, bool>,
    /// Directories and other referents being hashed now, by either route.
    active: HashSet<PathBuf>,
    /// First admitted path per multiply linked regular file. Shared across
    /// git recursion and whole-subtree walks; never used for symlink referents.
    hard_links: Option<HardLinks>,
    /// Whole-context walks meet referents in place, so need not follow links.
    follow_links: bool,
    /// Every path met, as [`Self::entry`] met it.
    stamps: Stamps,
    #[cfg(test)]
    file_reads: HashMap<PathBuf, usize>,
    #[cfg(test)]
    dir_reads: HashMap<PathBuf, usize>,
}

impl<'a> TreeHasher<'a> {
    fn new(ctx: &'a Path) -> Self {
        Self {
            ctx,
            done: HashMap::new(),
            referent_files: HashMap::new(),
            routed_done: HashMap::new(),
            routed_physical: HashSet::new(),
            extra_directory_routes: 0,
            route_sensitive: HashMap::new(),
            active: HashSet::new(),
            hard_links: None,
            follow_links: true,
            stamps: Stamps::default(),
            #[cfg(test)]
            file_reads: HashMap::new(),
            #[cfg(test)]
            dir_reads: HashMap::new(),
        }
    }

    /// A hasher for [`Self::dir`] of the context's own root: every path in `ctx`
    /// is met once, in name order.
    fn whole(ctx: &'a Path) -> Self {
        Self {
            hard_links: Some(HashMap::new()),
            follow_links: false,
            ..Self::new(ctx)
        }
    }

    /// Stat and hash one path git listed. `None` for a path the worktree no
    /// longer has: a tracked file deleted without `git rm`, which buildah does
    /// not see either. A directory is left to the caller, which asks git
    /// whether it is a repository of its own.
    #[cfg(test)]
    fn listed(&mut self, rel: &Path) -> Result<Option<(u32, ContextEntry)>> {
        let path = self.ctx.join(rel);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).path_ctx("stat", path),
        };
        Ok(Some((meta.mode(), self.listed_with_metadata(rel, &meta)?)))
    }

    fn listed_with_metadata(
        &mut self,
        rel: &Path,
        meta: &std::fs::Metadata,
    ) -> Result<ContextEntry> {
        let entry = if meta.is_dir() {
            ContextEntry::Dir
        } else if meta.is_file() {
            ContextEntry::File(
                self.entry(rel, meta)?,
                (meta.nlink() > 1).then(|| (meta.dev(), meta.ino())),
            )
        } else {
            ContextEntry::Leaf(self.entry(rel, meta)?)
        };
        Ok(entry)
    }

    /// `ctx/rel` by what it is: a file by its content, a symlink by
    /// [`Self::link`], a directory by [`Self::dir`], and a FIFO, socket, or
    /// device by nothing -- its mode says which, and opening a FIFO would
    /// block.
    fn entry(&mut self, rel: &Path, meta: &std::fs::Metadata) -> Result<blake3::Hash> {
        self.stamps.record(&self.ctx.join(rel), meta);
        let file_type = meta.file_type();
        if file_type.is_file() {
            match self.earlier_link(rel, meta) {
                Some(first) => Ok(hard_link_digest(&first)),
                None => {
                    // A listed file can also be met under a directory referent.
                    // Only content digests are reusable, not topology records.
                    // A newer stamp must not be paired with older content.
                    if self.hard_links.is_none()
                        && let Some((stamp, digest)) = self.done.get(rel)
                        && *stamp == Stamp::of(meta)
                    {
                        return Ok(*digest);
                    }
                    #[cfg(test)]
                    {
                        *self.file_reads.entry(rel.to_path_buf()).or_default() += 1;
                    }
                    let digest = hash_file(&self.ctx.join(rel))?;
                    if self.hard_links.is_none() {
                        self.done
                            .insert(rel.to_path_buf(), (Stamp::of(meta), digest));
                    }
                    Ok(digest)
                }
            }
        } else if file_type.is_symlink() {
            self.link(rel)
        } else if file_type.is_dir() {
            self.dir(rel)
        } else {
            Ok(NO_CONTENT)
        }
    }

    /// Where the context walk first met the regular file `meta` describes,
    /// when `rel` is a later link to it. A file whose other links are outside
    /// the context, or that has none, has no earlier one: nothing `COPY` sees
    /// tells it from a plain file.
    fn earlier_link(&mut self, rel: &Path, meta: &std::fs::Metadata) -> Option<PathBuf> {
        if meta.nlink() < 2 {
            return None;
        }
        earlier_link(self.hard_links.as_mut()?, rel, (meta.dev(), meta.ino()))
    }

    /// Each entry of the directory `ctx/rel`, by name, mode, and digest.
    fn dir(&mut self, rel: &Path) -> Result<blake3::Hash> {
        if !self.follow_links {
            return self.dir_entries(rel, None);
        }
        if self.hard_links.is_none()
            && let Some((_, digest)) = self.done.get(rel)
        {
            return Ok(*digest);
        }
        // A link can enter an ancestor that ordinary descent has not met yet.
        // Its walk back down then closes the cycle at an active directory;
        // that entry contributes its mode alone, not another subtree walk.
        if !self.active.insert(rel.to_path_buf()) {
            return Ok(NO_CONTENT);
        }
        let result = self.dir_entries(rel, None);
        self.active.remove(rel);
        let digest = result?;
        if self.hard_links.is_none() {
            let path = self.ctx.join(rel);
            let meta = std::fs::symlink_metadata(&path).path_ctx("stat", &path)?;
            self.done
                .insert(rel.to_path_buf(), (Stamp::of(&meta), digest));
        }
        Ok(digest)
    }

    /// An alias cannot affect a tree with no reachable relative links.
    /// Include absolute directory-link referents in the scan: relative links
    /// beneath them still resolve from COPY's route. A physical visited set
    /// bounds cycles and shared absolute-link DAGs without expanding routes.
    fn is_route_sensitive(&mut self, rel: &Path) -> Result<bool> {
        match self.scan_route_sensitivity(rel) {
            // An inaccessible optional referent might contain relative links.
            // Do not let this optimization fail before the actual walk can
            // encode it as inaccessible (or report a required input's error).
            Err(OutrigError::Path { source, .. })
                if source.kind() == ErrorKind::PermissionDenied =>
            {
                self.route_sensitive.insert(rel.to_path_buf(), true);
                Ok(true)
            }
            result => result,
        }
    }

    fn scan_route_sensitivity(&mut self, rel: &Path) -> Result<bool> {
        let mut pending = vec![rel.to_path_buf()];
        let mut visited = HashSet::new();
        let mut parents: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        while let Some(dir) = pending.pop() {
            if let Some(sensitive) = self.route_sensitive.get(&dir) {
                if *sensitive {
                    self.cache_sensitive_routes(dir, &parents);
                    return Ok(true);
                }
                continue;
            }
            if !visited.insert(dir.clone()) {
                continue;
            }
            let path = self.ctx.join(&dir);
            for entry in std::fs::read_dir(&path).path_ctx("read", &path)? {
                let entry = entry.path_ctx("read", &path)?;
                let child = dir.join(entry.file_name());
                let path = self.ctx.join(&child);
                let meta = std::fs::symlink_metadata(&path).path_ctx("stat", &path)?;
                if meta.is_dir() {
                    parents.entry(child.clone()).or_default().push(dir.clone());
                    pending.push(child);
                } else if meta.file_type().is_symlink() {
                    let target = std::fs::read_link(&path).path_ctx("read", &path)?;
                    if !target.is_absolute() {
                        self.cache_sensitive_routes(dir, &parents);
                        return Ok(true);
                    }
                    for terminal in [true, false] {
                        if let Some(referent) =
                            resolve_context_path(self.ctx, &child, &mut self.stamps, terminal)
                            && std::fs::symlink_metadata(self.ctx.join(&referent))
                                .is_ok_and(|meta| meta.is_dir())
                        {
                            parents
                                .entry(referent.clone())
                                .or_default()
                                .push(dir.clone());
                            pending.push(referent);
                        }
                    }
                }
            }
        }
        // No node in this reachable graph can reach a relative link. Cache
        // all of them, but never cache a partial negative result from a cycle.
        for dir in visited {
            self.route_sensitive.insert(dir, false);
        }
        Ok(false)
    }

    /// Every reverse-reachable parent has a proven path to a relative link.
    /// Cache the whole proof, not just the scan root, so routed descent does
    /// not rescan each suffix of a deep directory chain.
    fn cache_sensitive_routes(&mut self, dir: PathBuf, parents: &HashMap<PathBuf, Vec<PathBuf>>) {
        let mut pending = vec![dir];
        let mut visited = HashSet::new();
        while let Some(dir) = pending.pop() {
            if !visited.insert(dir.clone()) {
                continue;
            }
            self.route_sensitive.insert(dir.clone(), true);
            if let Some(parents) = parents.get(&dir) {
                pending.extend(parents.iter().cloned());
            }
        }
    }

    /// Walk a directory by the name COPY used, retaining that route for nested
    /// relative links. `physical` tracks the corresponding directory without
    /// aliases so both interpretations of a nested link are keyed.
    fn dir_routed(&mut self, rel: &Path, physical: &Path) -> Result<blake3::Hash> {
        if !self.is_route_sensitive(physical)? {
            return Ok(self
                .referent(physical.to_path_buf())?
                .map(|(_, digest)| digest)
                .unwrap_or(NO_CONTENT));
        }
        let key = (rel.to_path_buf(), physical.to_path_buf());
        if let Some(digest) = self.routed_done.get(&key) {
            return Ok(*digest);
        }
        // Different written routes can select different relative referents.
        // A branching symlink DAG can therefore have exponentially many
        // semantic routes. Refuse it rather than hang or silently omit inputs.
        const MAX_ROUTES: usize = 512;
        if self.routed_physical.contains(physical) && self.extra_directory_routes >= MAX_ROUTES {
            let path = self.ctx.join(physical);
            return Err(std::io::Error::other("too many symlink directory routes"))
                .path_ctx("hash", &path);
        }
        if !self.active.insert(physical.to_path_buf()) {
            return Ok(NO_CONTENT);
        }
        // Always read through the context-rooted physical path. The lexical
        // name is only for resolving relative targets inside the directory.
        let result = self.dir_entries(rel, Some(physical));
        self.active.remove(physical);
        let digest = result?;
        if !self.routed_physical.insert(physical.to_path_buf()) {
            self.extra_directory_routes += 1;
        }
        self.routed_done.insert(key, digest);
        Ok(digest)
    }

    fn dir_entries(&mut self, rel: &Path, physical: Option<&Path>) -> Result<blake3::Hash> {
        #[cfg(test)]
        {
            *self.dir_reads.entry(rel.to_path_buf()).or_default() += 1;
        }
        let path = self.ctx.join(physical.unwrap_or(rel));
        let mut names = std::fs::read_dir(&path)
            .and_then(|entries| {
                entries
                    .map(|entry| entry.map(|entry| entry.file_name()))
                    .collect::<std::io::Result<Vec<_>>>()
            })
            .path_ctx("read", &path)?;
        names.sort_unstable();

        let mut hasher = blake3::Hasher::new();
        for name in names {
            let child = rel.join(&name);
            let physical_child = physical.map(|p| p.join(&name));
            let path = self.ctx.join(physical_child.as_deref().unwrap_or(&child));
            let meta = std::fs::symlink_metadata(&path).path_ctx("stat", &path)?;
            let digest = self.entry_routed(&child, &meta, physical_child.as_deref())?;
            update_record(&mut hasher, name.as_bytes(), meta.mode(), &digest);
        }
        Ok(hasher.finalize())
    }

    /// The symlink `ctx/rel`: its text, as `COPY .` keeps it, then the mode
    /// and digest of what `COPY <link>` copies in its place, if anything.
    fn link(&mut self, rel: &Path) -> Result<blake3::Hash> {
        self.link_routed(rel, None)
    }

    fn entry_routed(
        &mut self,
        rel: &Path,
        meta: &std::fs::Metadata,
        physical: Option<&Path>,
    ) -> Result<blake3::Hash> {
        let Some(physical) = physical else {
            return self.entry(rel, meta);
        };
        self.stamps.record(&self.ctx.join(physical), meta);
        if meta.is_dir() {
            self.dir_routed(rel, physical)
        } else if meta.file_type().is_symlink() {
            self.link_routed(rel, Some(physical))
        } else if meta.is_file() {
            // A referent does not participate in admitted hard-link topology.
            if let Some((stamp, digest)) = self.done.get(physical)
                && *stamp == Stamp::of(meta)
            {
                return Ok(*digest);
            }
            #[cfg(test)]
            {
                *self.file_reads.entry(physical.to_path_buf()).or_default() += 1;
            }
            let digest = hash_file(&self.ctx.join(physical))?;
            self.done
                .insert(physical.to_path_buf(), (Stamp::of(meta), digest));
            Ok(digest)
        } else {
            Ok(NO_CONTENT)
        }
    }

    /// The symlink written as `rel`, read from `physical` when a directory alias
    /// routed the walk there (`None` when `rel` is also where it lives).
    ///
    /// A routed link has two referents: the lexical one `COPY` reads, resolved
    /// from the written route, and the physical one a walk without the alias
    /// would read. Each is a slot of the digest, framed by its tag and whether
    /// it exists, so equal referents in different places, or only one of them
    /// existing, never produce the same bytes. A link met in place has one
    /// terminal referent and nothing to confuse it with, so it keeps its
    /// unframed record. If intermediate traversal selects another directory,
    /// a domain-separated record also covers that directory under `rel`.
    fn link_routed(&mut self, rel: &Path, physical: Option<&Path>) -> Result<blake3::Hash> {
        let path = self.ctx.join(physical.unwrap_or(rel));
        let target = std::fs::read_link(&path).path_ctx("read", &path)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(target.as_os_str().as_bytes());
        hasher.update(b"\0");
        if !self.follow_links {
            return Ok(hasher.finalize());
        }
        let lexical = 'slot: {
            let resolved = if physical.is_some() {
                resolve_written_target(self.ctx, rel, &target, &mut self.stamps)
            } else {
                resolve_in_context(self.ctx, rel, &mut self.stamps)
            };
            let Some(referent) = resolved else {
                break 'slot None;
            };
            self.referent_routed(referent.clone(), rel)?
                .map(|(mode, digest)| (referent, mode, digest))
        };
        if let Some(physical) = physical {
            self.update_slot(&mut hasher, b'L', lexical.as_ref())?;
            let physical = 'slot: {
                // Where the alias leads nowhere new, the lexical slot is all there is.
                if physical == rel {
                    break 'slot None;
                }
                let Some(referent) = resolve_in_context(self.ctx, physical, &mut self.stamps)
                else {
                    break 'slot None;
                };
                self.referent(referent.clone())?
                    .map(|(mode, digest)| (referent, mode, digest))
            };
            self.update_slot(&mut hasher, b'P', physical.as_ref())?;
        } else if let Some(lexical) = &lexical {
            self.update_referent(&mut hasher, lexical, false)?;
        }

        // COPY can also name a child beneath this link. In that case all
        // links in its target are intermediate: follow them before `..`,
        // rather than cleaning the terminal target. Read via the physical
        // path (never a host alias), but retain COPY's route for nested links.
        let intermediate =
            resolve_context_path(self.ctx, physical.unwrap_or(rel), &mut self.stamps, false);
        if let Some(referent) = intermediate
            && lexical
                .as_ref()
                .is_none_or(|(path, _, _)| *path != referent)
            && std::fs::symlink_metadata(self.ctx.join(&referent)).is_ok_and(|meta| meta.is_dir())
        {
            // Preserve ordinary-link keys; separate the expanded record's
            // domain so it cannot be confused with an old unframed record.
            let terminal = hasher.finalize();
            let mut expanded = blake3::Hasher::new_derive_key("outrig intermediate directory link");
            expanded.update(terminal.as_bytes());
            let referent_path = self.ctx.join(&referent);
            let result = (|| {
                let Some((mode, digest)) = self.referent_routed(referent.clone(), rel)? else {
                    return Ok(false);
                };
                self.update_slot(&mut expanded, b'I', Some(&(referent, mode, digest)))?;
                Ok(true)
            })();
            match result {
                Ok(true) => return Ok(expanded.finalize()),
                Ok(false) => return Ok(terminal),
                Err(OutrigError::Path { source, .. })
                    if source.kind() == ErrorKind::PermissionDenied
                        && std::fs::symlink_metadata(referent_path.join("."))
                            .is_err_and(|err| err.kind() == ErrorKind::PermissionDenied) =>
                {
                    // A terminal-only COPY need not read this directory. Only
                    // accommodate an unsearchable root: a searchable directory
                    // can expose named children even when listing it (or walking
                    // a descendant) fails. Its incomplete digest cannot be reused.
                    // Looking up `.` tests search permission, including ACLs,
                    // rather than inferring it from mode bits. The root is stamped,
                    // and a separate domain distinguishes it from readable trees.
                    let mut inaccessible = blake3::Hasher::new_derive_key(
                        "outrig inaccessible intermediate directory link",
                    );
                    inaccessible.update(terminal.as_bytes());
                    return Ok(inaccessible.finalize());
                }
                Err(err) => return Err(err),
            }
        }
        Ok(hasher.finalize())
    }

    /// One slot of a routed link's digest: its `tag`, whether a referent was
    /// found, and the referent. Every part has a fixed width or a flag
    /// announcing it, so no two distinct slot contents share a byte string.
    fn update_slot(
        &mut self,
        hasher: &mut blake3::Hasher,
        tag: u8,
        referent: Option<&Referent>,
    ) -> Result<()> {
        hasher.update(&[tag, u8::from(referent.is_some())]);
        if let Some(referent) = referent {
            self.update_referent(hasher, referent, true)?;
        }
        Ok(())
    }

    /// What a link's referent adds to its digest: mode, content digest, and the
    /// hard-link topology under it, if any. `flagged` also says whether the
    /// topology follows, for a record that something else is written after.
    fn update_referent(
        &mut self,
        hasher: &mut blake3::Hasher,
        (referent, mode, digest): &Referent,
        flagged: bool,
    ) -> Result<()> {
        hasher.update(&mode.to_le_bytes());
        hasher.update(digest.as_bytes());
        let topology = self.referent_topology(referent)?;
        if flagged {
            hasher.update(&[u8::from(topology.is_some())]);
        }
        if let Some(topology) = topology {
            hasher.update(topology.as_bytes());
        }
        Ok(())
    }

    /// Key hard links within a copied directory independently of both the
    /// admitted context and other referents. A partner outside this directory
    /// contributes nothing. Nested symlinks key their own referents in `link`.
    fn referent_topology(&mut self, rel: &Path) -> Result<Option<blake3::Hash>> {
        let mut links = HardLinks::new();
        let mut hasher = blake3::Hasher::new_derive_key("outrig build context referent hard links");
        let mut linked = false;
        for (path, identity) in self.referent_files(rel)? {
            if let Some(first) = earlier_link(&mut links, &path, identity) {
                update_record(
                    &mut hasher,
                    path.as_os_str().as_bytes(),
                    0,
                    &hard_link_digest(&first),
                );
                linked = true;
            }
        }
        Ok(linked.then(|| hasher.finalize()))
    }

    /// Collect only metadata: rereading file bytes would defeat `done`, and
    /// reusing a subtree's topology digest would miss links across its boundary.
    /// Cache summaries so overlapping ancestor referents stat each tree once.
    fn referent_files(&mut self, rel: &Path) -> Result<LinkedFiles> {
        if let Some(files) = self.referent_files.get(rel) {
            return Ok(files.clone());
        }
        let path = self.ctx.join(rel);
        let meta = std::fs::symlink_metadata(&path).path_ctx("stat", &path)?;
        // Never replace the content walk's earlier stamp with a newer one.
        self.stamps
            .walked
            .entry(path.clone())
            .or_insert_with(|| Stamp::of(&meta));
        let mut files = Vec::new();
        if meta.is_file() && meta.nlink() > 1 {
            files.push((rel.to_path_buf(), (meta.dev(), meta.ino())));
        } else if meta.is_dir() {
            let mut names = std::fs::read_dir(&path)
                .and_then(|entries| {
                    entries
                        .map(|entry| entry.map(|entry| entry.file_name()))
                        .collect::<std::io::Result<Vec<_>>>()
                })
                .path_ctx("read", &path)?;
            names.sort_unstable();
            for name in names {
                files.extend(self.referent_files(&rel.join(name))?);
            }
        }
        self.referent_files.insert(rel.to_path_buf(), files.clone());
        Ok(files)
    }

    fn referent_routed(
        &mut self,
        rel: PathBuf,
        route: &Path,
    ) -> Result<Option<(u32, blake3::Hash)>> {
        if rel == route {
            return self.referent(rel);
        }
        let Ok(meta) = std::fs::symlink_metadata(self.ctx.join(&rel)) else {
            return Ok(None);
        };
        if !meta.is_dir() {
            return self.referent(rel);
        }
        self.stamps.record(&self.ctx.join(&rel), &meta);
        // Referent walks must not consume slots from the admitted git walk.
        let links = self.hard_links.take();
        let digest = self.dir_routed(route, &rel);
        self.hard_links = links;
        Ok(Some((meta.mode(), digest?)))
    }

    /// Mode and digest of `ctx/rel`, which a link resolved to. `None` when
    /// nothing is there, or when it is still being hashed -- a loop.
    fn referent(&mut self, rel: PathBuf) -> Result<Option<(u32, blake3::Hash)>> {
        if self.active.contains(&rel) {
            return Ok(None);
        }
        let Ok(meta) = std::fs::symlink_metadata(self.ctx.join(&rel)) else {
            return Ok(None);
        };
        if let Some((stamp, digest)) = self.done.get(&rel)
            && *stamp == Stamp::of(&meta)
        {
            return Ok(Some((stamp.mode, *digest)));
        }
        // Directories register themselves, including on ordinary descent.
        if !meta.is_dir() {
            self.active.insert(rel.clone());
        }
        // A referent is not another entry in COPY .; it must neither consume
        // a first-link slot nor be keyed as a later link to itself.
        let links = self.hard_links.take();
        let digest = self.entry(&rel, &meta);
        self.hard_links = links;
        self.active.remove(&rel);
        let digest = digest?;
        self.done.insert(rel, (Stamp::of(&meta), digest));
        Ok(Some((meta.mode(), digest)))
    }
}

/// Inodes are used only to recognize a pair, never hashed: independent
/// checkouts with the same topology must have the same key.
type HardLinks = HashMap<(u64, u64), PathBuf>;

/// Paths and identities of multiply linked regular files in a referent tree.
type LinkedFiles = Vec<(PathBuf, (u64, u64))>;

/// What a link resolved to: its context-relative path, mode, and digest.
type Referent = (PathBuf, u32, blake3::Hash);

fn earlier_link(links: &mut HardLinks, rel: &Path, identity: (u64, u64)) -> Option<PathBuf> {
    match links.entry(identity) {
        Entry::Occupied(first) => Some(first.get().clone()),
        Entry::Vacant(slot) => {
            slot.insert(rel.to_path_buf());
            None
        }
    }
}

/// What a later hard link to a file contributes in place of its bytes: the
/// context-relative path of the first link, which the key already hashes the
/// bytes of. The derive-key domain keeps it from ever matching a file's
/// content hash, whatever the file holds.
fn hard_link_digest(first: &Path) -> blake3::Hash {
    blake3::Hasher::new_derive_key("outrig build context hard link")
        .update(first.as_os_str().as_bytes())
        .finalize()
}

fn hash_file(path: &Path) -> Result<blake3::Hash> {
    let file = std::fs::File::open(path).path_ctx("open", path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file).path_ctx("read", path)?;
    Ok(hasher.finalize())
}

/// Resolve the symlink at `ctx/rel` to a path relative to `ctx`, as buildah
/// resolves a `COPY` source. Terminal link targets are cleaned lexically
/// (with `ctx` as `/`); links encountered in intermediate components are
/// followed before applying `..`, like kernel path traversal. Keep the
/// textual path too: a terminal link's relative target is joined to its
/// textual parent, not the physical parent reached through intermediate links.
/// Each traversed link and real directory is recorded in `stamps`, even under
/// ignored directories. `None` past a per-lookup link limit or a terminal
/// link cycle limit.
fn resolve_in_context(ctx: &Path, rel: &Path, stamps: &mut Stamps) -> Option<PathBuf> {
    resolve_context_path(ctx, rel, stamps, true)
}

/// With `terminal_source` false, resolve a directory prefix of a COPY source:
/// even its last link is intermediate, since a child component follows it.
fn resolve_context_path(
    ctx: &Path,
    rel: &Path,
    stamps: &mut Stamps,
    terminal_source: bool,
) -> Option<PathBuf> {
    // buildah's maxLoopsFollowed.
    const MAX_LINKS: usize = 64;
    // Still to walk, next component last. Intermediate link targets keep
    // their parents until they have been physically resolved.
    let push = |pending: &mut Vec<OsString>, path: &Path| {
        pending.extend(path.components().rev().map(|c| c.as_os_str().to_owned()));
    };

    let mut pending = Vec::new();
    let mut textual = clean_lexically(rel);
    push(&mut pending, &textual);
    let mut resolved = PathBuf::new();
    let mut first_source = true;
    // Each Get lookup starts a fresh intermediate-link budget. Terminal
    // dereferences can restart that lookup, but need their own cycle bound.
    let mut lookup_links = 0;
    let mut terminal_links = 0;
    while let Some(name) = pending.pop() {
        match Path::new(&name).components().next() {
            Some(Component::CurDir) | None => continue,
            Some(Component::ParentDir) => {
                resolved.pop();
                continue;
            }
            // An absolute link target starts again at the context root.
            Some(Component::RootDir) => {
                resolved.clear();
                continue;
            }
            _ => {}
        }
        let next = resolved.join(&name);
        let path = ctx.join(&next);
        let Ok(target) = std::fs::read_link(&path) else {
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                stamps.record(&path, &meta);
            }
            resolved = next;
            continue;
        };
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            stamps.record(&path, &meta);
        }
        lookup_links += 1;
        if lookup_links > MAX_LINKS {
            return None;
        }
        if terminal_source && first_source && pending.is_empty() {
            first_source = false;
            terminal_links += 1;
            if terminal_links > MAX_LINKS {
                return None;
            }
            lookup_links = 0;
            // Clean the source link relative to its written parent, even when
            // an intermediate directory link changed its physical parent.
            // Keep that textual route separate from the physical traversal.
            let target = clean_lexically(&textual.parent().unwrap_or(Path::new("")).join(target));
            textual = target.clone();
            for suffix in pending.iter().rev() {
                textual.push(suffix);
            }
            push(&mut pending, &target);
            resolved.clear();
        } else if terminal_source && pending.is_empty() {
            terminal_links += 1;
            if terminal_links > MAX_LINKS {
                return None;
            }
            lookup_links = 0;
            // Get cleans terminal targets relative to the *textual* parent,
            // even if an earlier intermediate link changed the physical one.
            textual = clean_lexically(&textual.parent().unwrap_or(Path::new("")).join(target));
            push(&mut pending, &textual);
            resolved.clear();
        } else {
            // An intermediate link is followed before the next component;
            // its physical parent changes, but the written route does not.
            push(&mut pending, &target);
        }
    }
    Some(resolved)
}

/// Resolve a link whose bytes were read through a physical directory route.
/// Clean relative to the written parent before any further context lookup.
fn resolve_written_target(
    ctx: &Path,
    rel: &Path,
    target: &Path,
    stamps: &mut Stamps,
) -> Option<PathBuf> {
    let written = clean_lexically(&rel.parent().unwrap_or(Path::new("")).join(target));
    resolve_in_context(ctx, &written, stamps)
}

/// `path`'s names alone, each `..` cancelling the one before it and none
/// climbing above the start. A leading `/` is dropped: the caller's root is
/// the context.
fn clean_lexically(path: &Path) -> PathBuf {
    let mut cleaned = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                cleaned.pop();
            }
            Component::Normal(name) => cleaned.push(name),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    cleaned
}

/// Key a context that is not in a git repository: every file and directory in
/// it, by [`TreeHasher::whole`], since there is no ignore rule to narrow the
/// set and no listing but the filesystem's own. A symlink counts by its text
/// and a hard link by the first link to the same file, as the `tar` stream this
/// replaced had them. Runs in process rather than shelling out to `tar`, so
/// building from a non-git context no longer needs `tar` on the host at all,
/// GNU or otherwise -- the prior `--sort=name` flag needed GNU tar 1.28+, which
/// a minimal distro image's busybox `tar` does not implement -- and a read
/// failure now comes back as the `OutrigError::Path` that named it, not a bare
/// `tar` exit code with nothing in its stderr.
async fn hash_non_git_context(
    ctx: &Path,
    hasher: &mut blake3::Hasher,
    stamps: &mut Stamps,
) -> Result<()> {
    let root = tokio::fs::symlink_metadata(ctx)
        .await
        .path_ctx("stat", ctx)?;
    let digest = hash_whole_tree(ctx, Path::new(""), stamps, &mut HashMap::new()).await?;
    update_record(hasher, b"", root.mode(), &digest);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config::EnvValue;

    #[test]
    fn launch_metadata_keeps_command_and_architecture_together() {
        let metadata = parse_launch_metadata(
            "server:latest",
            r#"{"Architecture":"arm64","Config":{"Entrypoint":["node"],"Cmd":["/app/server.js"]}}"#,
        )
        .unwrap();
        assert_eq!(metadata.architecture.as_deref(), Some("arm64"));
        assert_eq!(metadata.config.entrypoint.unwrap(), ["node"]);
        assert_eq!(metadata.config.cmd.unwrap(), ["/app/server.js"]);
        for text in [
            r#"{"Config":{}}"#,
            r#"{"Architecture":null,"Config":{"Entrypoint":null,"Cmd":null}}"#,
        ] {
            let metadata = parse_launch_metadata("empty", text).unwrap();
            assert!(metadata.architecture.is_none());
            assert!(metadata.config.entrypoint.unwrap_or_default().is_empty());
            assert!(metadata.config.cmd.unwrap_or_default().is_empty());
        }
        let err = parse_launch_metadata("bad-image", "not JSON")
            .err()
            .unwrap();
        assert!(err.to_string().contains("podman image inspect bad-image"));
    }

    #[test]
    fn image_architecture_diagnostics_name_both_architectures_and_payload() {
        use crate::container::enter::arch;
        use crate::process::process_tests::with_captured_tracing_at;

        for architecture in ["amd64", "arm64", "riscv64", "", arch::TARGET_ARCH] {
            for payload in ["outrig-enter", "Python"] {
                let metadata = LaunchMetadata {
                    architecture: Some(architecture.into()),
                    config: LaunchConfig {
                        entrypoint: None,
                        cmd: None,
                    },
                };
                let ((), captured) = with_captured_tracing_at(tracing::Level::WARN, async {
                    warn_image_architecture("server:latest", &metadata, payload);
                });
                if arch::mismatches_target(architecture) {
                    assert!(
                        captured
                            .contains(&format!("image server:latest architecture {architecture}"))
                    );
                    assert!(captured.contains(&format!(
                        "embedded {payload} architecture {}",
                        arch::TARGET_ARCH
                    )));
                    assert!(captured.contains("continuing without changing the image platform"));
                } else {
                    assert!(captured.is_empty(), "{captured}");
                }
            }
        }
        let metadata = parse_launch_metadata("old-image", r#"{"Config":{}}"#).unwrap();
        let ((), captured) = with_captured_tracing_at(tracing::Level::WARN, async {
            warn_image_architecture("old-image", &metadata, "Python");
        });
        assert!(captured.is_empty(), "{captured}");
    }

    #[test]
    fn idle_inspection_keeps_entrypoint_and_immutable_id_together() {
        let tag = ImageTag::new("local:changing");
        for entrypoint in [
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!(["/setup.sh"]),
        ] {
            let id = "a".repeat(64);
            let text = serde_json::json!({"Id": id, "Entrypoint": entrypoint}).to_string();
            let (read_id, read_entrypoint) = parse_idle_image(&tag, &text).unwrap();
            assert_eq!(read_id.as_str(), id);
            assert_eq!(
                read_entrypoint,
                if entrypoint.is_null() {
                    Vec::<String>::new()
                } else {
                    serde_json::from_value(entrypoint).unwrap()
                }
            );
        }
        for id in ["", "local:changing", "abc123"] {
            let text = serde_json::json!({"Id": id, "Entrypoint": null}).to_string();
            let error = parse_idle_image(&tag, &text).unwrap_err().to_string();
            assert!(error.contains("immutable image id"), "{error}");
            assert!(error.contains(tag.as_str()), "{error}");
        }
        assert!(parse_idle_image(&tag, "{}").is_err());
        assert!(parse_idle_image(&tag, "not json").is_err());
    }

    /// An image id is taken only from output that is one. Anything else --
    /// a tag, a short id, an error podman printed -- is `None`, because the
    /// caller's only alternative is the tag whose moving is the whole reason
    /// the id is being asked for. Accepting a token would put that pointer
    /// back on the path, under a type that says it cannot be there. The same
    /// argument the container's `engine_id` makes about a container selector.
    #[test]
    fn an_image_id_is_taken_only_from_output_that_is_one() {
        let digest = "c1a1b4b8ff0d48b4e2ee1dd5c6cf5f0e0ac0bd0a7a8a4d1c5b7e8f90a1b2c3d4";
        assert_eq!(digest.len(), IMAGE_DIGEST_LEN);
        // What podman's `{{.Image}}` prints, and the prefixed spelling podman
        // also accepts where it takes an image.
        assert_eq!(image_id(digest).as_ref().map(ImageId::as_str), Some(digest));
        let prefixed = format!("sha256:{digest}");
        assert_eq!(
            image_id(&format!("{prefixed}\n"))
                .as_ref()
                .map(ImageId::as_str),
            Some(prefixed.as_str()),
            "the prefix is kept: it is part of what podman is handed"
        );

        for not_an_id in [
            // Nothing at all: a container that is gone inspects to this.
            String::new(),
            "   \n".to_string(),
            // A tag. This is the one the fallback would have reached for.
            "registry.example/x:latest".to_string(),
            "<none>".to_string(),
            // A short id, which podman would resolve -- and which is why it is
            // not accepted as an identity here.
            digest[..12].to_string(),
            // Right length, wrong alphabet, and the uppercase spelling of a
            // digest that is written lowercase everywhere podman prints one.
            "z".repeat(IMAGE_DIGEST_LEN),
            digest.to_uppercase(),
            // Right shape, but two of them.
            format!("{digest} {digest}"),
        ] {
            assert_eq!(image_id(&not_an_id), None, "not an id: {not_an_id:?}");
        }
    }

    /// The issue #355 shape: a sidecar's raw ref that is not local was blamed
    /// on `--image`, and the error never named the command that fixes it.
    #[test]
    fn a_missing_local_image_names_its_requester_and_the_pull() {
        let tag = ImageTag::new("ghcr.io/example/mcp-tools:1");

        let message = local_image_missing(Some("[sidecars.tools]"), &tag);
        assert!(
            message.starts_with(
                "image \"ghcr.io/example/mcp-tools:1\" (from [sidecars.tools]) is not an \
                 [images.<name>]"
            ),
            "{message}"
        );
        assert!(
            message.contains("`podman pull ghcr.io/example/mcp-tools:1`"),
            "{message}"
        );
        assert!(!message.contains("--image"), "{message}");

        let anonymous = local_image_missing(None, &tag);
        assert!(!anonymous.contains("(from"), "{anonymous}");
        assert!(anonymous.contains("`podman pull "), "{anonymous}");
    }

    /// The pull advice is copied into a shell, and a ref is any nonblank
    /// string: one with a command substitution or an apostrophe must stay a
    /// single quoted argument, not code.
    #[test]
    fn the_pull_advice_keeps_a_hostile_ref_one_literal_argument() {
        let substitution =
            local_image_missing(None, &ImageTag::new("missing$(printf marker >&2):1"));
        assert!(
            substitution.contains("`podman pull 'missing$(printf marker >&2):1'`"),
            "{substitution}"
        );

        let apostrophe = local_image_missing(None, &ImageTag::new("it's:1"));
        assert!(
            apostrophe.contains("`podman pull 'it'\\''s:1'`"),
            "{apostrophe}"
        );

        let plain = local_image_missing(None, &ImageTag::new("ghcr.io/example/mcp-tools:1"));
        assert!(
            plain.contains("`podman pull ghcr.io/example/mcp-tools:1`"),
            "a ref of safe bytes stays bare: {plain}"
        );
    }

    /// The issue #324 shape: a token in a build-arg must not be on buildah's
    /// command line, where `ps` reads it, nor in anything a failure prints.
    #[test]
    fn build_image_cmd_passes_a_referenced_build_arg_by_name() {
        let cfg = ImageConfig::from_dockerfile("Dockerfile", ".");
        let resolved = BTreeMap::from([
            (
                "GH_TOKEN".to_string(),
                ResolvedEnvValue::resolve_with(
                    EnvValue::from_raw("Bearer ${GITHUB_TOKEN}".into()).unwrap(),
                    &|_: &str| Some("secret-token".to_string()),
                )
                .unwrap(),
            ),
            (
                "NODE_VERSION".to_string(),
                ResolvedEnvValue::assume(EnvValue::Literal("20".to_string()), "20"),
            ),
        ]);

        let cmd = build_image_cmd(
            &cfg,
            Path::new("/repo"),
            &ImageTag::new("outrig-cache:test"),
            false,
            &resolved,
        );

        let argv = cmd.exec_args();
        for expected in ["--build-arg", "GH_TOKEN", "NODE_VERSION=20"] {
            assert!(
                argv.contains(&OsString::from(expected)),
                "{expected}: {argv:?}"
            );
        }
        assert!(
            argv.iter()
                .all(|arg| !arg.to_string_lossy().contains("secret-token")),
            "the value is not on the command line: {argv:?}"
        );
        assert_eq!(
            cmd.hidden_env(),
            [("GH_TOKEN".to_string(), "Bearer secret-token".to_string())]
        );
        let rendered = cmd.render();
        assert!(
            rendered.contains("'GH_TOKEN=Bearer ${GITHUB_TOKEN}'"),
            "{rendered}"
        );
        assert!(rendered.contains("NODE_VERSION=20"), "{rendered}");
        assert!(!rendered.contains("secret-token"), "{rendered}");
    }

    #[test]
    fn docker_transport_ref_accepts_plain_and_docker_refs() {
        assert_eq!(
            docker_transport_ref("quay.io/acme/rust-dev:latest").expect("plain ref"),
            "docker://quay.io/acme/rust-dev:latest"
        );
        assert_eq!(
            docker_transport_ref("docker://quay.io/acme/rust-dev@sha256:abc").expect("docker ref"),
            "docker://quay.io/acme/rust-dev@sha256:abc"
        );
        assert_eq!(
            docker_transport_ref("localhost:5000/acme/rust-dev:latest").expect("port ref"),
            "docker://localhost:5000/acme/rust-dev:latest"
        );
        assert_eq!(
            docker_transport_ref("oci:latest").expect("short image tag"),
            "docker://oci:latest"
        );
    }

    #[test]
    fn docker_transport_ref_rejects_empty_and_non_registry_refs() {
        for image_ref in [
            "",
            "   ",
            "docker://",
            "oci:/tmp/layout:latest",
            "dir:/tmp/image",
            "docker-daemon:busybox:latest",
            "http://registry.example.com/image:latest",
        ] {
            let err = docker_transport_ref(image_ref).expect_err("ref should be rejected");
            assert!(matches!(err, OutrigError::Configuration(_)));
        }
    }

    #[test]
    fn labels_from_skopeo_inspect_reads_labels_map() {
        let labels = labels_from_skopeo_inspect(
            "docker://example.com/acme/rust-dev:latest",
            br#"{
                "Name": "example.com/acme/rust-dev",
                "Labels": {
                    "org.opencontainers.image.description": "Rust tooling",
                    "org.outrig.mcp": "{\"fs\":[\"mcp-server-filesystem\",\"/workspace\"]}"
                }
            }"#,
        )
        .expect("labels parse");

        assert_eq!(
            labels["org.opencontainers.image.description"],
            "Rust tooling"
        );
        assert_eq!(
            labels["org.outrig.mcp"],
            r#"{"fs":["mcp-server-filesystem","/workspace"]}"#
        );
    }

    #[test]
    fn labels_from_skopeo_inspect_allows_null_or_missing_labels() {
        assert!(
            labels_from_skopeo_inspect("docker://example.com/plain:latest", br#"{"Labels":null}"#)
                .expect("null labels parse")
                .is_empty()
        );
        assert!(
            labels_from_skopeo_inspect("docker://example.com/plain:latest", br#"{"Name":"plain"}"#)
                .expect("missing labels parse")
                .is_empty()
        );
    }

    #[test]
    fn labels_from_skopeo_inspect_rejects_invalid_json() {
        let err =
            labels_from_skopeo_inspect("docker://example.com/plain:latest", br#"{"Labels": "#)
                .expect_err("invalid JSON must fail");

        assert!(matches!(err, OutrigError::Configuration(_)));
        assert!(
            err.to_string().contains("invalid inspect JSON"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_env_json_reads_key_value_entries() {
        let env = parse_env_json(
            &ImageTag::new("outrig-cache:test"),
            r#"["PATH=/usr/local/bin:/usr/bin","RUSTFLAGS=--cfg=tokio_unstable","EMPTY="]"#,
        )
        .expect("env parse");

        assert_eq!(env["PATH"], "/usr/local/bin:/usr/bin");
        // Split on the first `=` only: the value keeps its own.
        assert_eq!(env["RUSTFLAGS"], "--cfg=tokio_unstable");
        assert_eq!(env["EMPTY"], "");
        assert_eq!(env.len(), 3);
    }

    #[test]
    fn parse_env_json_skips_an_entry_with_no_equals() {
        let env = parse_env_json(
            &ImageTag::new("outrig-cache:test"),
            r#"["PATH=/usr/bin","BARE_NAME"]"#,
        )
        .expect("env parse");

        assert_eq!(env["PATH"], "/usr/bin");
        assert!(!env.contains_key("BARE_NAME"), "got: {env:?}");
        assert_eq!(env.len(), 1);
    }

    #[test]
    fn parse_env_json_takes_the_last_of_a_repeated_key() {
        let env = parse_env_json(
            &ImageTag::new("outrig-cache:test"),
            r#"["PATH=/first","PATH=/second"]"#,
        )
        .expect("env parse");

        assert_eq!(env["PATH"], "/second");
    }

    #[test]
    fn parse_env_json_allows_null_or_empty_output() {
        let tag = ImageTag::new("outrig-cache:test");

        assert!(
            parse_env_json(&tag, "null\n")
                .expect("null env parse")
                .is_empty()
        );
        assert!(
            parse_env_json(&tag, "[]")
                .expect("empty env parse")
                .is_empty()
        );
        assert!(
            parse_env_json(&tag, "")
                .expect("empty output parse")
                .is_empty()
        );
    }

    #[test]
    fn parse_env_json_rejects_invalid_json() {
        let err = parse_env_json(&ImageTag::new("outrig-cache:test"), r#"["PATH=/usr/bin""#)
            .expect_err("invalid JSON must fail");

        assert!(matches!(err, OutrigError::Configuration(_)));
        assert!(err.to_string().contains("invalid env JSON"), "got: {err}");
        assert!(err.to_string().contains("outrig-cache:test"), "got: {err}");
    }

    /// A removal discharges its guard only by working or by finding nothing
    /// there. The absent answers are buildah 1.33.7's own text, exit 125 and
    /// all -- the code every other failure exits with too.
    #[test]
    fn a_removal_is_discharged_only_by_success_or_a_known_absence() {
        use std::os::unix::process::ExitStatusExt;

        let output = |code: i32, stderr: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };

        assert!(left_nothing(&output(0, ""), "image not known"));
        assert!(left_nothing(
            &output(
                125,
                "Error: 1 error occurred:\n\t* repo:outrig-tmp-1-ab-key: image not known\n\n"
            ),
            "image not known"
        ));
        assert!(left_nothing(
            &output(
                125,
                "Error: removing container \"outrig-label-1-2\": container not known\n"
            ),
            "container not known"
        ));

        // Refusals that leave the target where it was.
        assert!(!left_nothing(
            &output(
                125,
                "Error: 1 error occurred:\n\t* image used by 5e1f: image is in use by a container\n"
            ),
            "image not known"
        ));
        assert!(!left_nothing(
            &output(
                125,
                "Error: removing outrig-label-1-2: database is locked\n"
            ),
            "container not known"
        ));
        // Each removal is read against its own sentinel only.
        assert!(!left_nothing(
            &output(125, "Error: container not known\n"),
            "image not known"
        ));
    }

    /// A commit is tried again only for the one failure another build can have
    /// caused and the next attempt clears (#728). The text is buildah 1.33.7's,
    /// as reported in that issue.
    #[test]
    fn only_a_lost_layer_is_worth_committing_again() {
        let failed = |stderr: &str| OutrigError::Process {
            program: "buildah",
            argv: vec!["commit".into()],
            exit_code: Some(125),
            stderr_tail: stderr.to_string(),
        };

        assert!(lost_a_layer(&failed(
            "Error: committing container \"outrig-label-35737-1324\" to \"coding:6712514987ad80b5\": \
             copying layers and metadata for container \"73c77c04\": committing the finished \
             image: creating image \"6c522665\": layer not known\n"
        )));

        // Anything else is the caller's to see on the first attempt.
        assert!(!lost_a_layer(&failed(
            "Error: committing container \"outrig-label-35737-1324\": no space left on device\n"
        )));
        assert!(!lost_a_layer(&failed(
            "Error: 1 error occurred:\n\t* coding:671251: image not known\n\n"
        )));
        // A failure that never reached a process at all.
        assert!(!lost_a_layer(&OutrigError::Configuration(
            "layer not known".to_string()
        )));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_remote_image_labels_invokes_skopeo_inspect_no_tags() {
        let program = fake_skopeo(
            "if [ \"$1\" != inspect ] || [ \"$2\" != --no-tags ] || \
             [ \"$3\" != docker://example.com/acme/rust-dev:latest ]; then\n\
             echo bad argv: \"$@\" >&2\n\
             exit 42\n\
             fi\n\
             printf '%s' '{\"Labels\":{\"org.outrig.tags\":\"[\\\"remote\\\"]\"}}'\n",
        );

        let labels = read_labels_via_fake(program, "example.com/acme/rust-dev:latest")
            .await
            .expect("fake skopeo succeeds");

        assert_eq!(labels["org.outrig.tags"], r#"["remote"]"#);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_remote_image_labels_surfaces_registry_failures() {
        let program = fake_skopeo("echo registry auth required >&2\nexit 7\n");

        let err = read_labels_via_fake(program, "example.com/private:latest")
            .await
            .expect_err("fake skopeo failure must surface");

        let OutrigError::Process {
            exit_code,
            stderr_tail,
            ..
        } = err
        else {
            panic!("expected process error");
        };
        assert_eq!(exit_code, Some(7));
        assert!(stderr_tail.contains("registry auth required"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_remote_image_labels_reports_missing_skopeo() {
        let err = read_remote_image_labels_with_program(
            "__outrig_missing_skopeo_for_test__",
            "example.com/acme/rust-dev:latest",
        )
        .await
        .expect_err("missing binary must fail");

        assert!(matches!(err, OutrigError::Configuration(_)));
        assert!(err.to_string().contains("requires `skopeo`"), "got: {err}");
    }

    /// Run [`read_remote_image_labels_with_program`] against a `fake_skopeo`
    /// script, retrying on a transient `ETXTBSY` ("text file busy").
    ///
    /// Writing an executable and immediately exec-ing it races with other test
    /// threads: while we hold the freshly written file's write fd, an unrelated
    /// `Command` spawn elsewhere in the process can `fork()` and briefly inherit
    /// that fd, so our `execve` sees the file as still open for write. The
    /// condition clears in microseconds, so a short bounded retry is robust.
    /// (Production never writes the program it execs, so it cannot hit this.)
    async fn read_labels_via_fake(
        program: &'static str,
        image_ref: &str,
    ) -> Result<BTreeMap<String, String>> {
        for _ in 0..100 {
            match read_remote_image_labels_with_program(program, image_ref).await {
                Err(OutrigError::Spawn { source, .. })
                    if source.kind() == ErrorKind::ExecutableFileBusy =>
                {
                    // Yield so the racing thread can finish its exec and close the
                    // inherited write fd, clearing the busy file.
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                other => return other,
            }
        }
        panic!("fake skopeo stayed ETXTBSY across 100 attempts");
    }

    fn fake_skopeo(body: &str) -> &'static str {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("skopeo");
        let script = format!("#!/bin/sh\n{body}");
        std::fs::write(&path, script).expect("write fake skopeo");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod fake skopeo");
        let path = path.to_str().expect("utf-8 fake skopeo path").to_string();
        std::mem::forget(dir);
        Box::leak(path.into_boxed_str())
    }
}

#[cfg(test)]
#[path = "image_cache_tests.rs"]
mod image_cache_tests;

#[cfg(test)]
#[path = "build_args_env_value_tests.rs"]
mod build_args_env_value_tests;
