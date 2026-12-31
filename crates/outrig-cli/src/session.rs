//! SessionStore: layout under `<session-root>/<sid>/`.
//!
//! Two materialization modes, both produce the same on-disk record:
//!
//! - **Auto** (`create(.., None, ..)`): `<root>/<sid>/session.json` plus
//!   `<root>/<sid>/logs/`.
//! - **Explicit** (`create(.., Some(dir), ..)`): writes to `<dir>/session.json`
//!   directly and creates `<root>/<sid>` as a symlink to `<dir>` so
//!   `outrig ls` finds it uniformly. `<dir>` has to be empty or absent: from
//!   then on it is the session's.
//!
//! Either way the record is `session.json`, `logs/`, and -- for a session with
//! a `view = "primary"` sidecar -- `outrig-enter`. Removal deletes the whole
//! directory, which holds nothing that is not the session's.
//!
//! A record on disk does not mean a session is running, and `ended_at: None`
//! does not either -- a launch killed outright leaves one of those forever.
//! What says a session is live is [`SessionLock`]: the launching process
//! claims the session directory as it creates it and holds the claim until
//! the record is finalized, and `clean` and `discard` ask [`owner_is_live`]
//! before removing anything. See [`claim_owner`] for why that is a lock on
//! the directory and not a file in it.

use std::os::unix::fs::DirBuilderExt as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use nix::fcntl::{FcntlArg, fcntl};
use nix::libc;
use serde::{Deserialize, Serialize};

use crate::error::{CliError, Result};
use crate::paths::{default_session_root, report_config_warnings, resolve_global_config};
use outrig::config::Config;
use outrig::error::{IoPathExt, OutrigError};

const SESSION_JSON: &str = "session.json";
/// The session's log directory. Everything outrig logs for a session -- MCP
/// stderr, `network.jsonl`, transcripts -- goes under it.
pub(crate) const LOGS_DIR: &str = "logs";

/// How many ids [`SessionStore::create_fresh`] and [`SessionStore::claim_id`]
/// draw before they give up. Two launches in one second draw the same id once
/// in 2^32; a run of collisions is something holding the names, not chance
/// (#382).
pub const SESSION_ID_DRAWS: u32 = 8;

/// Stable, sortable session id. Format: `yyyymmddTHHMMSS-rrrrrrrr` (UTC, eight
/// hex digits of randomness; before #382 it was four, and sessions from then
/// keep those names). Lexicographic order matches chronological order modulo
/// collisions, so listings can sort by string.
///
/// Two sessions under one root cannot share an id because
/// [`SessionStore::create`] makes the directory of that name, which fails when
/// it exists. The randomness is what keeps a draw from colliding in the cases
/// that does not cover: two roots, which share podman's container names, and a
/// `--session-dir` launch, which fails at its link instead of drawing again.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

impl SessionId {
    pub fn new() -> Self {
        use jiff::ZonedDateTime;
        use rand::Rng;

        let ts = ZonedDateTime::now()
            .with_time_zone(jiff::tz::TimeZone::UTC)
            .strftime("%Y%m%dT%H%M%S");
        Self(format!("{ts}-{:08x}", rand::rng().next_u32()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The start time `name` encodes, when it has the shape [`SessionId::new`]
    /// gives, or gave before #382 with four hex digits: `None` for anything
    /// else, which is how a directory that is not a session's is told from
    /// one whose record is lost.
    pub fn started_at(name: &str) -> Option<SystemTime> {
        let (ts, rand) = name.split_once('-')?;
        if !matches!(rand.len(), 4 | 8) || !rand.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let civil = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", ts).ok()?;
        // `strptime` accepts short fields (`14190` for a second), so only the
        // exact text `new` writes counts as a session id.
        if civil.strftime("%Y%m%dT%H%M%S").to_string() != ts {
            return None;
        }
        let zoned = civil.to_zoned_datetime(jiff::tz::TimeZone::UTC).ok()?;
        SystemTime::try_from(zoned.timestamp()).ok()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for SessionId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

/// On-disk session record. Mirrors `doc/usage/sessions.md`'s `session.json`.
/// `link_target` is in-memory only -- populated by `list`/`get_by_id` when
/// the entry under `<root>/<sid>` is a symlink, never written to disk.
///
/// These fields are *data outrig itself wrote*, not user-authored config, so
/// they can't be migrated by asking the user to edit a file: every record
/// already on disk has to keep loading. Renaming a field needs a
/// `#[serde(alias = "<old name>")]`; dropping one needs `Option` +
/// `#[serde(default)]`. Skipping that is what made `outrig ls` fail outright
/// on every pre-2026-06-01 session (see `image_config_name` below).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Session {
    pub id: SessionId,
    #[serde(with = "iso_systime")]
    pub started_at: SystemTime,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "iso_systime_opt"
    )]
    pub ended_at: Option<SystemTime>,
    pub container_name: String,
    /// Sidecar container names owned by this session, in start order. Empty
    /// (and absent from disk) for single-container sessions, so pre-sidecar
    /// records parse and sidecar-less records serialize unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sidecar_container_names: Vec<String>,
    pub image_tag: String,
    /// Absent on records written before the 2026-06-01 `container` -> `image`
    /// rename, which stored the same value under `container_config_name`; the
    /// alias recovers it, and any read-modify-write (`finalize`,
    /// `set_sidecar_containers`) rewrites the record under the current name.
    #[serde(
        default,
        alias = "container_config_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub image_config_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    pub working_dir: PathBuf,
    pub session_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip)]
    pub link_target: Option<PathBuf>,
}

/// A `<root>/<sid>` entry that exists but could not be read as a session --
/// a truncated write, or a record whose schema predates a field rename. Kept
/// out-of-band by [`SessionStore::list`] so one bad record can't take down a
/// whole listing, while still leaving the CLI something to report.
#[derive(Debug)]
pub struct SkippedSession {
    /// The `<sid>` directory name under the session root.
    pub entry: String,
    /// The directory holding the record -- the link's target for a link.
    pub dir: PathBuf,
    /// Whether `<root>/<entry>` is a symlink to `dir`.
    pub linked: bool,
    /// The `container_name` text found in the damaged record, when it got that
    /// far. An `outrig mcp --attach` session records the borrowed container's
    /// name, not `outrig-<sid>`, so only this says what to check for running.
    pub recorded_container: Option<String>,
    /// Why the record could not be read: a [`CliError::SessionRecord`] for a
    /// record that does not parse, an I/O error for one that could not be read,
    /// or a configuration error when its recorded id differs from the store entry.
    pub error: CliError,
}

impl SkippedSession {
    pub fn id(&self) -> SessionId {
        SessionId(self.entry.clone())
    }

    /// The container the session would have run in. The record that would name
    /// it is unreadable, so this is the name `outrig run` gives every session
    /// it creates.
    pub fn container_name(&self) -> String {
        self.recorded_container
            .clone()
            .unwrap_or_else(|| format!("outrig-{}", self.entry))
    }

    /// Whether [`SkippedSession::container_name`] is what the record said,
    /// rather than the name `outrig run` would have given. When it is not, an
    /// attach session's borrowed container cannot be ruled out.
    pub fn container_known(&self) -> bool {
        self.recorded_container.is_some()
    }

    /// Why the record is unreadable, without the `session record <path> is
    /// unreadable:` framing that the path-naming errors carry.
    pub fn reason(&self) -> String {
        match &self.error {
            CliError::SessionRecord { source, .. } => source.to_string(),
            other => other.to_string(),
        }
    }
}

/// A `<root>/<sid>` symlink, left by `--session-dir`, whose target directory
/// is gone. The link is all that remains of the session: there is no record
/// to read, so it is kept out of [`SessionListing::sessions`] and
/// [`SessionListing::skipped`] alike.
#[derive(Debug, Clone)]
pub struct DanglingLink {
    /// The `<sid>` name under the session root.
    pub entry: String,
    /// The directory the link names, which no longer exists.
    pub target: PathBuf,
    /// When the link was last modified -- written once, at session start, so
    /// it stands in for the start time the missing record would have given.
    pub modified: SystemTime,
}

impl DanglingLink {
    pub fn id(&self) -> SessionId {
        SessionId(self.entry.clone())
    }

    /// The container the session would have run in. A dangling link has no
    /// record to name it, so this is the name `outrig run` gives every
    /// session it creates.
    pub fn container_name(&self) -> String {
        format!("outrig-{}", self.entry)
    }
}

/// The result of [`SessionStore::list`]: the records that parsed, plus the
/// entries that didn't.
#[derive(Debug, Default)]
pub struct SessionListing {
    pub sessions: Vec<Session>,
    pub skipped: Vec<SkippedSession>,
    pub dangling: Vec<DanglingLink>,
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Path of the `<root>/<sid>` entry -- the symlink for explicitly-pathed
    /// sessions, the directory itself for auto-allocated ones. Exposed so CLI
    /// commands can name the path in user-facing messages without the store's
    /// `root` field leaking out.
    pub fn symlink_path(&self, id: &SessionId) -> PathBuf {
        self.root.join(&id.0)
    }

    /// Materialize a session on disk. `create` overwrites `session.session_dir`
    /// with the resolved path so the caller doesn't need to compute it twice
    /// and the in-memory `Session` matches what got persisted. Returns the
    /// same path for convenience.
    ///
    /// An explicit directory is held to [`prepare_explicit_dir`] and
    /// [`refuse_unless_empty`], so that nothing in it predates the session.
    /// Writing the record claims the directory: of two launches given one at
    /// once, the second to write is refused. Linking it under the root is what
    /// registers that claim; a launch whose root the link fails under undoes the
    /// write first, so an unregistered record is not left for `ls`, `clean`, and
    /// `discard <id>` to miss and a retry into the same directory to be refused
    /// over (#431).
    ///
    /// Without one, creating `<root>/<sid>` is the claim: when anything at all
    /// is already there under that name, the result is
    /// [`CliError::SessionIdTaken`] and nothing is written (#382).
    ///
    /// The [`SessionLock`] alongside the path is the caller's claim on the
    /// session as a *live* one, and it lasts exactly as long as the value is
    /// held: a caller that drops it at once has a record `clean` and
    /// `discard` may remove from under it before its container exists (#366).
    /// Every launch holds it until teardown has finalized the record; the
    /// tests that only want a record on disk drop it.
    ///
    /// The claim is taken before the record is published, never after: a
    /// record that is visible while unclaimed reads to a concurrent `discard`
    /// or `clean` as a dead launch's leftovers, and goes (#655).
    ///
    /// [`prepare_explicit_dir`]: Self::prepare_explicit_dir
    pub fn create(
        &self,
        sid: &SessionId,
        explicit_dir: Option<&Path>,
        session: &mut Session,
    ) -> Result<(PathBuf, Option<SessionLock>)> {
        self.create_publishing_after(sid, explicit_dir, session, |_| {})
    }

    /// [`SessionStore::create`], calling `at_publish` with the session
    /// directory once it is claimed and just before its record is written --
    /// the window #655 was about, which a test cannot otherwise stop in.
    #[cfg(feature = "internal-test-api")]
    pub fn create_pausing_before_publish(
        &self,
        sid: &SessionId,
        explicit_dir: Option<&Path>,
        session: &mut Session,
        at_publish: impl FnOnce(&Path),
    ) -> Result<(PathBuf, Option<SessionLock>)> {
        self.create_publishing_after(sid, explicit_dir, session, at_publish)
    }

    fn create_publishing_after(
        &self,
        sid: &SessionId,
        explicit_dir: Option<&Path>,
        session: &mut Session,
        at_publish: impl FnOnce(&Path),
    ) -> Result<(PathBuf, Option<SessionLock>)> {
        // The claim on the directory as live is taken after the checks below
        // and before the record is written. After the checks, so a launch they
        // turn away never reads as the live owner of a directory it does not
        // own; before the write, so the record is never visible unclaimed --
        // a `discard` or `clean` reading the directory in that gap saw no
        // owner and no container, and removed a session that was starting
        // (#655). A write that fails returns with the claim, which drops it.
        let (actual_dir, lock) = match explicit_dir {
            Some(dir) => {
                let existing = self.prepare_explicit_dir(dir)?;
                refuse_unless_empty(dir)?;
                fs::create_dir_all(&self.root).path_ctx("create directory", &self.root)?;
                let canon = fs::canonicalize(dir).path_ctx("resolve", dir)?;
                session.session_dir = canon.clone();
                // The claim is on an inode, so the record goes in -- and, on
                // failure, comes back out -- through that inode rather than
                // the path, which a concurrent `discard` and relaunch can
                // point at a different directory (#655). Without a claim (no
                // lock support) the path is all there is.
                let lock = match try_claim_owner(&canon) {
                    Ok(lock) => Some(lock),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(OutrigError::Configuration(format!(
                            "--session-dir {} was removed while its session started; \
                             try again",
                            canon.display()
                        ))
                        .into());
                    }
                    Err(_) => None,
                };
                let pinned = lock.as_ref().map_or_else(|| canon.clone(), SessionLock::pinned_path);
                at_publish(&canon);
                claim_session_json(&pinned, session)?;
                let link = self.symlink_path(sid);
                std::os::unix::fs::symlink(&canon, &link)
                    .inspect_err(|_| {
                        // The write above claimed the directory; a launch that
                        // cannot register under the root undoes it rather than
                        // leave a record `ls`, `clean`, and `discard <id>` cannot
                        // find -- one that then refuses a retry into the same
                        // directory because of it (#431).
                        let _ = fs::remove_file(pinned.join(SESSION_JSON));
                        remove_created(&canon, &existing);
                    })
                    .path_ctx("symlink", &link)?;
                (canon, lock)
            }
            None => {
                fs::create_dir_all(&self.root).path_ctx("create directory", &self.root)?;
                // The claim: `create_dir` fails on anything already under the
                // name -- a directory another launch drew the same id for, or a
                // `--session-dir` link, dangling or not -- where `create_dir_all`
                // would take the directory or follow the link, and the write
                // below would replace the record there (#382).
                let dir = self.symlink_path(sid);
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err(CliError::SessionIdTaken(dir));
                    }
                    created => created.path_ctx("create directory", &dir)?,
                }
                session.session_dir = dir.clone();
                let lock = claim_owner(&dir);
                at_publish(&dir);
                write_session_json_atomic(&dir, session)?;
                (dir, lock)
            }
        };
        Ok((actual_dir, lock))
    }

    /// [`SessionStore::create`] under an id from `draw`, drawing again while the
    /// id drawn is taken, up to [`SESSION_ID_DRAWS`] times (#382); the last
    /// [`CliError::SessionIdTaken`] is the result when they all are. The record
    /// comes from `session_for` once per id, so everything in it that names the
    /// id names the one claimed.
    ///
    /// An explicit directory is never redrawn: its record is in the directory by
    /// the time the link under the root finds the id taken, so it fails there
    /// instead of reporting a taken id -- `create` undoes the write first, so
    /// the failure leaves the directory as it found it (#431). A launch draws
    /// with [`SessionId::new`]; a test can draw ids it has already taken.
    ///
    /// `setup` inlines this loop rather than calling it, so it can check each
    /// draw's own directory against its image's build context before
    /// `create` claims it (#909); only the integration tests under
    /// `internal-test-api` still call this directly.
    #[cfg_attr(not(feature = "internal-test-api"), allow(dead_code))]
    pub fn create_fresh(
        &self,
        mut draw: impl FnMut() -> SessionId,
        explicit_dir: Option<&Path>,
        mut session_for: impl FnMut(&SessionId) -> Session,
    ) -> Result<(Session, PathBuf, Option<SessionLock>)> {
        let mut draws = 1;
        loop {
            let sid = draw();
            let mut session = session_for(&sid);
            match self.create(&sid, explicit_dir, &mut session) {
                Err(CliError::SessionIdTaken(_)) if draws < SESSION_ID_DRAWS => draws += 1,
                created => return created.map(|(dir, lock)| (session, dir, lock)),
            }
        }
    }

    /// Hold `dir`, a `--session-dir`, to what can be checked before anything is
    /// written, then create it, with any missing parents: it may be nothing but
    /// a directory, neither containing nor at or under the session root. Returns
    /// the longest prefix of `dir`, resolved, that was already there, for
    /// [`remove_created`] to stop at. Whether it is empty is
    /// [`refuse_unless_empty`]'s, which `run-new` asks under a lock.
    ///
    /// The root is compared before either side is created: a directory at or
    /// under it would get its own entry there once the root exists, on top of
    /// the `<root>/<sid>` link made for it -- `list` reading the directory and
    /// the link as two sessions for the one record (#429). [`canonicalize_prefix`]
    /// resolves each side as far as it exists, so neither has to yet. The reverse
    /// containment is refused too: removing the session would otherwise delete
    /// the root and every session under it (#910).
    pub fn prepare_explicit_dir(&self, dir: &Path) -> Result<PathBuf> {
        let existing = self.check_explicit_dir(dir)?;
        fs::create_dir_all(dir).path_ctx("create directory", dir)?;
        Ok(existing)
    }

    /// [`prepare_explicit_dir`](Self::prepare_explicit_dir)'s checks, creating
    /// nothing: for a launch that has work to do before it may create `dir`,
    /// and that is owed the refusal before that work starts.
    pub fn check_explicit_dir(&self, dir: &Path) -> Result<PathBuf> {
        if dir.exists() && !dir.is_dir() {
            return Err(OutrigError::Configuration(format!(
                "--session-dir {} exists and is not a directory",
                dir.display()
            ))
            .into());
        }
        let (logical, existing) = canonicalize_prefix(dir)?;
        let (root, _) = canonicalize_prefix(&self.root)?;
        // By whole components, and true of the root itself.
        if logical.starts_with(&root) {
            return Err(OutrigError::Configuration(format!(
                "--session-dir {} is inside the session root {}; omit --session-dir, \
                 or name a directory outside it",
                dir.display(),
                self.root.display(),
            ))
            .into());
        }
        if root.starts_with(&logical) {
            return Err(OutrigError::Configuration(format!(
                "--session-dir {} contains the session root {}; \
                 name a directory outside it that does not contain it",
                dir.display(),
                self.root.display(),
            ))
            .into());
        }
        Ok(existing)
    }

    /// Claim `<root>/<id>` for a session whose record comes later -- `run-new`
    /// claims before its start, so nothing it starts can be stranded by a claim
    /// refused after: as a link to `target`, an explicit directory already
    /// resolved, or else as the session's own directory. Either fails on
    /// anything already under the name, and a taken id is drawn again from
    /// `draw`, up to [`SESSION_ID_DRAWS`] times in all (#382); the last
    /// [`CliError::SessionIdTaken`] is the result when every one is.
    pub fn claim_id(
        &self,
        mut draw: impl FnMut() -> SessionId,
        target: Option<&Path>,
    ) -> Result<SessionId> {
        fs::create_dir_all(&self.root).path_ctx("create directory", &self.root)?;
        let mut entry = PathBuf::new();
        for _ in 0..SESSION_ID_DRAWS {
            let sid = draw();
            entry = self.symlink_path(&sid);
            let (claimed, op) = match target {
                Some(target) => (std::os::unix::fs::symlink(target, &entry), "symlink"),
                None => (fs::DirBuilder::new().mode(0o700).create(&entry), "create directory"),
            };
            match claimed {
                Ok(()) => return Ok(sid),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).path_ctx(op, &entry).map_err(CliError::from),
            }
        }
        Err(CliError::SessionIdTaken(entry))
    }

    /// Write the record of a session whose `<root>/<id>` [`claim_id`] made, into
    /// `session.session_dir`, which is already there: exclusively for an
    /// explicit directory, as [`create`](Self::create)'s write is, since a `run`
    /// given the same directory takes none of `run-new`'s locks. When that write
    /// fails the link is removed, so no entry under the root names a session
    /// that no record describes.
    ///
    /// [`claim_id`]: Self::claim_id
    pub fn write_reserved(&self, session: &Session, explicit: bool) -> Result<()> {
        if !explicit {
            return write_session_json_atomic(&session.session_dir, session);
        }
        claim_session_json(&session.session_dir, session).inspect_err(|_| {
            let _ = fs::remove_file(self.symlink_path(&session.id));
        })
    }

    /// Update `ended_at` + `exit_code` on a session that's already on disk.
    /// Read-modify-write; atomic on POSIX via `tempfile::persist`. Single-writer
    /// assumption -- if a future task adds heartbeating, revisit for lost-update.
    pub fn finalize(&self, id: &SessionId, ended_at: SystemTime, exit_code: i32) -> Result<()> {
        let (dir, mut session) = self.get_by_id(id)?;
        session.ended_at = Some(ended_at);
        session.exit_code = Some(exit_code);
        session.link_target = None; // never persist
        write_session_json_atomic(&dir, &session)
    }

    /// Record the session's sidecar container names. Separate from `create`
    /// because sidecars start after the session row exists; read-modify-write
    /// like [`SessionStore::finalize`].
    pub fn set_sidecar_containers(&self, id: &SessionId, names: &[String]) -> Result<()> {
        let (dir, mut session) = self.get_by_id(id)?;
        session.sidecar_container_names = names.to_vec();
        session.link_target = None; // never persist
        write_session_json_atomic(&dir, &session)
    }

    /// Newest-first. Symlinked entries get `link_target = Some(read_link_result)`.
    /// Entries without a `session.json` are skipped silently (foreign content under
    /// the root shouldn't crash listings), except a symlink whose target directory
    /// is gone, which is reported via [`SessionListing::dangling`]. Entries that have one but can't be parsed
    /// are skipped too, but reported via [`SessionListing::skipped`] -- a single
    /// corrupt or schema-drifted record shouldn't cost the user every other session.
    /// Faults reading the root itself are still hard errors.
    pub fn list(&self) -> Result<SessionListing> {
        let mut out = SessionListing::default();
        let entries = match fs::read_dir(&self.root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e).path_ctx("read directory", &self.root).map_err(CliError::from),
        };
        let entries: Vec<fs::DirEntry> = entries.collect::<std::io::Result<_>>()?;

        // Canonical targets of every symlink directly under the root, so a
        // plain directory that one of them also resolves to -- left by a
        // `--session-dir` under the root before `create` refused that
        // (#429) -- is not read as a second, unlinked session below: the
        // link's row covers it.
        let link_targets: std::collections::HashSet<PathBuf> = entries
            .iter()
            .filter_map(|entry| {
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).ok()?;
                if !meta.file_type().is_symlink() {
                    return None;
                }
                let target = fs::read_link(&path).ok()?;
                let resolved = path.parent().map_or_else(|| target.clone(), |p| p.join(&target));
                // Only a valid indexed link covers its target. A foreign alias must
                // not hide the correctly named entry before it is itself rejected.
                read_session_entry(&resolved.join(SESSION_JSON), &entry.file_name()).ok()?;
                fs::canonicalize(&resolved).ok()
            })
            .collect();

        for entry in entries {
            let Some((resolved, link_target)) = resolve_entry(&entry.path())? else {
                continue;
            };
            if link_target.is_none()
                && fs::canonicalize(&resolved).is_ok_and(|canon| link_targets.contains(&canon))
            {
                // Covered by a link elsewhere under the root; see above.
                continue;
            }
            // The record supplies display data, not the path of another store entry.
            // In particular, ls may join this id back to the root to inspect checkpoints.
            // Validate against the enumerated name, not a symlink target's basename.
            let record = read_session_entry(&resolved.join(SESSION_JSON), &entry.file_name());
            match record {
                Ok(mut session) => {
                    session.link_target = link_target;
                    out.sessions.push(session);
                }
                Err(CliError::Outrig(OutrigError::Path { source, .. }))
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    if link_target.is_some() && !resolved.exists() {
                        let modified = fs::symlink_metadata(entry.path())
                            .and_then(|m| m.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        out.dangling.push(DanglingLink {
                            entry: entry.file_name().to_string_lossy().into_owned(),
                            target: resolved,
                            modified,
                        });
                    }
                    continue;
                }
                Err(error) => out.skipped.push(SkippedSession {
                    entry: entry.file_name().to_string_lossy().into_owned(),
                    linked: link_target.is_some(),
                    recorded_container: fs::read(resolved.join(SESSION_JSON))
                        .ok()
                        .and_then(|bytes| salvage_container_name(&bytes)),
                    dir: resolved,
                    error,
                }),
            }
        }
        out.sessions.sort_by(|a, b| b.id.0.cmp(&a.id.0));
        out.skipped.sort_by(|a, b| b.entry.cmp(&a.entry));
        out.dangling.sort_by(|a, b| b.entry.cmp(&a.entry));
        Ok(out)
    }

    /// Resolve `<root>/<id>` (symlink-aware), return `(actual_dir, Session)`
    /// with `link_target` set when applicable. Require a single entry name and a
    /// matching record id, just as listing does; use `get_by_path` for a directory.
    pub fn get_by_id(&self, id: &SessionId) -> Result<(PathBuf, Session)> {
        let name = std::ffi::OsStr::new(id.as_str());
        if Path::new(name).file_name() != Some(name) {
            return Err(OutrigError::Configuration(format!(
                "session id {:?} is not a store entry name", id.as_str()
            )).into());
        }
        let entry = self.root.join(&id.0);
        let (resolved, link_target) = resolve_entry(&entry)?
            .ok_or_else(|| OutrigError::Configuration(format!("session {id} not found")))?;
        let mut session = read_session_entry(&resolved.join(SESSION_JSON), name)?;
        session.link_target = link_target;
        Ok((resolved, session))
    }

    /// Read `<dir>/session.json`. `link_target` left `None`; the caller already
    /// has the directory in hand, so symlink-status is its concern.
    pub fn get_by_path(&self, dir: &Path) -> Result<Session> {
        read_session_json(&dir.join(SESSION_JSON))
    }

    /// Remove a session's directory -- the link target for a symlinked
    /// session -- with everything in it, and the symlink too.
    pub fn remove_by_id(&self, id: &SessionId) -> Result<()> {
        let entry = self.root.join(&id.0);
        let meta = fs::symlink_metadata(&entry).path_ctx("stat", &entry)?;
        if meta.file_type().is_symlink() {
            // Relative to the link's directory, as `resolve_entry` reads it.
            let target = self
                .root
                .join(fs::read_link(&entry).path_ctx("read symlink", &entry)?);
            if target.exists() {
                remove_record(&target, &self.root)?;
            }
            fs::remove_file(&entry).path_ctx("remove", &entry)?;
            Ok(())
        } else {
            remove_record(&entry, &self.root)
        }
    }

    /// Unlink a dangling `<root>/<entry>` and nothing else. The removal for a
    /// link that was dangling when it was selected: it never follows the
    /// link, so a session that recreated the directory since is untouched.
    /// Returns `false`, leaving the entry, when it is no longer a symlink to
    /// `target` or `target` exists again.
    pub fn unlink_dangling(&self, link: &DanglingLink) -> Result<bool> {
        let entry = self.root.join(&link.entry);
        let Ok(meta) = fs::symlink_metadata(&entry) else {
            return Ok(false);
        };
        if !meta.file_type().is_symlink() {
            return Ok(false);
        }
        let current = fs::read_link(&entry).path_ctx("read symlink", &entry)?;
        if self.root.join(current) != link.target || link.target.exists() {
            return Ok(false);
        }
        fs::remove_file(&entry).path_ctx("remove", &entry)?;
        Ok(true)
    }

    /// [`SessionStore::remove_by_id`] for a directory named outright, then
    /// sweep `<root>` for any symlink whose target was `<dir>` and remove it
    /// too. O(n) over root entries; fine for v0.
    pub fn remove_by_path(&self, dir: &Path) -> Result<()> {
        // Resolve before removing: after the directory is gone, even a
        // relative registration can no longer be canonicalized. The prefix
        // resolver also handles a directory already gone (and a relative
        // root), so previously dangling registrations can still be swept.
        let canon_dir = canonicalize_prefix(dir)
            .map(|(resolved, _)| resolved)
            .unwrap_or_else(|_| dir.to_path_buf());
        let entries = match fs::read_dir(&self.root) {
            Ok(e) => Some(e),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).path_ctx("read directory", &self.root).map_err(CliError::from),
        };
        let mut links = Vec::new();
        if let Some(entries) = entries {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.file_type().is_symlink() {
                    continue;
                }
                let Ok(target) = fs::read_link(&path) else {
                    continue;
                };
                // A relative symlink target is relative to the link's parent,
                // not the process's working directory.
                let target = path.parent().expect("root entry has parent").join(target);
                if canonicalize_prefix(&target).is_ok_and(|(resolved, _)| resolved == canon_dir) {
                    links.push(path);
                }
            }
        }
        if canon_dir.exists() {
            remove_record(&canon_dir, &self.root)?;
        }
        for path in links {
            fs::remove_file(&path).path_ctx("remove", &path)?;
        }
        Ok(())
    }
}

/// Refuse `dir`, a `--session-dir`, unless it is empty, so that nothing in it
/// predates the session: an earlier session's record is named as one, and
/// anything else by the first name it holds. These checks are the policy and
/// the messages for a directory that is plainly taken; writing the record is
/// the claim that holds when two launches pass them together.
pub fn refuse_unless_empty(dir: &Path) -> Result<()> {
    if dir.join(SESSION_JSON).exists() {
        return Err(OutrigError::Configuration(format!(
            "--session-dir {} holds an earlier session's record; discard that \
             session first, or name a new or empty directory",
            dir.display()
        ))
        .into());
    }
    if let Some(first) = dir_names(dir)?.first() {
        return Err(OutrigError::Configuration(format!(
            "--session-dir {} is not empty (it holds {first}); name a new or \
             empty directory",
            dir.display()
        ))
        .into());
    }
    Ok(())
}

/// Undo what [`SessionStore::prepare_explicit_dir`] created for `dir`, now
/// resolved: remove it and each parent above it, stopping at `existing`, the
/// prefix that was there before, so nothing older goes with them (#431). A
/// directory that is not empty stays, and so does everything above it.
pub fn remove_created(dir: &Path, existing: &Path) {
    for created in dir.ancestors().take_while(|path| *path != existing) {
        if fs::remove_dir(created).is_err() {
            break;
        }
    }
}

/// Remove the session directory `dir` and everything in it. All of it is the
/// session's: a `--session-dir` must name a new or empty directory, and what
/// lands there after -- `outrig-enter`, `logs/`, `session.json`, the
/// `report.html` `scripts/render-session.py` writes -- is as ephemeral as the
/// session. `session.json` goes last, so a removal that fails partway leaves a
/// record that can still be found and removed again. A symlink inside is
/// unlinked, never followed. Older layouts may contain the session root
/// (#910); refuse those before removing any content, resolving both paths so
/// symlink aliases and relative paths cannot hide containment.
fn remove_record(dir: &Path, root: &Path) -> Result<()> {
    let resolved_dir = fs::canonicalize(dir).path_ctx("resolve", dir)?;
    let (resolved_root, _) = canonicalize_prefix(root)?;
    if resolved_root.starts_with(&resolved_dir) {
        return Err(OutrigError::Configuration(format!(
            "refusing to remove session directory {}: it contains the session root {}",
            dir.display(),
            root.display(),
        ))
        .into());
    }
    for entry in fs::read_dir(dir).path_ctx("read directory", dir)? {
        let entry = entry.path_ctx("read directory", dir)?;
        if entry.file_name() == SESSION_JSON {
            continue;
        }
        let path = entry.path();
        // `DirEntry::file_type` does not follow a symlink, so one is removed
        // as a file whatever it names.
        let removed = match entry.file_type() {
            Ok(kind) if kind.is_dir() => fs::remove_dir_all(&path),
            _ => fs::remove_file(&path),
        };
        tolerate_gone(removed).path_ctx("remove", &path)?;
    }
    let record = dir.join(SESSION_JSON);
    tolerate_gone(fs::remove_file(&record)).path_ctx("remove", &record)?;
    tolerate_gone(fs::remove_dir(dir)).path_ctx("remove", dir)?;
    Ok(())
}

/// `result`, with a target that was already gone counted as removed.
fn tolerate_gone(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The names in `dir`, sorted, so what a message names does not depend on
/// directory order.
fn dir_names(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).path_ctx("read directory", dir)? {
        let entry = entry.path_ctx("read directory", dir)?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// Resolve `path` even when it does not exist, then find its longest existing
/// prefix. The logical path is used for containment before creation; the prefix
/// is where [`remove_created`] stops on rollback (#431).
///
/// Share the mount guards' component walk: it expands even dangling symlinks
/// before applying a following `..`. Creating an earlier component can activate
/// such a link, so treating its name as an ordinary missing directory predicts
/// the wrong destination (#910). Loops and lookup errors fail closed.
pub(crate) fn canonicalize_prefix(path: &Path) -> Result<(PathBuf, PathBuf)> {
    let logical = crate::paths::canonical_or_normalized(path)?;
    for ancestor in logical.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(existing) => return Ok((logical.clone(), existing)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).path_ctx("resolve", ancestor).map_err(CliError::from),
        }
    }
    Err(OutrigError::Configuration(format!(
        "{} has no existing ancestor to resolve from",
        path.display()
    ))
    .into())
}

/// Resolve a path under the session root. `Ok(None)` when the entry is
/// neither a symlink nor a directory (foreign content -- skipped by callers).
/// For a symlink, returns `(target, Some(target))`; for a dir,
/// `(path, None)`.
fn resolve_entry(path: &Path) -> Result<Option<(PathBuf, Option<PathBuf>)>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).path_ctx("stat", path).map_err(CliError::from),
    };
    if meta.file_type().is_symlink() {
        let tgt = fs::read_link(path).path_ctx("read symlink", path)?;
        // A relative target is relative to the link's directory, not to the
        // cwd; `link_target` keeps the text as written.
        let resolved = path.parent().map_or_else(|| tgt.clone(), |p| p.join(&tgt));
        Ok(Some((resolved, Some(tgt))))
    } else if meta.is_dir() {
        Ok(Some((path.to_path_buf(), None)))
    } else {
        Ok(None)
    }
}

/// A live owner's claim on a session directory, held from the moment the
/// record is written -- or, for `run-new`, the directory is reserved -- until
/// it is finalized.
///
/// The claim is an [OFD] read lock on the session directory itself, taken
/// through a `File` this value owns. Nothing is written: a lock *file* left
/// behind by a killed process would read as a live owner forever. A lock on
/// the directory does not outlive its owner -- the kernel drops it when the
/// last descriptor holding it closes, which includes the process dying by any
/// means, SIGKILL included.
///
/// It is the directory rather than `session.json` because every update to the
/// record ([`SessionStore::finalize`], [`SessionStore::set_sidecar_containers`])
/// renames a fresh file over it. The lock would stay with the replaced inode
/// and a prober opening the current `session.json` would find nothing.
///
/// The descriptor is close-on-exec (every `std::fs` open is), so none of the
/// podman children a session spawns inherits the lock and outlives outrig
/// still holding it.
///
/// [OFD]: https://man7.org/linux/man-pages/man2/fcntl.2.html#Open_file_description_locks
#[derive(Debug)]
pub struct SessionLock {
    /// Held only to keep the open file description -- and with it the lock --
    /// alive. Dropping this releases the claim.
    _dir: fs::File,
}

impl SessionLock {
    /// A path to the claimed directory itself, which keeps naming that inode
    /// if the directory is removed or replaced: operations through it fail
    /// with `ENOENT` instead of landing in a successor (#655).
    fn pinned_path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self._dir.as_raw_fd()))
    }
}

/// Describe a whole-file lock of `kind`, as both the claim and the probe want
/// it: `l_whence`/`l_start`/`l_len` of `SEEK_SET`/0/0 is "the entire file".
fn whole_file_lock(kind: libc::c_short) -> libc::flock {
    libc::flock {
        l_type: kind,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    }
}

/// Claim `dir` for this process until the returned [`SessionLock`] is dropped,
/// so that [`owner_is_live`] answers `true` for it meanwhile.
///
/// `None` when the claim could not be taken: a filesystem with no OFD locks
/// (some network mounts), or a directory this process cannot open. A session
/// then runs exactly as it did before locking existed -- unprotected during
/// the window before its container starts -- rather than refusing to launch
/// over a liveness hint. A *read* lock because a directory can only be opened
/// read-only, and `F_WRLCK` on such a descriptor is `EBADF`; the probe asks
/// for a write lock, which a read lock is enough to block.
pub fn claim_owner(dir: &Path) -> Option<SessionLock> {
    try_claim_owner(dir)
        .inspect_err(|e| {
            tracing::debug!(
                target: "outrig::cli::session",
                "session directory {} could not be claimed: {e}",
                dir.display()
            );
        })
        .ok()
}

/// [`claim_owner`], with the reason it could not claim.
fn try_claim_owner(dir: &Path) -> std::io::Result<SessionLock> {
    let file = fs::File::open(dir)?;
    let lock = whole_file_lock(libc::F_RDLCK as libc::c_short);
    fcntl(&file, FcntlArg::F_OFD_SETLK(&lock)).map_err(std::io::Error::from)?;
    Ok(SessionLock { _dir: file })
}

/// Whether a live process holds `dir` through [`claim_owner`] -- the session
/// is being launched, is running, or is being torn down, whether or not its
/// container exists yet.
///
/// `false` whenever the question cannot be answered: a directory that is gone,
/// or a filesystem that does not implement these locks, where no claim was
/// taken either. The caller's own check on the recorded container still
/// stands; this only widens what counts as live, so an unanswerable probe
/// leaves the behavior that was there before it.
pub fn owner_is_live(dir: &Path) -> bool {
    let Ok(file) = fs::File::open(dir) else {
        return false;
    };
    // `F_OFD_GETLK` reports a conflicting lock without taking one, so a probe
    // can never itself hold a directory up -- and it reports locks held by
    // *this* process through another descriptor too, unlike the POSIX
    // process-associated locks, which is what lets a test hold a claim and
    // probe it in one process.
    let mut probe = whole_file_lock(libc::F_WRLCK as libc::c_short);
    match fcntl(&file, FcntlArg::F_OFD_GETLK(&mut probe)) {
        Ok(_) => probe.l_type != libc::F_UNLCK as libc::c_short,
        Err(e) => {
            tracing::debug!(
                target: "outrig::cli::session",
                "session directory {} could not be probed for a live owner: {e}",
                dir.display()
            );
            false
        }
    }
}

/// Resolve the launch root, checking the temporary fallback only when it is used.
/// An explicit root must not depend on the safety or availability of an unused fallback.
pub(crate) fn resolve_session_root_or_default(flag: Option<&Path>, cfg: &Config) -> Result<PathBuf> {
    match flag.or(cfg.session_root.as_deref()) {
        Some(root) => Ok(root.to_path_buf()),
        None => Ok(default_session_root(true)?),
    }
}

/// Resolve the root for session commands (`ls`, `logs`, `discard`, `clean`):
/// CLI flag > global config's `session-root` > default. These commands may run
/// outside any repo. `session-root` is global-only, so the global config is
/// the only file consulted, and the answer is the same from every directory. Read with
/// [`Config::load_global`], which resolves the key beside the file and skips
/// validation (only this key matters here); a missing default file, or no
/// default location to look in, falls through to the XDG default. A temporary fallback
/// is checked when present, but never created by these commands.
/// `global_override` is `--global-config` as given, resolved only without
/// `flag`: given the flag, the global config is neither read nor checked.
///
/// A global config that does not load at all is not necessarily fatal here --
/// see [`session_root_from_global`].
pub fn resolve_session_root_for_cli(
    flag: Option<&Path>,
    global_override: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(p) = flag {
        return Ok(p.to_path_buf());
    }
    let global = resolve_global_config(global_override)?;
    match session_root_from_global(global.as_deref())? {
        Some(root) => Ok(root),
        None => Ok(default_session_root(false)?),
    }
}

/// `session-root` as the global config at `path` declares it, or `None` for
/// the default -- including when there is no global config to read.
///
/// The whole-file read comes first and is what succeeds normally, warnings and
/// all. When it fails, this falls back to
/// [`Config::salvage_global_session_root`], which reads that one key, and
/// warns that the rest of the file was not read (#384).
///
/// The fallback is for these four commands alone. They need one key out of a
/// file shared by every outrig on the machine, and a repo config mid-edit used
/// to be enough to stop them; now a *global* config mid-edit is not either.
/// Nothing else degrades: `run`, `mcp`, and `build` read the file for
/// everything in it -- providers, models, `[network]`, `[repo].env-allow` --
/// and still refuse a file they cannot load, which is also why the warning
/// says the error is still there to fix.
///
/// Both failures are reported with the error [`Config::load_global`] gave,
/// never the salvage's: the whole-file read is the one that looked at the
/// whole file, so it is the one with something to say about it.
fn session_root_from_global(path: Option<&Path>) -> Result<Option<PathBuf>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let error = match Config::load_global(path) {
        Ok(global) => {
            report_config_warnings(&global);
            return Ok(global.session_root);
        }
        Err(error) => error,
    };
    // The salvage's own `Err` is it refusing to guess, not a second diagnosis
    // of the file, so the whole-file error is what the user is shown.
    let Ok(salvaged) = Config::salvage_global_session_root(path) else {
        return Err(error.into());
    };
    // Which of the two is said depends on what was salvaged, because they are
    // different facts about where this command is about to look: a root the
    // damaged file still names, or the default, which is very likely not where
    // the sessions are.
    let took = match &salvaged {
        Some(root) => format!("only its session-root, {}, was taken from it", root.display()),
        None => "no session-root could be read from it, so the default is in use".to_string(),
    };
    eprintln!(
        "[outrig] warning: the global config {} could not be read in full: {took}. Nothing \
         else it sets is in effect here, and `outrig run` still refuses it:\n{error}",
        path.display()
    );
    Ok(salvaged)
}

/// `2026-05-01 14:19:07` (UTC). Display-only; the on-disk format is
/// ISO 8601 via `iso_systime`. Returns `?` if the timestamp can't be
/// converted (only happens for SystemTimes outside jiff's representable
/// range -- effectively never in practice).
pub fn format_started_at(t: SystemTime) -> String {
    match jiff::Timestamp::try_from(t) {
        Ok(ts) => ts.strftime("%Y-%m-%d %H:%M:%S").to_string(),
        Err(_) => "?".to_string(),
    }
}

/// `Mm SSs` for sub-hour, `Hh MMm` for an hour or more. Matches the
/// example in `doc/usage/sessions.md` (`0m44s`, `2m18s`, `6m02s`,
/// `1h05m`).
pub fn format_duration(d: Duration) -> String {
    let total = d.as_secs();
    if total < 3600 {
        let m = total / 60;
        let s = total % 60;
        format!("{m}m{s:02}s")
    } else {
        let h = total / 3600;
        let m = (total % 3600) / 60;
        format!("{h}h{m:02}m")
    }
}

/// The string value of `"container_name"` in a record that no longer parses --
/// truncated after it, or broken somewhere else -- or `None` when the text
/// never gets that far or the value is not closed.
fn salvage_container_name(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let rest = text.split_once("\"container_name\"")?.1;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let body = rest.strip_prefix('"')?;
    let mut escaped = false;
    for (at, c) in body.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return serde_json::from_str(&rest[..at + 2]).ok(),
            _ => {}
        }
    }
    None
}

/// An indexed record belongs to the entry through which it was reached. Share this
/// check between enumeration and exact lookup; a link target's basename is not the id.
fn read_session_entry(path: &Path, entry: &std::ffi::OsStr) -> Result<Session> {
    let session = read_session_json(path)?;
    if std::ffi::OsStr::new(session.id.as_str()) != entry {
        return Err(OutrigError::Configuration(format!(
            "session record {} has id {:?}, which does not match store entry {:?}",
            path.display(),
            session.id.as_str(),
            entry
        ))
        .into());
    }
    Ok(session)
}

fn read_session_json(path: &Path) -> Result<Session> {
    let bytes = fs::read(path).path_ctx("read", path)?;
    serde_json::from_slice::<Session>(&bytes).map_err(|source| CliError::SessionRecord {
        path: path.to_path_buf(),
        source,
    })
}

/// The record written and fsynced to a temp file in `dir`, ready to be
/// renamed into place. Skipping the parent-dir fsync is a deliberate v0 punt;
/// outrig is a developer tool, not a database.
fn stage_session_json(dir: &Path, session: &Session) -> Result<tempfile::NamedTempFile> {
    let payload = serde_json::to_vec_pretty(session)
        .map_err(|e| OutrigError::Configuration(format!("encoding session.json: {e}")))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.as_file_mut().write_all(&payload)?;
    tmp.as_file_mut().sync_all()?;
    Ok(tmp)
}

/// Atomic write: [`stage_session_json`], then rename over whatever
/// `session.json` is there.
fn write_session_json_atomic(dir: &Path, session: &Session) -> Result<()> {
    stage_session_json(dir, session)?
        .persist(dir.join(SESSION_JSON))
        .map_err(OutrigError::from)?;
    Ok(())
}

/// The first write of a record into an explicit directory, which is also the
/// claim on it: the rename fails rather than replace a `session.json` another
/// launch wrote first (#430). `create`'s checks have already turned away a
/// directory that is plainly taken, so a refusal here is two launches racing.
fn claim_session_json(dir: &Path, session: &Session) -> Result<()> {
    match stage_session_json(dir, session)?.persist_noclobber(dir.join(SESSION_JSON)) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(OutrigError::Configuration(format!(
                "--session-dir {} was claimed by another session that started at the \
                 same moment; name a different directory",
                dir.display()
            ))
            .into())
        }
        Err(e) => Err(OutrigError::from(e).into()),
    }
}

pub(crate) mod iso_systime {
    use std::time::SystemTime;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn to_iso(t: SystemTime) -> Result<String, jiff::Error> {
        Ok(jiff::Timestamp::try_from(t)?.to_string())
    }

    pub fn from_iso(s: &str) -> Result<SystemTime, jiff::Error> {
        SystemTime::try_from(s.parse::<jiff::Timestamp>()?)
    }

    pub fn serialize<S: Serializer>(t: &SystemTime, s: S) -> Result<S::Ok, S::Error> {
        to_iso(*t).map_err(serde::ser::Error::custom)?.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SystemTime, D::Error> {
        from_iso(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

mod iso_systime_opt {
    use std::time::SystemTime;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(t: &Option<SystemTime>, s: S) -> Result<S::Ok, S::Error> {
        let v = match t {
            Some(t) => Some(super::iso_systime::to_iso(*t).map_err(serde::ser::Error::custom)?),
            None => None,
        };
        v.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SystemTime>, D::Error> {
        match Option::<String>::deserialize(d)? {
            Some(s) => super::iso_systime::from_iso(&s)
                .map(Some)
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}
