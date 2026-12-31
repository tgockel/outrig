//! CLI-owned repo, config, and cache path policy.

use std::fs::{self, File, Permissions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use crate::cli::eprint_best_effort;
use directories::{BaseDirs, ProjectDirs};
use nix::libc;
use tempfile::NamedTempFile;

use outrig::config::{Config, ConfigSource, MountAccess, Workspace};
use outrig::error::{IoPathExt, OutrigError, Result};

const REPO_CONFIG_REL: &str = ".agents/outrig/config.toml";
const IMAGES_REL: &str = ".agents/outrig/images";
const GLOBAL_CONFIG_FILE: &str = "config.toml";
const GLOBAL_HOME_DIR: &str = ".outrig";
const GLOBAL_XDG_DIR: &str = "outrig";

/// The process working directory, with a message that says what went wrong.
/// The bare `std::env::current_dir()` error is an unqualified ENOENT --
/// indistinguishable from a missing file -- and it fires whenever the
/// directory the user launched from has since been deleted or unmounted.
pub(crate) fn current_dir() -> Result<PathBuf> {
    std::env::current_dir().map_err(|source| {
        OutrigError::Configuration(format!(
            "cannot determine the current directory: {source}\n\
             help: the directory may have been deleted or unmounted -- `cd` somewhere else and retry"
        ))
    })
}

/// The nearest directory at or above `cwd` holding `.agents/outrig/config.toml`,
/// refused when that config is not the invoking user's own (see
/// [`refuse_foreign_repo_config`]).
pub(crate) fn find_repo_root_from(cwd: &Path) -> Result<PathBuf> {
    find_repo_root_with(cwd, nix::unistd::geteuid().as_raw())
}

/// [`find_repo_root_from`] for the user `uid`.
fn find_repo_root_with(cwd: &Path, uid: u32) -> Result<PathBuf> {
    let mut cur = cwd;
    loop {
        let config = cur.join(REPO_CONFIG_REL);
        match fs::metadata(&config) {
            Ok(meta) if meta.is_file() => {
                refuse_foreign_repo_config(cur, uid)?;
                return Ok(cur.to_path_buf());
            }
            // A `.agents/` or `.agents/outrig/` that is a file rather than a
            // directory, or a `config.toml` that is a directory: not the
            // config this is looking for, so the walk goes on, same as a
            // missing entry.
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            // Anything else -- a directory in the path the user cannot
            // search, say -- says nothing about whether the config is there,
            // so it is not treated as absent: `is_file()` collapsed it to
            // `false` and let the walk continue past a config it could not
            // examine, landing on one further up or none at all (#829).
            Err(e) => return Err(e).path_ctx("stat", config),
        }
        match cur.parent() {
            Some(parent) => cur = parent,
            None => return Err(OutrigError::NoRepoConfig),
        }
    }
}

/// Refuse the repo config under `root` unless `uid` owns it, the
/// `.agents/outrig/` directories it sits in, and `root` itself. Whoever owns
/// any of those could have put the file there, and the config decides what is
/// mounted, which commands run, and where API keys are sent, all as the user
/// running outrig -- so a directory others can write, such as `/tmp`, must not
/// hand its config to everything below it. git refuses another user's
/// repository for the same reason. Each entry is judged as itself rather than
/// through a symlink, so a link someone else planted is refused even when it
/// points at a config of your own. `--config` names a file outright and is not
/// asked.
fn refuse_foreign_repo_config(root: &Path, uid: u32) -> Result<()> {
    // A walk from a relative `cwd` can end at the empty path, which is the
    // current directory to `join` but nothing at all to `stat`.
    let root = if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    };
    let config = repo_config_path(root);
    // `config.toml`, `outrig/`, `.agents/`, and then `root`.
    for path in config.ancestors().take(4) {
        let owner = std::fs::symlink_metadata(path)
            .path_ctx("stat", path)?
            .uid();
        if owner != uid {
            let entry = if path == config {
                "it".to_string()
            } else {
                path.display().to_string()
            };
            // Not "pass --config": with a `--config` of their own, the walk
            // only picks the root, and `image add` does not read the flag.
            return Err(OutrigError::Configuration(format!(
                "refusing {config}: {entry} is owned by uid {owner}, not by you (uid {uid}), \
                 so another user could have written it\n\
                 help: run `outrig init` where you are to start a config of your own; \
                 outrig reads a config you do not own only when --config names it",
                config = config.display(),
            )));
        }
    }
    Ok(())
}

pub(crate) fn repo_config_path(root: &Path) -> PathBuf {
    root.join(REPO_CONFIG_REL)
}

pub(crate) fn image_dir(root: &Path, name: &str) -> PathBuf {
    root.join(IMAGES_REL).join(name)
}

pub(crate) fn image_dir_rel(name: &str) -> PathBuf {
    Path::new(IMAGES_REL).join(name)
}

pub(crate) fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    write_atomic_all(&[(path, contents, WriteMode::Replace)])
}

/// Publish a complete file only if the target is still absent. Unlike
/// [`write_atomic`], this never replaces an existing directory entry, even
/// one created after staging or a dangling symlink. Conflicts advise `--force`;
/// use [`write_atomic_if_absent`] when the caller needs different advice.
pub(crate) fn write_atomic_noclobber(path: &Path, contents: &str) -> Result<()> {
    if !write_atomic_if_absent(path, contents)? {
        return Err(OutrigError::Configuration(format!(
            "{} already exists; pass --force to overwrite.",
            path.display()
        )));
    }
    Ok(())
}

/// Atomically publish a complete file, returning `false` when an existing
/// directory entry was kept. Leaves conflict advice to the caller: not every
/// create-only phase supports `--force`.
pub(crate) fn write_atomic_if_absent(path: &Path, contents: &str) -> Result<bool> {
    match stage(path, contents, WriteMode::CreateOnly)?.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(err) if err.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(OutrigError::from(err)),
    }
}

/// Exclusively create a file, returning `true` if written or `false` if an
/// existing directory entry (including a dangling symlink) was kept.
///
/// Unlike atomic publication through a temp file, this needs neither
/// no-replace rename nor hard links, which some shared filesystems lack.
/// The contents are written in place: readers can see an incomplete file,
/// and a failed write can leave one behind. Use for optional scaffolding,
/// not for configuration that requires complete-file publication.
pub(crate) fn write_if_absent(path: &Path, contents: &str) -> Result<bool> {
    let parent = path.parent().ok_or_else(|| {
        OutrigError::Configuration(format!("path has no parent: {}", path.display()))
    })?;
    fs::create_dir_all(parent).path_ctx("create directory", parent)?;
    let mut file = match fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => return Err(err).path_ctx("create file", path),
    };
    file.write_all(contents.as_bytes()).path_ctx("write", path)?;
    file.sync_all().path_ctx("sync", path)?;
    Ok(true)
}

/// Writes each file atomically, in order, after staging every one in a temp
/// file beside its target: creating, writing, or syncing any of them fails
/// before a single target changes. A publication failure (including a
/// create-only conflict) leaves earlier files written and later ones untouched;
/// the error names any files already published.
pub(crate) fn write_atomic_all(files: &[(&Path, &str, WriteMode)]) -> Result<()> {
    write_atomic_all_inner(files, None)
}

/// Stage every file, then verify the source config before publishing any of
/// them. The private sibling lock serializes comparison and publication with
/// other repo-config writers, including create-only init. External editors do
/// not honor this advisory lock; the comparison detects edits before it, not
/// edits racing with publication itself. `None` distinguishes an absent source
/// from an empty file.
pub(crate) fn write_atomic_all_if_unchanged(
    files: &[(&Path, &str, WriteMode)],
    config: &Path,
    source: Option<&str>,
) -> Result<()> {
    write_atomic_all_inner(files, Some((config, source)))
}

/// Serialize config publication with a persistent private sibling lock file.
/// Never unlink it: another writer may already have opened the same inode.
/// Opening the file requires only write/search access to the parent directory,
/// unlike flocking a directory descriptor. Never hold this across an await.
pub(crate) fn lock_config_write(path: &Path) -> Result<nix::fcntl::Flock<File>> {
    let parent = path.parent().ok_or_else(|| {
        OutrigError::Configuration(format!("path has no parent: {}", path.display()))
    })?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    fs::create_dir_all(parent).path_ctx("create directory", parent)?;
    let lock_path = config_lock_path(path)?;
    let lock = open_config_lock(&lock_path, parent)?;
    validate_config_lock(&lock, &lock_path)?;
    Ok(lock)
}

/// Native path components avoid collisions between non-UTF-8 config names.
fn config_lock_path(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        OutrigError::Configuration(format!("config path has no filename: {}", path.display()))
    })?;
    let mut lock = std::ffi::OsString::from(".");
    lock.push(name);
    lock.push(".outrig.lock");
    Ok(path.with_file_name(lock))
}

fn flock_config(file: File, lock_path: &Path) -> Result<nix::fcntl::Flock<File>> {
    use nix::fcntl::{Flock, FlockArg};
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(lock),
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => Err(OutrigError::Configuration(format!(
            "config write already in progress at {}; retry when the other writer finishes",
            lock_path.display()
        ))),
        Err((_, err)) => Err(std::io::Error::from(err)).path_ctx("lock config", lock_path),
    }
}

/// Initialize and lock the inode before publishing it. Existing entries are
/// never chmodded, truncated, or removed (only a verified staging alias is
/// removed). NONBLOCK also prevents FIFO opens
/// from waiting; NOFOLLOW refuses substituted symlinks.
fn open_config_lock(lock_path: &Path, parent: &Path) -> Result<nix::fcntl::Flock<File>> {
    use std::os::unix::fs::OpenOptionsExt as _;

    loop {
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags((libc::O_NOFOLLOW | libc::O_NONBLOCK) as _)
            .open(lock_path)
        {
            Ok(file) => return flock_config(file, lock_path),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).path_ctx("open config lock", lock_path),
        }
        let candidate = stage_config_lock(parent, lock_path)?;
        let lock = flock_config(candidate.as_file().try_clone()?, lock_path)?;
        match publish_config_lock(candidate.path(), lock_path, |from, to| {
            use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
            renameat2(AT_FDCWD, from, AT_FDCWD, to, RenameFlags::RENAME_NOREPLACE)
        }) {
            Ok(()) => {
                let lock = handoff_config_lock(candidate, lock, lock_path)?;
                validate_config_lock(&lock, lock_path)?;
                return Ok(lock);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err).path_ctx("publish config lock", lock_path),
        }
    }
}

/// Disarm unlink-on-drop as soon as publication succeeds. All descriptors
/// opened through the temporary dentry must close before alias cleanup, even
/// when reopening the final name or acquiring its flock fails.
fn handoff_config_lock(
    candidate: NamedTempFile,
    staging_lock: nix::fcntl::Flock<File>,
    lock_path: &Path,
) -> Result<nix::fcntl::Flock<File>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let (source, alias) = candidate.into_parts();
    alias.keep().map_err(|err| err.error)?;
    drop(source);
    let final_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(lock_path)
        .path_ctx("open published config lock", lock_path)?;
    drop(staging_lock);
    // A competitor can acquire the final lock during handoff. It can recover
    // our recorded alias; never unlink it here without holding the final lock.
    flock_config(final_file, lock_path)
}

fn stage_config_lock(parent: &Path, target: &Path) -> Result<NamedTempFile> {
    let mut candidate = tempfile::Builder::new()
        .prefix(".outrig-config-lock-")
        .suffix(".outrig.lock")
        .tempfile_in(parent)
        .path_ctx("stage config lock in", parent)?;
    candidate
        .as_file()
        .set_permissions(Permissions::from_mode(0o600))
        .path_ctx("chmod config lock", candidate.path())?;
    write_config_lock_record(&mut candidate, target)?;
    Ok(candidate)
}

const CONFIG_LOCK_MAGIC: &[u8] = b"outrig-config-lock-v1\n";

fn write_config_lock_record(candidate: &mut NamedTempFile, target: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let alias = candidate
        .path()
        .file_name()
        .expect("temp file has a name")
        .as_bytes();
    let mut record = CONFIG_LOCK_MAGIC.to_vec();
    record.extend_from_slice(&(alias.len() as u32).to_le_bytes());
    record.extend_from_slice(alias);
    record.extend_from_slice(target.file_name().expect("lock has a name").as_bytes());
    candidate.write_all(&record)?;
    candidate.as_file().sync_all()?;
    Ok(())
}

/// The record identifies the *only* extra link we may remove. No directory
/// enumeration is needed, including for a write/search-only config directory.
/// Empty single-link files from earlier versions remain valid, but unknown
/// contents and unrelated hard links are refused.
fn validate_config_lock(file: &File, path: &Path) -> Result<()> {
    use std::io::{Read as _, Seek as _};
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    let invalid = || {
        OutrigError::Configuration(format!(
            "config lock {} must be owned by this user with mode 0600 and be singly linked \
         (or have only its verified staging alias); invalid lock records are not modified",
            path.display()
        ))
    };
    let meta = file.metadata().path_ctx("stat config lock", path)?;
    if !meta.is_file()
        || meta.uid() != nix::unistd::geteuid().as_raw()
        || meta.mode() & 0o7777 != 0o600
        || meta.len() > 2048
    {
        return Err(invalid());
    }
    let mut reader = file;
    reader.rewind()?;
    let mut record = Vec::new();
    reader.take(2049).read_to_end(&mut record)?;
    let alias = if record.is_empty() {
        None
    } else {
        let rest = record.strip_prefix(CONFIG_LOCK_MAGIC).ok_or_else(invalid)?;
        let length = rest.get(..4).ok_or_else(invalid)?;
        let length = u32::from_le_bytes(length.try_into().expect("four bytes")) as usize;
        if length == 0 || length > 255 {
            return Err(invalid());
        }
        let name = rest.get(4..4 + length).ok_or_else(invalid)?;
        let target = rest.get(4 + length..).ok_or_else(invalid)?;
        let target_name = PathBuf::from(std::ffi::OsString::from_vec(target.to_vec()));
        if !matches!(
            target_name.components().collect::<Vec<_>>().as_slice(),
            [std::path::Component::Normal(_)]
        ) {
            return Err(invalid());
        }
        if target != path.file_name().expect("lock has a name").as_bytes() {
            // Casefolding (and other filesystem name equivalence) must be
            // proven by lookup, not guessed by Unicode or ASCII conversion.
            // Only a single-linked lock may use this compatibility path:
            // multi-link recovery still requires the exact recorded target.
            if meta.nlink() != 1 {
                return Err(invalid());
            }
            let recorded =
                fs::symlink_metadata(path.with_file_name(&target_name)).map_err(|_| invalid())?;
            if !recorded.is_file()
                || recorded.dev() != meta.dev()
                || recorded.ino() != meta.ino()
                || recorded.nlink() != 1
            {
                return Err(invalid());
            }
        }
        if name == path.file_name().expect("lock has a name").as_bytes()
            || name == target
            || !name.starts_with(b".outrig-config-lock-")
            || !name.ends_with(b".outrig.lock")
        {
            return Err(invalid());
        }
        let name = PathBuf::from(std::ffi::OsString::from_vec(name.to_vec()));
        if !matches!(
            name.components().collect::<Vec<_>>().as_slice(),
            [std::path::Component::Normal(_)]
        ) {
            return Err(invalid());
        }
        Some(path.with_file_name(name))
    };
    if meta.nlink() == 1 {
        return Ok(());
    }
    if meta.nlink() != 2 {
        return Err(invalid());
    }
    let alias = alias.ok_or_else(invalid)?;
    let staged = fs::symlink_metadata(&alias).map_err(|_| invalid())?;
    if !staged.is_file()
        || staged.dev() != meta.dev()
        || staged.ino() != meta.ino()
        || staged.uid() != meta.uid()
        || staged.mode() != meta.mode()
        || staged.nlink() != 2
        || staged.len() != meta.len()
    {
        return Err(invalid());
    }
    // Never open the alias: an open alias dentry would trigger NFS sillyrename.
    fs::remove_file(&alias).path_ctx("remove recovered config lock alias", &alias)?;
    if file.metadata()?.nlink() != 1 {
        return Err(invalid());
    }
    Ok(())
}

/// NFS and 9p can reject RENAME_NOREPLACE while supporting exclusive hard-link
/// publication. Both paths preserve an existing destination. The caller must
/// hand off to a descriptor opened through the final name before removing the
/// source. The lock record permits recovery if a publisher dies mid-handoff.
fn publish_config_lock(
    source: &Path,
    target: &Path,
    rename: impl FnOnce(&Path, &Path) -> std::result::Result<(), nix::errno::Errno>,
) -> std::io::Result<()> {
    match rename(source, target) {
        Ok(()) => Ok(()),
        Err(
            nix::errno::Errno::EINVAL | nix::errno::Errno::ENOSYS | nix::errno::Errno::EOPNOTSUPP,
        ) => fs::hard_link(source, target),
        Err(err) => Err(err.into()),
    }
}

/// Put the portable lock ignore rule in the generated repo config directory
/// before creating a lock there. Append rather than replacing user rules; an
/// existing symlink or non-regular file is refused, not followed or modified.
pub(crate) fn ignore_repo_config_locks(root: &Path) -> Result<()> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let parent = repo_config_path(root)
        .parent()
        .expect("repo config has a parent")
        .to_owned();
    fs::create_dir_all(&parent).path_ctx("create directory", &parent)?;
    let path = parent.join(".gitignore");
    // A correct read-only ignore file needs no append descriptor at all.
    let existing = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path);
    match existing {
        Ok(mut file) => {
            if !file.metadata()?.is_file() {
                return Err(OutrigError::Configuration(format!(
                    "{} must be a regular ignore file",
                    path.display()
                )));
            }
            let mut contents = Vec::new();
            file.read_to_end(&mut contents).path_ctx("read", &path)?;
            if contents
                .split(|&byte| byte == b'\n')
                .any(|line| line == b".*.outrig.lock")
            {
                return Ok(());
            }
        }
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied
            ) => {}
        Err(err) => return Err(err).path_ctx("read lock ignore rules", &path),
    }
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .path_ctx("open lock ignore rules for append", &path)?;
    if !file.metadata()?.is_file() {
        return Err(OutrigError::Configuration(format!(
            "{} must be a regular ignore file",
            path.display()
        )));
    }
    file.write_all(b"\n# Private config write locks must not be committed.\n.*.outrig.lock\n")
        .path_ctx("append lock ignore rule", &path)?;
    file.sync_all().path_ctx("sync", &path)?;
    Ok(())
}

fn write_atomic_all_inner(
    files: &[(&Path, &str, WriteMode)],
    check: Option<(&Path, Option<&str>)>,
) -> Result<()> {
    let staged = files
        .iter()
        .map(|&(path, contents, mode)| stage(path, contents, mode).map(|tmp| (tmp, path, mode)))
        .collect::<Result<Vec<_>>>()?;
    let _lock = if let Some((config, source)) = check {
        let lock = lock_config_write(config)?;
        let current = match fs::read(config) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(err).path_ctx("read", config),
        };
        if current.as_deref() != source.map(str::as_bytes) {
            return Err(OutrigError::Configuration(format!(
                "{} changed while image add was prompting; retry to use the updated config.",
                config.display()
            )));
        }
        Some(lock)
    } else {
        None
    };
    let mut published = Vec::new();
    for (tmp, path, mode) in staged {
        let result = match mode {
            WriteMode::Replace => tmp.persist(path).map(|_| ()).map_err(OutrigError::from),
            WriteMode::CreateOnly => match tmp.persist_noclobber(path) {
                Ok(_) => Ok(()),
                Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {
                    Err(OutrigError::Configuration(format!(
                        "{} already exists; pass --force to overwrite.",
                        path.display()
                    )))
                }
                Err(err) => Err(OutrigError::from(err)),
            },
        };
        if let Err(err) = result {
            if published.is_empty() {
                return Err(err);
            }
            return Err(OutrigError::Configuration(format!(
                "publishing {} failed: {err}; already written: {}. \
                 A retry may need --force to replace it",
                path.display(),
                published.join(", "),
            )));
        }
        published.push(path.display().to_string());
    }
    Ok(())
}

/// Whether publication may replace an existing directory entry. Create-only
/// staging also avoids adopting metadata from a target that appeared meanwhile.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteMode {
    CreateOnly,
    Replace,
}

/// `contents` in a synced temp file in `path`'s directory, created if
/// missing. Dropped instead of persisted, the temp file is removed.
///
/// For create-only publication, do not inspect the target: even if it appeared
/// while prompting, its metadata must not prevent the already-exists conflict.
///
/// The rename keeps the temp file's mode, so it is set here before any
/// content is written. A new target gets `0666` under the umask, as `open(2)`
/// would create it; a bare `NamedTempFile` is `0600`, which would hide a
/// checked-in `Dockerfile` from the group. An existing target keeps its own
/// mode and access ACL, so a forced rewrite resets nothing the user chose --
/// and the temp file starts `0600`, never broader than the target, so nobody
/// can open it in the window before it takes the target's mode and keep a
/// descriptor to what is written next.
fn stage(path: &Path, contents: &str, mode: WriteMode) -> Result<NamedTempFile> {
    let parent = path.parent().ok_or_else(|| {
        OutrigError::Configuration(format!("path has no parent: {}", path.display()))
    })?;
    std::fs::create_dir_all(parent).path_ctx("create directory", parent)?;
    // A directory cannot be replaced by a file rename. Refuse it while
    // staging, before an earlier file in write_atomic_all is published.
    // Inspect the entry itself: a symlink to a directory *can* be replaced.
    if mode == WriteMode::Replace
        && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
    {
        return Err(OutrigError::Configuration(format!(
            "{} is a directory; refusing to replace it",
            path.display()
        )));
    }
    let existing = if mode == WriteMode::Replace {
        std::fs::metadata(path).ok()
    } else {
        None
    };
    let mut tmp = match existing {
        Some(existing) => {
            let tmp = NamedTempFile::new_in(parent)?;
            // A new file takes its directory's group, which can be a broader one
            // than the target's: the group is part of who the mode and ACL grant
            // to, so it is restored first, and a rewrite that cannot is refused.
            if existing.gid() != tmp.as_file().metadata()?.gid() {
                nix::unistd::fchown(tmp.as_file(), None, Some(existing.gid().into()))
                    .map_err(std::io::Error::from)?;
            }
            copy_access_acl(path, tmp.as_file())?;
            tmp.as_file().set_permissions(existing.permissions())?;
            tmp
        }
        None => tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o666))
            .tempfile_in(parent)?,
    };
    tmp.write_all(contents.as_bytes())?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

/// Give `dst` the access ACL of `src`, or none when `src` has none. A file
/// created under a directory with a default ACL inherits its named entries,
/// which would grant readers `src` never had once a `chmod` unmasks them.
/// Filesystems without ACLs have nothing to copy.
fn copy_access_acl(src: &Path, dst: &File) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;

    const ACL: &std::ffi::CStr = c"system.posix_acl_access";
    let no_acl = |e: &Error| matches!(e.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP));
    let src = CString::new(src.as_os_str().as_bytes())
        .map_err(|e| Error::new(ErrorKind::InvalidInput, e))?;
    // The ACL can change size between the query and the read, so a read that
    // finds it grown asks again.
    let acl = loop {
        // SAFETY: `src` and `ACL` are NUL-terminated; a null buffer of length 0
        // asks for the size.
        let size = unsafe { libc::getxattr(src.as_ptr(), ACL.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            break Err(Error::last_os_error());
        }
        let mut acl = vec![0u8; size as usize];
        // SAFETY: as above, and `acl` is writable for the length passed.
        let len = unsafe {
            libc::getxattr(src.as_ptr(), ACL.as_ptr(), acl.as_mut_ptr().cast(), acl.len())
        };
        if len >= 0 {
            acl.truncate(len as usize);
            break Ok(acl);
        }
        let err = Error::last_os_error();
        if err.raw_os_error() != Some(libc::ERANGE) {
            break Err(err);
        }
    };
    let fd = dst.as_raw_fd();
    let err = match acl {
        Ok(acl) => {
            // SAFETY: `fd` is open, `ACL` is NUL-terminated, and `acl` is
            // readable for the length passed.
            let rc = unsafe {
                libc::fsetxattr(fd, ACL.as_ptr(), acl.as_ptr().cast(), acl.len(), 0)
            };
            return if rc == 0 { Ok(()) } else { Err(Error::last_os_error()) };
        }
        Err(err) => err,
    };
    if !no_acl(&err) {
        return Err(err);
    }
    // SAFETY: `fd` is open and `ACL` is NUL-terminated.
    if unsafe { libc::fremovexattr(fd, ACL.as_ptr()) } != 0 {
        let err = Error::last_os_error();
        if !no_acl(&err) {
            return Err(err);
        }
    }
    Ok(())
}

/// The repo config a command reads, and the repo it runs against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoConfig {
    /// The repo: the default workspace and the session's working directory.
    pub root: PathBuf,
    /// A `--config` file outside `.agents/outrig/`, read in place of the
    /// repo's own. `None` reads `<root>/.agents/outrig/config.toml`, which a
    /// config-less `outrig run` or `outrig mcp` does not have.
    pub file: Option<PathBuf>,
}

pub(crate) fn builtin_validation() -> outrig::config::ConfigValidationOptions<'static> {
    outrig::config::ConfigValidationOptions::new()
        .with_known_image_names(&crate::builtin_image::RESERVED_IMAGES)
}

impl RepoConfig {
    /// The repo at `root`, reading its own `.agents/outrig/config.toml`.
    pub fn at_root(root: PathBuf) -> Self {
        Self { root, file: None }
    }

    /// The file this reads.
    pub(crate) fn config_path(&self) -> PathBuf {
        self.file
            .clone()
            .unwrap_or_else(|| repo_config_path(&self.root))
    }

    /// `global` is the global config as [`resolve_global_config`] found it:
    /// `None` is a run without one, which is what a missing file amounts to.
    pub(crate) fn load(&self, global: Option<&Path>) -> Result<Config> {
        let cfg = self.load_unvalidated(global)?;
        cfg.validate_with(Some(&self.root), builtin_validation())?;
        Ok(cfg)
    }

    pub(crate) fn load_for_run(
        &self,
        global: Option<&Path>,
        agent_flag: Option<&str>,
        model_override: Option<&str>,
    ) -> Result<Config> {
        let cfg = self.load_unvalidated(global)?;
        cfg.validate_with(
            Some(&self.root), builtin_validation().with_run(agent_flag, model_override),
        )?;
        Ok(cfg)
    }

    pub(crate) fn load_for_build(&self, global: Option<&Path>) -> Result<Config> {
        let cfg = self.load_unvalidated(global)?;
        cfg.validate_with(Some(&self.root), builtin_validation().with_build())?;
        Ok(cfg)
    }

    /// Both files read and merged, with whatever either set aside reported
    /// before the caller validates: a key set aside can be why a rule then
    /// fails, and its warning is what explains that error.
    fn load_unvalidated(&self, global: Option<&Path>) -> Result<Config> {
        let mut cfg = match &self.file {
            Some(file) => Config::load_file_unvalidated(file, global),
            None => Config::load_unvalidated(&self.root, global),
        }?;
        report_config_warnings(&cfg);
        let mut library = crate::image_library::Library::scan(global);
        library.inject(&mut cfg);
        library.report();
        Ok(cfg)
    }
}

/// One `[outrig] warning:` line on stderr for each key the load of `cfg` set
/// aside. stderr because `outrig mcp` speaks JSON-RPC on stdout.
pub(crate) fn report_config_warnings(cfg: &Config) {
    for warning in cfg.warnings() {
        eprint_best_effort(format_args!("[outrig] warning: {warning}\n"));
    }
}

/// The repo config for `build`: `--config` when given (see
/// [`explicit_repo_config`]), else the walk up from `cwd`, where finding
/// nothing is [`OutrigError::NoRepoConfig`].
pub(crate) fn resolve_repo_config(override_path: Option<&Path>, cwd: &Path) -> Result<RepoConfig> {
    match override_path {
        Some(p) => explicit_repo_config(p, cwd),
        None => find_repo_root_from(cwd).map(RepoConfig::at_root),
    }
}

/// Like [`resolve_repo_config`] but finding no repo config is not an error.
/// `outrig run`/`outrig mcp` may run in a directory with no
/// `.agents/outrig/config.toml`. With no `--config` and nothing found up the
/// tree, `cwd` is the root, and `Config::load` treats its missing file as an
/// empty config merged over the global config.
pub(crate) fn resolve_repo_config_optional(
    override_path: Option<&Path>,
    cwd: &Path,
) -> Result<RepoConfig> {
    match override_path {
        Some(p) => explicit_repo_config(p, cwd),
        None => Ok(RepoConfig::at_root(repo_root_or_cwd(cwd)?)),
    }
}

/// `--config <path>`. The file has to exist: the flag names it outright, so
/// standing in an empty config would run a session it does not describe.
/// One at `<repo>/.agents/outrig/config.toml` is that repo's own, and means
/// what running from `<repo>` means. Any other is read on its own, for the
/// repo found from `cwd` as if no flag were given: where the file sits never
/// picks the directory mounted as the workspace.
///
/// The path is taken against `cwd` first, so the root is absolute. Taken as
/// written, `--config .agents/outrig/config.toml` has the empty path three
/// levels up, and the empty path is not the current directory to what
/// receives it: `Path::new("").exists()` is false, and a path joined to it
/// stays relative to wherever it is later opened from.
fn explicit_repo_config(path: &Path, cwd: &Path) -> Result<RepoConfig> {
    let file: PathBuf = cwd.join(path).components().collect();
    match fs::metadata(&file) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(not_an_existing_file(path)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Err(not_an_existing_file(path));
        }
        // A `stat` that failed for another reason (a directory it may not
        // search, say) says nothing about whether the file is there.
        Err(e) => {
            return Err(OutrigError::Configuration(format!(
                "--config {} cannot be read: {e}",
                path.display()
            )));
        }
    }
    if file.ends_with(REPO_CONFIG_REL) {
        let root = file.ancestors().nth(3).expect("an absolute path ending in \
            .agents/outrig/config.toml has a third ancestor");
        return Ok(RepoConfig::at_root(root.to_path_buf()));
    }
    Ok(RepoConfig {
        root: repo_root_or_cwd(cwd)?,
        file: Some(file),
    })
}

fn not_an_existing_file(path: &Path) -> OutrigError {
    OutrigError::Configuration(format!(
        "--config {} is not an existing file",
        path.display()
    ))
}

/// The repo found from `cwd`, else `cwd` when there is none. A config the walk
/// refused is an error, not a config-less run.
fn repo_root_or_cwd(cwd: &Path) -> Result<PathBuf> {
    match find_repo_root_from(cwd) {
        Err(OutrigError::NoRepoConfig) => Ok(cwd.to_path_buf()),
        found => found,
    }
}

/// Refuse a workspace no config declared when it is the invoking user's home
/// directory or a directory above it. Such a workspace is outrig's own pick --
/// the repo root, which a run from `~`, an MCP client started in `/`, or a
/// stray `~/.agents/outrig/config.toml` can make that directory -- and it
/// would put `~/.ssh` and `~/.gnupg` in the sandbox. A declared
/// `[workspace] host-path` is the user's pick, and the caller does not ask.
pub(crate) fn refuse_home_workspace(workspace: &Path, repo_root: &Path) -> Result<()> {
    match BaseDirs::new() {
        Some(dirs) => refuse_home_workspace_with(workspace, dirs.home_dir(), repo_root),
        None => Ok(()),
    }
}

/// [`refuse_home_workspace`] against an explicit `home`. Both paths are
/// compared canonicalized, so a symlink or a `..` cannot spell its way past;
/// one that will not canonicalize is compared as written.
fn refuse_home_workspace_with(workspace: &Path, home: &Path, repo_root: &Path) -> Result<()> {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (workspace, home) = (canonical(workspace), canonical(home));
    if !home.starts_with(&workspace) {
        return Ok(());
    }
    let what = if workspace == home {
        "your home directory".to_string()
    } else {
        format!("above your home directory ({})", home.display())
    };
    let why = implicit_workspace_origin(repo_root);
    Err(OutrigError::Configuration(format!(
        "refusing to mount {} as the workspace: it is {what}, and {why}\n\
         help: run outrig from a project directory, or declare [workspace] host-path \
         to mount it on purpose",
        workspace.display()
    )))
}

/// Refuse a workspace whose *resolved* host path contains `:`, podman's bind-mount
/// field separator.
///
/// Config validation refuses a `:` in a `host-path` as written, which is a
/// config error wherever the config is read. This is the other half: a path
/// that spells none can still resolve through a directory whose name has one
/// -- the repo root for the built-in `.`, or the declaring file's directory
/// for a relative value -- and the resolved path is what becomes the `-v`.
///
/// It lives here, and not in validation, because it is a fact about this
/// launch rather than about the config: `outrig mcp --attach` borrows a
/// running container and serializes no mount at all, so a session started
/// from such a directory is none of its business. Every launch that does
/// mount asks, before the image is acquired, so the diagnostic arrives in
/// place of podman's -- which would come after the build and name neither the
/// workspace nor the directory the colon is in.
///
/// Why that path is the workspace is read off `workspace`, not guessed: a
/// declared `host-path` is the config's pick and is named with the file that
/// declared it, since telling its author to run from somewhere else would be
/// advice that cannot work -- a file-relative value resolves against that
/// file's directory wherever outrig is invoked from. Only an undeclared
/// workspace is outrig's own pick, and only it gets the
/// [`implicit_workspace_origin`] explanation and the cwd advice that follows
/// from it.
pub(crate) fn refuse_workspace_field_separator(
    resolved: &Path,
    workspace: &Workspace,
    repo_root: &Path,
) -> Result<()> {
    if !resolved.as_os_str().as_encoded_bytes().contains(&b':') {
        return Ok(());
    }
    let (origin, help) = match workspace.declared_host_path() {
        // Declared. Validation already refused a `:` this value spelled, so
        // the colon is in what it resolved *through*: the directory of the
        // file that declared it, or the repo root when nothing did.
        Some(declared) => (
            format!(
                "[workspace] host-path {}{} resolves there",
                declared.display(),
                declared_in_clause(workspace.config_source())
            ),
            "help: podman offers no way to escape one, so point [workspace] host-path at a \
             directory whose path has none",
        ),
        // Undeclared, so the path is outrig's own pick and the cwd is one of
        // the two things that can have made it.
        None => (
            implicit_workspace_origin(repo_root),
            "help: podman offers no way to escape one, so run outrig from a directory whose \
             path has no `:`, or declare [workspace] host-path pointing at one",
        ),
    };
    Err(OutrigError::Configuration(format!(
        "refusing to mount {} as the workspace: its path contains `:`, which podman reads \
         as the field separator of a `-v <host>:<container>[:<options>]` value, so the mount \
         would be refused at launch; {origin}\n{help}",
        resolved.display()
    )))
}

/// ` declared in <file>` for a diagnostic, or nothing when no config file
/// declared the value: a `--volume`, or one a library caller built.
fn declared_in_clause(source: Option<&ConfigSource>) -> String {
    source.map_or_else(String::new, |source| {
        format!(" declared in {}", source.config_path().display())
    })
}

/// What made `repo_root` the workspace when no config declared one, for a
/// refusal to name: the repo config at the root, or no repo config at all, which
/// leaves the current directory.
fn implicit_workspace_origin(repo_root: &Path) -> String {
    let repo_cfg = repo_config_path(repo_root);
    if repo_cfg.is_file() {
        format!("{} makes it the repo root", repo_cfg.display())
    } else {
        "no repo config was found, so it is the current directory".to_string()
    }
}

/// Symbolic links [`resolve_lenient`] follows before it gives up: the kernel's
/// own limit (`MAXSYMLINKS`).
const MAX_SYMLINKS: usize = 40;

/// Canonicalize `p` even when it does not exist. Components are resolved left
/// to right, so a symlink is followed before any `..` after it is applied; a
/// component that does not exist is kept as written, and a later `..` pops it.
/// Fails when `p` passes through more than [`MAX_SYMLINKS`] links, and on any
/// lookup error other than a missing entry: a walk that could not see a name
/// cannot vouch for where the path leads.
pub(crate) fn canonical_or_normalized(p: &Path) -> Result<PathBuf> {
    Ok(resolve_lenient(p)?.0)
}

/// [`canonical_or_normalized`], plus the directory each name `p` passes
/// through is looked up in.
///
/// The walk expands links itself, one name at a time, instead of handing each
/// to `std::fs::canonicalize`: that call resolves a whole chain behind a link
/// at once, so the directories a link's *target* passes through would go
/// unseen. Here a link's target is spliced in front of the names still to
/// come, and each name in it is looked up -- and recorded -- like one spelled
/// in `p`. A link whose target is missing is followed the same way, which puts
/// the directory its target would be created in on the list. Running out of
/// links is an error, not a guess at where the path ends up, and so is a name
/// that could not be looked up for any reason but its absence.
pub(crate) fn resolve_lenient(p: &Path) -> Result<(PathBuf, Vec<PathBuf>)> {
    use std::collections::VecDeque;
    use std::ffi::OsString;

    let absolute = if p.is_absolute() {
        p.to_path_buf()
    } else {
        current_dir()?.join(p)
    };
    let mut pending: VecDeque<OsString> = absolute.iter().map(OsString::from).collect();
    let mut resolved = PathBuf::new();
    let mut lookups = Vec::new();
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        if part == "/" {
            resolved = PathBuf::from("/");
        } else if part == "." {
        } else if part == ".." {
            resolved.pop();
        } else {
            let next = resolved.join(&part);
            lookups.push(resolved.clone());
            match fs::symlink_metadata(&next) {
                Ok(meta) if meta.is_symlink() => {
                    links += 1;
                    if links > MAX_SYMLINKS {
                        return Err(OutrigError::Configuration(format!(
                            "{} passes through more than {MAX_SYMLINKS} symbolic links",
                            p.display()
                        )));
                    }
                    let target = fs::read_link(&next).path_ctx("read symlink", &next)?;
                    for piece in target.iter().rev() {
                        pending.push_front(piece.to_os_string());
                    }
                }
                Ok(_) => resolved = next,
                Err(e) if e.kind() == ErrorKind::NotFound => resolved = next,
                Err(e) => return Err(e).path_ctx("stat", &next),
            }
        }
    }
    Ok((resolved, lookups))
}

/// Where a read-write mount lets an agent rewrite the global config, from the
/// path as spelled. The next session reads that spelling through the kernel,
/// not through [`canonical_or_normalized`], so it can land elsewhere than the
/// guard looked.
struct GlobalConfigReach {
    library_root: PathBuf,
    project_roots: Vec<PathBuf>,
    library: Vec<PathBuf>,
    spelled: PathBuf,
    resolved: PathBuf,
    /// The directory each name in the path is looked up in. An agent that can
    /// write one can replace that name with a symlink, a missing one (which a
    /// `..` after it pops without the agent in the way) and `config.toml`
    /// itself included. A name inside a symlink's target counts too, as does
    /// the name a dangling target would be created under.
    lookups: Vec<PathBuf>,
}

impl GlobalConfigReach {
    fn of(spelled: &Path) -> Result<Self> {
        let (resolved, lookups) = resolve_lenient(spelled)?;
        // Library image.toml files carry operator-trusted mounts and security
        // too. Protect the tree, including symlinked projects/manifests.
        let root = crate::image_library::root(spelled);
        let (library_root, mut library) = resolve_lenient(&root)?;
        library.push(library_root.clone());
        let mut project_roots = Vec::new();
        match fs::read_dir(&root) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.path_ctx("read image library", &root)?;
                    let kind = entry.file_type().path_ctx("stat image project", entry.path())?;
                    if !kind.is_dir() && !kind.is_symlink() {
                        continue;
                    }
                    // A dangling link can become a trusted project next session.
                    // Protect its target and every lookup directory now, not only
                    // after an agent has been allowed to create that target.
                    let (target, lookups) = resolve_lenient(&entry.path())?;
                    // Project code is trusted too, not just its manifest. A
                    // mount of a child directory must not let an agent rewrite
                    // code that will run with the project's host-mount grants.
                    project_roots.push(target.clone());
                    library.push(target);
                    library.extend(lookups);
                    if entry.path().is_dir() {
                        let (target, lookups) = resolve_lenient(&entry.path().join("image.toml"))?;
                        library.push(target);
                        library.extend(lookups);
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).path_ctx("read image library", &root),
        }
        Ok(Self {
            library_root,
            project_roots,
            library,
            spelled: spelled.to_path_buf(),
            resolved,
            lookups,
        })
    }

    /// Why an agent with `host` mounted read-write could rewrite the global
    /// config, if it could.
    fn rewritable_through(&self, host: &Path) -> Option<String> {
        if self.resolved.starts_with(host) {
            return Some(format!(
                "it is read-write and covers the global config ({})",
                self.resolved.display()
            ));
        }
        if let Some(dir) = self.lookups.iter().find(|d| d.starts_with(host)) {
            return Some(format!(
                "it is read-write and covers {}, which the global config path ({}) is looked up \
                 through, so an agent could redirect it by replacing a component",
                dir.display(),
                self.spelled.display()
            ));
        }
        (host.starts_with(&self.library_root)
            || self.project_roots.iter().any(|p| host.starts_with(p))
            || self.library.iter().any(|p| p.starts_with(host)))
            .then(|| format!(
                "it is read-write and can change the user image library ({})",
                self.library_root.display()
            ))
    }
}

/// The warning for a global config with more than one name, if it has them.
///
/// The guards compare pathnames (see [`GlobalConfigReach`]), and a hard link is
/// another directory entry for the same inode: one inside a read-write mount is
/// invisible to them, and a write through it (`>>`, or `open(O_WRONLY)` without
/// replacing the file) rewrites the global config. Finding the other names
/// takes a walk of the filesystem, which a startup check should not do, and
/// refusing would have to apply to every session because the alias's location
/// is unknown -- a file can have several names for reasons that have nothing to
/// do with a project. So this says so and leaves the launch alone. A missing
/// file, or one that cannot be examined, has nothing to say.
fn global_config_link_warning(global: &Path) -> Option<String> {
    let links = fs::metadata(global).ok().filter(|m| m.is_file())?.nlink();
    (links > 1).then(|| {
        format!(
            "the global config ({}) has {links} hard links; outrig cannot tell whether one is \
             inside a read-write mount, where an agent could rewrite the file through it \
             (keep the global config a single-link file)",
            global.display()
        )
    })
}

/// Print [`global_config_link_warning`] for `global` as an `[outrig] warning:`
/// line on stderr, which `outrig mcp` leaves free of JSON-RPC.
pub(crate) fn warn_if_global_config_is_hard_linked(global: Option<&Path>) {
    if let Some(warning) = global.and_then(global_config_link_warning) {
        eprint_best_effort(format_args!("[outrig] warning: {warning}\n"));
    }
}

/// Refuse a workspace no config declared when it is read-write over the global
/// config: its file, its directory, or a directory its path is looked up
/// through (see [`GlobalConfigReach`]). A file that is not there yet counts,
/// since an agent could create it. Like [`refuse_home_workspace`], this is about
/// outrig's own pick -- the repo root, or the current directory -- so the caller
/// asks only when `[workspace] host-path` is declared nowhere: the global
/// config's own is the operator's choice, and a repo's is judged by
/// [`pin_repo_declared_mounts`].
pub(crate) fn refuse_workspace_covering_global_config(
    workspace: &Path,
    repo_root: &Path,
    global_cfg: Option<&Path>,
) -> Result<()> {
    let Some(global) = global_cfg.map(GlobalConfigReach::of).transpose()? else {
        return Ok(());
    };
    let workspace = canonical_or_normalized(workspace)?;
    let Some(reason) = global.rewritable_through(&workspace) else {
        return Ok(());
    };
    Err(OutrigError::Configuration(format!(
        "refusing to mount {} as the workspace: {reason}, and {}\n\
         help: run outrig from a project directory that does not hold the global config, \
         or declare [workspace] host-path in the global config to mount it on purpose",
        workspace.display(),
        implicit_workspace_origin(repo_root)
    )))
}

/// Refuse an extra mount whose *resolved* host path contains `:`.
///
/// The companion to [`refuse_workspace_field_separator`], and there for the
/// same reason: config validation refuses a `:` an entry spelled, but a
/// relative `host-path` resolves against the directory of the file that
/// declared it (or the repo root), and it is the resolved path that becomes
/// the `-v`. Both the primary workspace's extra mounts and every sidecar's
/// are checked, since one builder renders them all.
///
/// Named as resolved, which is where the colon is, with the entry as written
/// beside it so the line to edit is identifiable.
pub(crate) fn refuse_mount_field_separators(cfg: &Config, repo_root: &Path) -> Result<()> {
    let workspace = cfg.workspace.mounts.iter().map(|m| ("mount".to_string(), m));
    let sidecars = cfg.sidecars.iter().flat_map(|(name, sc)| {
        sc.mounts
            .iter()
            .map(move |m| (format!("sidecar {name:?} mount"), m))
    });
    for (what, mount) in workspace.chain(sidecars) {
        let resolved = mount.resolved_host_path(repo_root);
        if !resolved.as_os_str().as_encoded_bytes().contains(&b':') {
            continue;
        }
        // A `--volume` carries no file. Its own parser splits on `:`, so the
        // colon is in what the path resolved through.
        let declared = declared_in_clause(mount.config_source());
        return Err(OutrigError::Configuration(format!(
            "refusing {what} host-path {}{declared}: it resolves to {}, which contains `:` \
             -- podman reads that as the field separator of a `-v \
             <host>:<container>[:<options>]` value, so the mount would be refused at launch\n\
             help: podman offers no way to escape one; point it at a path with no `:` in it",
            mount.host_path().display(),
            resolved.display()
        )));
    }
    Ok(())
}

/// A repo-declared mount [`pin_repo_declared_mounts`] validated: the
/// canonical host path the guard saw, which is what the launch now binds.
#[derive(Debug, Clone)]
pub(crate) struct PinnedMount {
    kind: PinnedMountKind,
    host: PathBuf,
    /// The config file that declared the mount, or `None` for the default
    /// workspace, which no file declared.
    source: Option<PathBuf>,
}

/// What a pinned mount is: how a refusal names it, and which container binds
/// it. The primary binds the workspace and the `[[workspace.mounts]]`
/// entries; a sidecar binds the entries its own block declared, plus the
/// workspace when it has a view onto it.
#[derive(Debug, Clone)]
pub(crate) enum PinnedMountKind {
    /// The workspace no config declared, which outrig picked itself.
    Workspace,
    /// A `[workspace] host-path` a repo config declared.
    WorkspaceHostPath,
    /// A `[[workspace.mounts]]` entry.
    WorkspaceMount,
    /// A `[[sidecars.<name>.mounts]]` entry, named by its sidecar.
    SidecarMount(String),
}

impl PinnedMountKind {
    /// Whether the sidecar `name` binds a mount of this kind: the entries its
    /// own block declared, and the workspace when `workspace` says it has a
    /// view onto it. The `[[workspace.mounts]]` entries are the primary's
    /// alone.
    fn bound_by_sidecar(&self, name: &str, workspace: bool) -> bool {
        match self {
            Self::Workspace | Self::WorkspaceHostPath => workspace,
            Self::WorkspaceMount => false,
            Self::SidecarMount(sidecar) => sidecar == name,
        }
    }
}

impl std::fmt::Display for PinnedMountKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Workspace => f.write_str("workspace"),
            Self::WorkspaceHostPath => f.write_str("workspace host-path"),
            Self::WorkspaceMount => f.write_str("mount"),
            Self::SidecarMount(name) => write!(f, "sidecar {name:?} mount"),
        }
    }
}

impl PinnedMount {
    /// The canonical host path the guard validated.
    pub(crate) fn host(&self) -> &Path {
        &self.host
    }
}


/// Run the guards for a workspace no config declared, and pin it: the returned
/// mount names the canonical path the guards saw, which the caller binds in
/// place of the spelled one. Podman resolves a spelled path again when the
/// container starts, and a concurrent session's agent that can write one of its
/// components could swap in a symlink to the home directory or the global
/// config's by then (#621). A component replaced outright is what
/// [`recheck_pinned_mounts`] catches, just before the container starts.
pub(crate) fn pin_default_workspace(
    workspace: &Path,
    repo_root: &Path,
    global_cfg: Option<&Path>,
) -> Result<PinnedMount> {
    let canonical = canonical_or_normalized(workspace)?;
    refuse_home_workspace(&canonical, repo_root)?;
    refuse_workspace_covering_global_config(&canonical, repo_root, global_cfg)?;
    if canonical.to_str().is_none() {
        // The bind is serialized through `display()`, which would name a
        // different directory than the one checked.
        return Err(OutrigError::Configuration(format!(
            "refusing to mount {} as the workspace: it resolves to a path that is not valid \
             UTF-8, which cannot be bound faithfully\n\
             help: run outrig from a project directory whose path is valid UTF-8",
            canonical.display()
        )));
    }
    Ok(PinnedMount {
        kind: PinnedMountKind::Workspace,
        host: canonical,
        source: None,
    })
}

/// Refuse a repo-declared host path that reaches the operator's own files. The
/// repo config sits in the read-write workspace, so an agent can edit it for
/// the next session; a repo `[workspace] host-path`, `[[workspace.mounts]]` or
/// sidecar mount covering the home directory (or one above it), or read-write
/// covering the global config file, its directory, or a directory its path is
/// looked up through (see [`GlobalConfigReach`]), would let that agent
/// rewrite the global config the repo is not trusted to carry. A
/// global-declared entry is the operator's own choice, and a hand-built one
/// (`--volume`) carries no source. Neither does an undeclared workspace, which is
/// outrig's own pick: [`refuse_workspace_covering_global_config`] asks about it.
///
/// What passes is *pinned*: each checked entry's host path is replaced by the
/// canonical path the check saw, so a symlink the agent swaps afterwards
/// cannot redirect the bind (#604). A component that is replaced outright
/// is what [`recheck_pinned_mounts`] catches, just before the container starts.
///
/// The pin changes where a directory is mounted from, never where the
/// container shows it. A mount whose config left out its container path
/// appears at its host path as written, so that path is declared before the
/// host path is pinned. So is the workspace's when the pin moves it, the
/// config has a binding, and `starts_bindings` says the launch starts the
/// config's bindings, which put the workspace at its host path. The harness
/// accepts a container path that resolves on the host to the directory
/// mounted there, so a binding handed the path as written names files the
/// agent can open.
pub(crate) fn pin_repo_declared_mounts(
    cfg: &mut Config,
    repo_root: &Path,
    global_cfg: Option<&Path>,
    starts_bindings: bool,
) -> Result<Vec<PinnedMount>> {
    let home = BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    pin_repo_declared_mounts_with(cfg, repo_root, home.as_deref(), global_cfg, starts_bindings)
}

/// [`pin_repo_declared_mounts`] against an explicit `home` (`None` skips the
/// home rule). Paths are compared canonicalized, as in
/// [`refuse_home_workspace_with`].
fn pin_repo_declared_mounts_with(
    cfg: &mut Config,
    repo_root: &Path,
    home: Option<&Path>,
    global_cfg: Option<&Path>,
    starts_bindings: bool,
) -> Result<Vec<PinnedMount>> {
    let home = home.map(canonical_or_normalized).transpose()?;
    let global = global_cfg.map(GlobalConfigReach::of).transpose()?;
    let mut pinned = Vec::new();
    let mut check = |kind: PinnedMountKind,
                     source: Option<&ConfigSource>,
                     host: PathBuf,
                     access: MountAccess|
     -> Result<Option<PathBuf>> {
        let Some(source) = source.filter(|s| {
            !matches!(
                s,
                ConfigSource::Global { .. } | ConfigSource::Project { .. }
            )
        }) else {
            return Ok(None);
        };
        let host = canonical_or_normalized(&host)?;
        let reason = if let Some(why) =
            reaches_the_operators_files(&host, access, home.as_deref(), global.as_ref())
        {
            why
        } else if host.to_str().is_none() {
            // The bind is serialized through `display()`, which would name a
            // different directory than the one checked.
            "it resolves to a path that is not valid UTF-8, which cannot be bound faithfully"
                .to_string()
        } else {
            pinned.push(PinnedMount {
                kind,
                host: host.clone(),
                source: Some(source.config_path()),
            });
            return Ok(Some(host));
        };
        Err(repo_declared_refusal(&kind.to_string(), &host, source, &reason))
    };
    let bound = starts_bindings && (!cfg.bindings.is_empty() || !cfg.plugins.is_empty());
    let workspace = &mut cfg.workspace;
    if let Some(host) = check(
        PinnedMountKind::WorkspaceHostPath,
        workspace.config_source(),
        workspace.resolved_host_path(repo_root),
        MountAccess::ReadWrite,
    )? {
        // Only a moved path: with every binding refused, the harness leaves
        // the workspace at `/workspace`, and one the pin did not move stays.
        let shown = lexical(&workspace.resolved_host_path(repo_root));
        if bound && workspace.declared_container_path().is_none() && shown != host {
            workspace.set_container_path(shown);
        }
        workspace.set_host_path(host);
    }
    for m in &mut workspace.mounts {
        if let Some(host) = check(
            PinnedMountKind::WorkspaceMount,
            m.config_source(),
            m.resolved_host_path(repo_root),
            m.access(),
        )? {
            m.set_container_path(m.resolved_container_path(repo_root));
            m.set_host_path(host);
        }
    }
    for (name, sc) in &mut cfg.sidecars {
        for m in &mut sc.mounts {
            if let Some(host) = check(
                PinnedMountKind::SidecarMount(name.clone()),
                m.config_source(),
                m.resolved_host_path(repo_root),
                m.access(),
            )? {
                m.set_container_path(m.resolved_container_path(repo_root));
                m.set_host_path(host);
            }
        }
    }
    Ok(pinned)
}

/// Why a repo-declared host path may not be mounted: it reaches the
/// operator's own files. `host` and `home` are both canonical, as the home
/// rule compares them; only a read-write mount is asked about the global
/// config, since a read-only one cannot rewrite it.
fn reaches_the_operators_files(
    host: &Path,
    access: MountAccess,
    home: Option<&Path>,
    global: Option<&GlobalConfigReach>,
) -> Option<String> {
    if home.is_some_and(|home| home.starts_with(host)) {
        return Some("it is your home directory or above it".to_string());
    }
    if access != MountAccess::ReadWrite {
        return None;
    }
    global.and_then(|global| global.rewritable_through(host))
}

/// The refusal of `what` at `host`, which `source` declared, for `reason`:
/// one wording for every launch that holds a repo config to these rules.
fn repo_declared_refusal(
    what: &str,
    host: &Path,
    source: &ConfigSource,
    reason: &str,
) -> OutrigError {
    OutrigError::Configuration(format!(
        "refusing {what} {} declared in {}: {reason}, so an agent could edit files \
         that govern the next session\n\
         help: a repo config may not do this; declare it in the global config if you \
         mean it, or pass --volume",
        host.display(),
        source.config_path().display()
    ))
}

/// Refuse a repo-declared host path that reaches the operator's own files,
/// for a launch that mounts none of them itself: `outrig run-new
/// <script.py>`, whose sessions are the host program's and mount what it asks
/// for, never the configuration's workspace or its mounts.
///
/// The program is shown both, as `outrig.config()`, and mounting what the
/// configuration names is one thing a program is written to do -- so a repo
/// config that names the home directory, or the global config read-write,
/// reaches the next session's agent through it. What a repository declares is
/// held to [`pin_repo_declared_mounts`]' rules, with its wording, before the
/// program starts (#646).
///
/// Nothing is pinned, and a path that is not UTF-8 is not refused: outrig
/// binds none of these paths, so there is no bind to hold to the path checked
/// nor one to render it. A program that mounts a path it was shown names it
/// itself, and the session it asks for checks what it named.
pub(crate) fn refuse_repo_declared_mounts(
    cfg: &Config,
    repo_root: &Path,
    global_cfg: Option<&Path>,
) -> Result<()> {
    let home = BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    refuse_repo_declared_mounts_with(cfg, repo_root, home.as_deref(), global_cfg)
}

/// [`refuse_repo_declared_mounts`] against an explicit `home` (`None` skips
/// the home rule), as [`pin_repo_declared_mounts_with`] is.
fn refuse_repo_declared_mounts_with(
    cfg: &Config,
    repo_root: &Path,
    home: Option<&Path>,
    global_cfg: Option<&Path>,
) -> Result<()> {
    let home = home.map(canonical_or_normalized).transpose()?;
    let global = global_cfg.map(GlobalConfigReach::of).transpose()?;
    for (what, source, host, access) in declared_host_paths(cfg, repo_root) {
        let Some(source) = source.filter(|s| {
            !matches!(
                s,
                ConfigSource::Global { .. } | ConfigSource::Project { .. }
            )
        }) else {
            continue;
        };
        let host = canonical_or_normalized(&host)?;
        if let Some(reason) =
            reaches_the_operators_files(&host, access, home.as_deref(), global.as_ref())
        {
            return Err(repo_declared_refusal(&what, &host, source, &reason));
        }
    }
    Ok(())
}

/// Every host path `cfg` declares for a bind mount -- the workspace's, each
/// `[[workspace.mounts]]` entry's, and each sidecar mount's -- as what a
/// diagnostic calls it, what declared it, where it resolves, and how it would
/// be mounted. The workspace is always read-write.
fn declared_host_paths<'a>(
    cfg: &'a Config,
    repo_root: &'a Path,
) -> impl Iterator<Item = (String, Option<&'a ConfigSource>, PathBuf, MountAccess)> + 'a {
    let workspace = std::iter::once((
        "workspace host-path".to_string(),
        cfg.workspace.config_source(),
        cfg.workspace.resolved_host_path(repo_root),
        MountAccess::ReadWrite,
    ));
    let mounts = cfg.workspace.mounts.iter().map(move |m| {
        (
            "mount".to_string(),
            m.config_source(),
            m.resolved_host_path(repo_root),
            m.access(),
        )
    });
    let sidecars = cfg.sidecars.iter().flat_map(move |(name, sidecar)| {
        sidecar.mounts.iter().map(move |m| {
            (
                format!("sidecar {name:?} mount"),
                m.config_source(),
                m.resolved_host_path(repo_root),
                m.access(),
            )
        })
    });
    workspace.chain(mounts).chain(sidecars)
}

/// `path` with `.` and `..` resolved textually, as the harness places a
/// directory in the container.
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut resolved = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            c => resolved.push(c),
        }
    }
    resolved
}

/// Refuse a launch whose pinned mount no longer resolves to the path the guard
/// validated. Run right before the container starts, after the image work that
/// can take minutes: a symlink swap is already defeated by the pin, but an
/// agent replacing a parent directory is seen here.
///
/// Takes an iterator rather than the whole list: the primary passes every
/// pinned mount, while a sidecar -- which starts later, and for `/sidecar
/// add` much later -- passes the ones it is about to bind
/// ([`pinned_mounts_for_sidecar`]).
pub(crate) fn recheck_pinned_mounts<'a>(
    pinned: impl IntoIterator<Item = &'a PinnedMount>,
) -> Result<()> {
    for p in pinned {
        let now = canonical_or_normalized(&p.host)?;
        if now != p.host {
            let declared = p
                .source
                .as_ref()
                .map_or_else(String::new, |s| format!(" declared in {}", s.display()));
            return Err(OutrigError::Configuration(format!(
                "refusing {} {}{declared}: it now resolves to {}, so a component of it \
                 was replaced after it was checked",
                p.kind,
                p.host.display(),
                now.display()
            )));
        }
    }
    Ok(())
}

/// The pinned mounts one sidecar's launch binds: the entries its own block
/// declared, and the workspace when `mounts_workspace` says it has a view onto
/// it. Each sidecar is created after the primary is already running -- after
/// its own image work, or, through `/sidecar add`, minutes into the session --
/// so [`recheck_pinned_mounts`] runs over these when it starts rather than
/// only when the primary did (#732).
pub(crate) fn pinned_mounts_for_sidecar<'a>(
    pinned: &'a [PinnedMount],
    name: &str,
    mounts_workspace: bool,
) -> impl Iterator<Item = &'a PinnedMount> {
    pinned
        .iter()
        .filter(move |p| p.kind.bound_by_sidecar(name, mounts_workspace))
}

/// Build context for one of outrig's built-in images, under the user cache
/// directory. A subdirectory per image: the content hash covers the whole
/// context, so two built-ins sharing a directory would bust each other's tag.
pub(crate) fn builtin_image_dir(name: &str) -> PathBuf {
    if let Some(dirs) = ProjectDirs::from("", "", "outrig") {
        return dirs.cache_dir().join("builtin-images").join(name);
    }
    std::env::temp_dir()
        .join("outrig-builtin-images")
        .join(name)
}

/// Look up the default root; only launch paths ask to create an absent temporary fallback.
pub(crate) fn default_session_root(create: bool) -> Result<PathBuf> {
    default_session_root_with(ProjectDirs::from("", "", "outrig"), create)
}

fn default_session_root_with(dirs: Option<ProjectDirs>, create: bool) -> Result<PathBuf> {
    if let Some(dirs) = dirs {
        return Ok(dirs.data_dir().join("sessions"));
    }
    if create {
        outrig::fallback_session_root()
    } else {
        outrig::locate_fallback_session_root()
    }
}

/// Where the global config is, unchecked: `init` and `config init` write it
/// there, so with nowhere to put it they stop. A command that reads it goes
/// through [`resolve_global_config`].
pub(crate) fn global_config_path(override_path: Option<&Path>) -> Result<PathBuf> {
    locate_global_config(override_path).ok_or_else(|| {
        OutrigError::Configuration(
            "nowhere to put the global config: there is no absolute XDG_CONFIG_HOME and no \
             absolute home directory\n\
             help: pass --global-config <path>, or set HOME to an absolute path"
                .to_string(),
        )
    })
}

/// [`global_config_path`] for a command that reads the file. `--global-config`
/// names a file outright, so one that does not exist is an error, not an empty
/// config for a typo to run on; only the default may be missing. Anything that
/// does exist is left to the read, which reports a directory or a file it
/// cannot open, and reads `/dev/null` as empty. Call it where the file is about
/// to be read: a command that never reads it never checks the flag.
///
/// `None` is no global config at all: with no flag, no absolute
/// `XDG_CONFIG_HOME`, and no absolute home directory there is no default
/// location, and the command runs as it does when the default file is missing.
pub(crate) fn resolve_global_config(override_path: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(path) = override_path
        && matches!(path.try_exists(), Ok(false))
    {
        return Err(OutrigError::Configuration(format!(
            "--global-config {} does not exist",
            path.display()
        )));
    }
    Ok(locate_global_config(override_path))
}

/// The global config at `path` alone, as [`Config::load_global`] reads it, or
/// an empty one when there is no global config.
pub(crate) fn load_global_or_empty(path: Option<&Path>) -> Result<Config> {
    path.map_or_else(|| Ok(Config::default()), Config::load_global)
}

/// What [`global_config_path`] and [`resolve_global_config`] share: where the
/// global config is -- the flag, else what the environment names -- or `None`
/// when nothing names a place.
fn locate_global_config(override_path: Option<&Path>) -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = BaseDirs::new().map(|b| b.home_dir().to_path_buf());
    global_config_path_with(override_path, xdg.as_deref(), home.as_deref())
}

/// [`locate_global_config`] over explicit values: `--global-config`, else
/// `<xdg_config_home>/outrig/config.toml`, else `<home>/.outrig/config.toml`.
///
/// The flag is taken as given, a relative one included, as `--config` is. An
/// `XDG_CONFIG_HOME` or home that is not absolute is no location: joined onto
/// the working directory, it would make the global config -- the file that may
/// declare what a repo config may not, such as a provider's `api-key` --
/// whichever file the directory holds. The XDG Base Directory Specification has
/// an implementation ignore a relative `XDG_CONFIG_HOME` and read an empty one
/// as unset.
fn global_config_path_with(
    override_path: Option<&Path>,
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = override_path {
        return Some(p.to_path_buf());
    }
    if let Some(xdg) = xdg_config_home.filter(|p| p.is_absolute()) {
        return Some(xdg.join(GLOBAL_XDG_DIR).join(GLOBAL_CONFIG_FILE));
    }
    home.filter(|p| p.is_absolute())
        .map(|home| home.join(GLOBAL_HOME_DIR).join(GLOBAL_CONFIG_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use tempfile::tempdir;

    /// Exercise the no-data-directory branch without changing HOME or relying on the
    /// machine's passwd entry. TMPDIR is changed only in an isolated subprocess.
    #[test]
    fn session_commands_leave_a_missing_fallback_absent() {
        use std::os::unix::process::CommandExt as _;

        if std::env::var_os("OUTRIG_MISSING_SESSION_ROOT_TEST").is_some() {
            let root =
                default_session_root_with(None, false).expect("lookup needs no write access");
            assert_eq!(root, std::env::temp_dir().join("outrig-sessions"));
            assert!(!root.exists());
            assert!(
                default_session_root_with(None, true).is_err(),
                "launch must still create"
            );
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    use crate::cli::{clean, ls};
                    use crate::session::SessionStore;
                    use clap::Parser as _;
                    use std::collections::BTreeSet;
                    use std::time::{Duration, SystemTime};

                    let store = SessionStore::new(root.clone());
                    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
                    assert_eq!(
                        ls::execute_with(&mut stdout, &mut stderr, &store)
                            .await
                            .unwrap(),
                        0
                    );
                    assert!(stdout.is_empty());
                    assert!(String::from_utf8_lossy(&stderr).contains("no sessions"));

                    let args =
                        clean::CleanArgs::parse_from(["clean", "--yes", "--older-than", "1s"]);
                    let orphan = clean::LabeledContainer {
                        name: "outrig-orphan".into(),
                        session_label: "absent-session".into(),
                        sidecar_label: None,
                        running: false,
                        created: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
                    };
                    let mut removed = Vec::new();
                    let exit = clean::execute_with(
                        &mut stderr,
                        &b""[..],
                        &store,
                        &args,
                        SystemTime::now(),
                        BTreeSet::new(),
                        vec![orphan],
                        Vec::new(),
                        |names| {
                            removed = names;
                            std::future::ready(Ok(Vec::new()))
                        },
                        |_| std::future::ready(Ok(())),
                        || std::future::ready(Ok(BTreeSet::new())),
                    )
                    .await
                    .unwrap();
                    assert_eq!(exit, 0);
                    assert_eq!(removed, ["outrig-orphan"]);
                });
            assert!(!root.exists(), "neither command creates the fallback");
            return;
        }

        let temp = tempdir().unwrap();
        // Copy the test executable so a root-run test can drop uid even if the
        // checkout itself is under a directory only root can traverse.
        let executable = temp.path().join("session-root-test");
        fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let mut command = std::process::Command::new(&executable);
        command
            .current_dir(temp.path())
            .args([
                "--exact",
                "paths::tests::session_commands_leave_a_missing_fallback_absent",
            ])
            .env("OUTRIG_MISSING_SESSION_ROOT_TEST", "1")
            .env("TMPDIR", temp.path());
        if nix::unistd::geteuid().is_root() {
            command.uid(65534).gid(65534);
        }
        // Another test's fork may briefly inherit the copy's writable descriptor.
        let mut attempts = 0;
        let output = loop {
            match command.output() {
                Err(e) if e.kind() == ErrorKind::ExecutableFileBusy && attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                output => break output,
            }
        };
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let output = output.unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!temp.path().join("outrig-sessions").exists());
    }

    fn write_repo_config(root: &Path) -> PathBuf {
        let agents = root.join(".agents").join("outrig");
        fs::create_dir_all(&agents).unwrap();
        let config = agents.join("config.toml");
        fs::write(&config, b"# fixture\n").unwrap();
        config
    }

    #[test]
    fn write_if_absent_writes_a_missing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("README.md");

        assert!(write_if_absent(&path, "generated").unwrap());

        assert_eq!(fs::read_to_string(&path).unwrap(), "generated");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    // Call the writer directly, with no existence probe, to exercise a
    // destination created after the caller's early check would have passed.
    #[test]
    fn write_if_absent_keeps_an_existing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("README.md");
        let original = b"hand-written notes\n\xff";
        fs::write(&path, original).unwrap();

        assert!(!write_if_absent(&path, "generated").unwrap());

        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_if_absent_keeps_a_dangling_symlink() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("README.md");
        let missing = dir.path().join("notes.md");
        std::os::unix::fs::symlink(&missing, &path).unwrap();

        assert!(!write_if_absent(&path, "generated").unwrap());

        assert_eq!(fs::read_link(&path).unwrap(), missing);
        assert!(!missing.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_if_absent_keeps_an_existing_symlink_and_its_target() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("README.md");
        let notes = dir.path().join("notes.md");
        fs::write(&notes, "hand-written notes").unwrap();
        std::os::unix::fs::symlink(&notes, &path).unwrap();

        assert!(!write_if_absent(&path, "generated").unwrap());

        assert_eq!(fs::read_link(&path).unwrap(), notes);
        assert_eq!(fs::read_to_string(&notes).unwrap(), "hand-written notes");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn write_if_absent_does_not_need_to_read_or_copy_existing_attributes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("README.md");
        fs::write(&path, "private notes").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o000)).unwrap();

        assert!(!write_if_absent(&path, "generated").unwrap());

        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0);
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "private notes");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_if_absent_propagates_creation_errors() {
        let dir = tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        fs::write(&blocker, "keep me").unwrap();

        assert!(write_if_absent(&blocker.join("README.md"), "generated").is_err());

        assert_eq!(fs::read_to_string(&blocker).unwrap(), "keep me");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_atomic_noclobber_keeps_a_dangling_symlink() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let missing = dir.path().join("missing");
        std::os::unix::fs::symlink(&missing, &path).unwrap();

        let err = write_atomic_noclobber(&path, "new").unwrap_err();

        assert!(err.to_string().contains("already exists; pass --force"));
        assert_eq!(fs::read_link(&path).unwrap(), missing);
        assert!(!missing.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_atomic_noclobber_does_not_adopt_a_resolvable_symlinks_metadata() {
        // Another test temporarily changes the process-wide umask. Compare
        // new-file modes in a child running only this test so its two stages
        // cannot observe different umasks in a parallel test run.
        if std::env::var_os("OUTRIG_NOCLOBBER_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "paths::tests::write_atomic_noclobber_does_not_adopt_a_resolvable_symlinks_metadata",
                ])
                .env("OUTRIG_NOCLOBBER_CHILD", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        let path = dir.path().join("config.toml");
        fs::write(&target, "old").unwrap();
        // Choose a target mode distinct from the new-file mode under any umask.
        let fresh = stage(&dir.path().join("absent"), "new", WriteMode::CreateOnly).unwrap();
        let fresh_mode = fresh.as_file().metadata().unwrap().permissions().mode() & 0o777;
        let target_mode = if fresh_mode == 0 { 0o600 } else { 0 };
        fs::set_permissions(&target, Permissions::from_mode(target_mode)).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        // Create-only staging must use the same permissions as a new file,
        // rather than copying the permissions (or group/ACL) of the link's target.
        let staged = stage(&path, "new", WriteMode::CreateOnly).unwrap();
        assert_eq!(
            staged.as_file().metadata().unwrap().permissions().mode() & 0o777,
            fresh_mode,
        );
        drop((fresh, staged));

        let err = write_atomic_noclobber(&path, "new").unwrap_err();
        assert!(err.to_string().contains("already exists; pass --force"));
        assert_eq!(fs::read_link(&path).unwrap(), target);
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, target_mode);
        fs::set_permissions(&target, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn write_atomic_all_reports_an_earlier_publication_on_later_failure() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("Dockerfile");
        let second = dir.path().join("config.toml");
        fs::write(&second, "existing").unwrap();

        let err = write_atomic_all(&[
            (&first, "generated", WriteMode::CreateOnly),
            (&second, "new config", WriteMode::CreateOnly),
        ])
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&first.display().to_string()), "{msg}");
        assert!(msg.contains(&second.display().to_string()), "{msg}");
        assert!(msg.contains("already written") && msg.contains("--force"), "{msg}");
        assert_eq!(fs::read_to_string(&first).unwrap(), "generated");
        assert_eq!(fs::read_to_string(&second).unwrap(), "existing");
    }

    #[test]
    fn guarded_publication_distinguishes_absent_and_empty_sources() {
        for initial in [None, Some("")] {
            let dir = tempdir().unwrap();
            let config = dir.path().join("config.toml");
            let dockerfile = dir.path().join("Dockerfile");
            if let Some(text) = initial {
                fs::write(&config, text).unwrap();
            }
            // Identical content is safe, including an absent source.
            write_atomic_all_if_unchanged(
                &[
                    (&dockerfile, "FROM scratch", WriteMode::CreateOnly),
                    (&config, "new config", WriteMode::Replace),
                ],
                &config,
                initial,
            )
            .unwrap();
            assert_eq!(fs::read_to_string(&config).unwrap(), "new config");
            assert_eq!(fs::read_to_string(&dockerfile).unwrap(), "FROM scratch");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
        }

        for (source, current) in [
            (None, Some(b"".as_slice())),
            (Some(""), None),
            (Some(""), Some(b"\xff".as_slice())),
        ] {
            let dir = tempdir().unwrap();
            let config = dir.path().join("config.toml");
            let dockerfile = dir.path().join("Dockerfile");
            if let Some(bytes) = current {
                fs::write(&config, bytes).unwrap();
            }
            let err = write_atomic_all_if_unchanged(
                &[
                    (&dockerfile, "generated", WriteMode::CreateOnly),
                    (&config, "new config", WriteMode::Replace),
                ],
                &config,
                source,
            )
            .unwrap_err();
            assert!(err.to_string().contains("changed"));
            assert_eq!(fs::read(&config).ok().as_deref(), current);
            assert!(!dockerfile.exists());
            assert_eq!(
                fs::read_dir(dir.path()).unwrap().count(),
                1 + usize::from(current.is_some())
            );
        }
    }

    #[test]
    fn guarded_concurrent_writers_publish_only_one_snapshot() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.toml");
        fs::write(&config, "original").unwrap();
        let barrier = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = ["first", "second"]
                .into_iter()
                .map(|name| {
                    let config = &config;
                    let barrier = &barrier;
                    let root = dir.path();
                    scope.spawn(move || {
                        let dockerfile = root.join(name);
                        barrier.wait();
                        let result = write_atomic_all_if_unchanged(
                            &[
                                (&dockerfile, name, WriteMode::CreateOnly),
                                (config, name, WriteMode::Replace),
                            ],
                            config,
                            Some("original"),
                        );
                        (name, result)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            results.iter().filter(|(_, result)| result.is_ok()).count(),
            1
        );
        for (name, result) in results {
            match result {
                Ok(()) => {
                    assert_eq!(fs::read_to_string(&config).unwrap(), name);
                    assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), name);
                }
                Err(err) => {
                    assert!(
                        err.to_string().contains("changed")
                            || err.to_string().contains("write already in progress")
                    );
                    assert!(!dir.path().join(name).exists());
                }
            }
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn config_lock_survives_config_replacement_and_releases_on_drop() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.toml");
        fs::write(&config, "original").unwrap();
        let lock = lock_config_write(&config).unwrap();
        write_atomic(&config, "replacement").unwrap();
        let err = lock_config_write(&config).unwrap_err();
        assert!(err.to_string().contains("write already in progress"));
        drop(lock);
        let _lock = lock_config_write(&config).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn config_lock_fallback_closes_staging_descriptors_before_cleanup() {
        use nix::errno::Errno;
        for unsupported in [Errno::EINVAL, Errno::ENOSYS, Errno::EOPNOTSUPP] {
            let dir = tempdir().unwrap();
            let config = dir.path().join("config.toml");
            let path = config_lock_path(&config).unwrap();
            let candidate = stage_config_lock(dir.path(), &path).unwrap();
            let alias = candidate.path().to_owned();
            let lock = flock_config(candidate.as_file().try_clone().unwrap(), &path).unwrap();
            publish_config_lock(candidate.path(), &path, |_, _| Err(unsupported)).unwrap();
            let ino = fs::metadata(&path).unwrap().ino();
            assert_eq!(fs::metadata(&path).unwrap().nlink(), 2);
            assert!(
                lock_config_write(&config)
                    .unwrap_err()
                    .to_string()
                    .contains("write already in progress")
            );
            let lock = handoff_config_lock(candidate, lock, &path).unwrap();
            // NFS sillyrename is dentry-specific: no fd may still refer to
            // the staging dentry when the recovery routine unlinks it.
            for fd in fs::read_dir("/proc/self/fd").unwrap() {
                if let Ok(opened) = fs::read_link(fd.unwrap().path()) {
                    assert_ne!(opened, alias, "staging descriptor survived handoff");
                }
            }
            validate_config_lock(&lock, &path).unwrap();
            assert!(!alias.exists());
            assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
            assert_eq!(fs::metadata(&path).unwrap().nlink(), 1);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn config_lock_recovers_a_publisher_exit_without_replacing_the_lock() {
        if let Some(root) = std::env::var_os("OUTRIG_CRASHED_CONFIG_LOCK_TEST") {
            let root = PathBuf::from(root);
            let path = config_lock_path(&root.join("config.toml")).unwrap();
            let candidate = stage_config_lock(&root, &path).unwrap();
            let lock = flock_config(candidate.as_file().try_clone().unwrap(), &path).unwrap();
            publish_config_lock(candidate.path(), &path, |_, _| {
                Err(nix::errno::Errno::EINVAL)
            })
            .unwrap();
            if std::env::var_os("OUTRIG_CONFIG_LOCK_AFTER_HANDOFF").is_some() {
                let _final_lock = handoff_config_lock(candidate, lock, &path).unwrap();
                // No destructors: simulate a publisher killed before cleanup.
                std::process::exit(0);
            }
            std::process::exit(0);
        }
        for after_handoff in [false, true] {
            let dir = tempdir().unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "paths::tests::config_lock_recovers_a_publisher_exit_without_replacing_the_lock"])
                .env("OUTRIG_CRASHED_CONFIG_LOCK_TEST", dir.path());
            if after_handoff {
                child.env("OUTRIG_CONFIG_LOCK_AFTER_HANDOFF", "1");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let config = dir.path().join("config.toml");
            let path = config_lock_path(&config).unwrap();
            let meta = fs::metadata(&path).unwrap();
            assert_eq!(meta.nlink(), 2);
            let lock = lock_config_write(&config).unwrap();
            assert_eq!(lock.metadata().unwrap().ino(), meta.ino());
            assert_eq!(lock.metadata().unwrap().nlink(), 1);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
            drop(lock);
            write_atomic_all_if_unchanged(
                &[(&config, "usable", WriteMode::Replace)],
                &config,
                None,
            )
            .unwrap();
            assert_eq!(fs::read_to_string(config).unwrap(), "usable");
        }
    }

    #[test]
    fn config_lock_recovery_rejects_unrelated_aliases() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let path = config_lock_path(&config).unwrap();
        let candidate = stage_config_lock(dir.path(), &path).unwrap();
        let alias = candidate.path().to_owned();
        let lock = flock_config(candidate.as_file().try_clone().unwrap(), &path).unwrap();
        publish_config_lock(candidate.path(), &path, |_, _| {
            Err(nix::errno::Errno::EINVAL)
        })
        .unwrap();
        let lock = handoff_config_lock(candidate, lock, &path).unwrap();
        let unrelated = dir.path().join("unrelated");
        fs::hard_link(&path, &unrelated).unwrap();
        assert!(validate_config_lock(&lock, &path).is_err());
        assert!(
            alias.exists(),
            "do not remove aliases when there are unrelated extra links"
        );
        fs::remove_file(&alias).unwrap();
        fs::write(&alias, "unrelated data").unwrap();
        assert!(validate_config_lock(&lock, &path).is_err());
        assert_eq!(fs::read_to_string(&alias).unwrap(), "unrelated data");
        assert!(unrelated.exists());
    }

    #[test]
    fn lock_record_target_equivalence_requires_a_single_regular_inode() {
        let dir = tempdir().unwrap();
        let original = dir.path().join("Global.toml");
        let alternate = dir.path().join("global.toml");
        let source = config_lock_path(&original).unwrap();
        let target = config_lock_path(&alternate).unwrap();
        let lock = lock_config_write(&original).unwrap();
        drop(lock);
        if target.exists() {
            eprintln!("skipping case-sensitive rejection checks on a casefold directory");
            return;
        }
        // On a case-sensitive filesystem a copied record is not proof that
        // two names are equivalent, even with identical private permissions.
        fs::copy(&source, &target).unwrap();
        assert!(lock_config_write(&alternate).is_err());
        fs::remove_file(&target).unwrap();
        fs::hard_link(&source, &target).unwrap();
        assert!(lock_config_write(&alternate).is_err());
        fs::remove_file(&target).unwrap();
        fs::rename(&source, &target).unwrap();
        std::os::unix::fs::symlink(&target, &source).unwrap();
        // Following a symlink here would incorrectly accept the record.
        assert!(lock_config_write(&alternate).is_err());
        assert!(source.is_symlink());
        assert!(target.is_file());
    }

    #[test]
    fn config_lock_recovery_never_unlinks_the_final_name() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempdir().unwrap();
        let config = dir.path().join("outrig-config-lock-self");
        let path = config_lock_path(&config).unwrap();
        let name = path.file_name().unwrap().as_bytes();
        let mut record = CONFIG_LOCK_MAGIC.to_vec();
        record.extend_from_slice(&(name.len() as u32).to_le_bytes());
        record.extend_from_slice(name);
        record.extend_from_slice(name);
        fs::write(&path, &record).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&path, dir.path().join("unrelated")).unwrap();
        assert!(lock_config_write(&config).is_err());
        assert_eq!(fs::read(&path).unwrap(), record);
    }

    #[test]
    fn config_lock_fallback_never_replaces_a_winner_or_masks_other_errors() {
        use nix::errno::Errno;
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let path = config_lock_path(&config).unwrap();
        let candidate = NamedTempFile::new_in(dir.path()).unwrap();
        let err =
            publish_config_lock(candidate.path(), &path, |_, _| Err(Errno::EACCES)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(!path.exists());
        let winner = lock_config_write(&config).unwrap();
        let ino = fs::metadata(&path).unwrap().ino();
        let err =
            publish_config_lock(candidate.path(), &path, |_, _| Err(Errno::EINVAL)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
        drop(winner);
        // An unrelated permanent hard link is still rejected, not mistaken
        // for a publisher's temporary two-link interval.
        fs::hard_link(&path, dir.path().join("unrelated")).unwrap();
        assert!(
            lock_config_write(&config)
                .unwrap_err()
                .to_string()
                .contains("singly linked")
        );
    }

    #[test]
    fn independent_configs_in_the_same_parent_have_independent_locks() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempdir().unwrap();
        let first = dir.path().join("a.toml");
        let second = dir.path().join("b.toml");
        let _first = lock_config_write(&first).unwrap();
        let _second = lock_config_write(&second).unwrap();
        assert!(
            lock_config_write(&first)
                .unwrap_err()
                .to_string()
                .contains("write already in progress")
        );
        let invalid = dir.path().join(std::ffi::OsStr::from_bytes(b"\xff.toml"));
        let replacement = dir.path().join("\u{fffd}.toml");
        assert_ne!(
            config_lock_path(&invalid).unwrap(),
            config_lock_path(&replacement).unwrap()
        );
    }

    #[test]
    fn generated_lock_ignore_preserves_existing_rules_and_is_idempotent() {
        let dir = tempdir().unwrap();
        let parent = repo_config_path(dir.path()).parent().unwrap().to_owned();
        fs::create_dir_all(&parent).unwrap();
        let ignore = parent.join(".gitignore");
        fs::write(&ignore, "# user rule\ncache/").unwrap();
        ignore_repo_config_locks(dir.path()).unwrap();
        let once = fs::read(&ignore).unwrap();
        assert!(once.starts_with(b"# user rule\ncache/\n"));
        ignore_repo_config_locks(dir.path()).unwrap();
        assert_eq!(fs::read(ignore).unwrap(), once);
    }

    #[test]
    fn correct_read_only_lock_ignore_needs_no_write_access() {
        let dir = tempdir().unwrap();
        let parent = repo_config_path(dir.path()).parent().unwrap().to_owned();
        fs::create_dir_all(&parent).unwrap();
        let path = parent.join(".gitignore");
        let original = b"# existing rules\n.*.outrig.lock\ncache/\n";
        fs::write(&path, original).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o444)).unwrap();
        ignore_repo_config_locks(dir.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o444);
        let target = parent.join("other");
        fs::write(&target, "not an ignore file").unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(ignore_repo_config_locks(dir.path()).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "not an ignore file");
    }

    #[test]
    fn config_lock_supports_write_search_only_directory() {
        use std::os::unix::process::CommandExt;
        if let Some(root) = std::env::var_os("OUTRIG_WRITE_ONLY_CONFIG_TEST") {
            assert!(
                !nix::unistd::geteuid().is_root(),
                "permission test must not run as root"
            );
            let root = PathBuf::from(root);
            fs::set_permissions(&root, Permissions::from_mode(0o300)).unwrap();
            assert!(
                fs::read_dir(&root).is_err(),
                "read access must actually be denied"
            );
            let config = root.join("config.toml");
            let dockerfile = root.join("Dockerfile");
            {
                let _lock = lock_config_write(&config).unwrap();
                assert!(write_atomic_if_absent(&config, "initial").unwrap());
            }
            write_atomic_all_if_unchanged(
                &[
                    (&dockerfile, "FROM scratch", WriteMode::CreateOnly),
                    (&config, "updated", WriteMode::Replace),
                ],
                &config,
                Some("initial"),
            )
            .unwrap();
            fs::set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
            assert_eq!(fs::read_to_string(config).unwrap(), "updated");
            assert_eq!(fs::read_to_string(dockerfile).unwrap(), "FROM scratch");
            return;
        }
        let tmp = tempdir().unwrap();
        fs::set_permissions(tmp.path(), Permissions::from_mode(0o755)).unwrap();
        let root = tmp.path().join("config");
        fs::create_dir(&root).unwrap();
        let executable = tmp.path().join("permission-test");
        fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
        fs::set_permissions(&executable, Permissions::from_mode(0o755)).unwrap();
        let mut cmd = std::process::Command::new(executable);
        cmd.current_dir(tmp.path());
        cmd.args([
            "--exact",
            "paths::tests::config_lock_supports_write_search_only_directory",
        ])
        .env("OUTRIG_WRITE_ONLY_CONFIG_TEST", &root);
        if nix::unistd::geteuid().is_root() {
            nix::unistd::chown(&root, Some(65534.into()), Some(65534.into())).unwrap();
            cmd.uid(65534).gid(65534);
        }
        // With root, a different account already owns a private lock in this
        // parent. Its independent config must not prevent the child's write.
        let _other_user_lock = if nix::unistd::geteuid().is_root() {
            Some(lock_config_write(&root.join("other.toml")).unwrap())
        } else {
            None
        };
        // The copy was just written, and another test thread's fork can still
        // hold an inherited descriptor for it open for writing, which makes
        // exec fail with `ETXTBSY` until that child execs in turn. The
        // condition clears in microseconds, so a short bounded retry suffices.
        let mut attempts = 0;
        let output = loop {
            match cmd.output() {
                Err(err) if err.kind() == ErrorKind::ExecutableFileBusy && attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                other => break other.unwrap(),
            }
        };
        fs::set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn config_lock_ignores_directory_flock_and_rejects_unsafe_siblings() {
        use nix::fcntl::{Flock, FlockArg};
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let _directory_lock =
            Flock::lock(File::open(dir.path()).unwrap(), FlockArg::LockExclusive).unwrap();
        let lock = lock_config_write(&config).unwrap();
        let path = dir.path().join(".config.toml.outrig.lock");
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o600);
        assert_eq!(meta.uid(), nix::unistd::geteuid().as_raw());
        drop(lock);
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(
            lock_config_write(&config)
                .unwrap_err()
                .to_string()
                .contains("mode 0600")
        );
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o644);
        fs::remove_file(&path).unwrap();
        let target = dir.path().join("unrelated");
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(lock_config_write(&config).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "keep");
    }

    #[test]
    fn write_atomic_all_create_only_conflict_keeps_later_file_and_cleans_staging() {
        for symlink in [false, true] {
            let dir = tempdir().unwrap();
            let first = dir.path().join("Dockerfile");
            let second = dir.path().join("config.toml");
            let missing = dir.path().join("missing");
            if symlink {
                std::os::unix::fs::symlink(&missing, &first).unwrap();
            } else {
                fs::write(&first, "concurrent Dockerfile").unwrap();
            }
            fs::write(&second, "original config").unwrap();

            let err = write_atomic_all(&[
                (&first, "generated", WriteMode::CreateOnly),
                (&second, "new config", WriteMode::Replace),
            ])
            .unwrap_err();

            assert!(err.to_string().contains("already exists; pass --force"));
            if symlink {
                assert_eq!(fs::read_link(&first).unwrap(), missing);
                assert!(!missing.exists());
            } else {
                assert_eq!(fs::read_to_string(&first).unwrap(), "concurrent Dockerfile");
            }
            assert_eq!(fs::read_to_string(&second).unwrap(), "original config");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn write_atomic_all_stages_later_files_before_create_only_publication() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("Dockerfile");
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, "not a directory").unwrap();

        write_atomic_all(&[
            (&first, "generated", WriteMode::CreateOnly),
            (
                &blocker.join("config.toml"),
                "new config",
                WriteMode::Replace,
            ),
        ])
        .unwrap_err();

        assert!(!first.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A file that can't be staged fails the write before any file changes,
    /// the ones listed ahead of it included, and leaves no temp file behind.
    #[test]
    fn write_atomic_all_changes_nothing_when_a_file_cannot_be_staged() {
        let tmp = tempdir().unwrap();
        let first = tmp.path().join("first");
        fs::write(&first, "old").unwrap();
        // A regular file where the second target's directory would go.
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, "").unwrap();

        write_atomic_all(&[
            (&first, "new", WriteMode::Replace),
            (&blocker.join("second"), "new", WriteMode::Replace),
        ])
        .expect_err("the second file's directory can't be created");

        assert_eq!(fs::read_to_string(&first).unwrap(), "old");
        let mut left: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["blocker", "first"]);
    }

    /// What [`write_atomic_follows_the_umask_and_keeps_an_existing_mode`]
    /// runs in a child process with its own umask: write `fresh` (new) and
    /// `existing` (a `0640` file) under `$OUTRIG_UMASK_DIR`. Does nothing
    /// otherwise.
    #[test]
    fn umask_child_writes_files() {
        let Some(dir) = std::env::var_os("OUTRIG_UMASK_DIR").map(PathBuf::from) else {
            return;
        };
        write_atomic_all(&[
            (&dir.join("fresh"), "new", WriteMode::Replace),
            (&dir.join("existing"), "new", WriteMode::Replace),
        ])
        .unwrap();
    }

    /// #405: a written file follows the umask like any other the user
    /// creates, and a forced rewrite keeps the mode the file already had. The
    /// writes run in a child whose umask is its own: the umask is
    /// process-wide, and other tests in this binary create files (and set it)
    /// concurrently.
    #[test]
    fn write_atomic_follows_the_umask_and_keeps_an_existing_mode() {
        use std::os::unix::process::CommandExt as _;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for (umask, fresh) in [(0o077, 0o600), (0o022, 0o644), (0o002, 0o664)] {
            let tmp = tempdir().unwrap();
            let existing = tmp.path().join("existing");
            fs::write(&existing, "old").unwrap();
            fs::set_permissions(&existing, Permissions::from_mode(0o640)).unwrap();

            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", "paths::tests::umask_child_writes_files"])
                .env("OUTRIG_UMASK_DIR", tmp.path());
            // SAFETY: `umask` is async-signal-safe, as `pre_exec` requires.
            unsafe {
                child.pre_exec(move || {
                    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(umask));
                    Ok(())
                });
            }
            assert!(child.status().unwrap().success());

            assert_eq!(mode(&tmp.path().join("fresh")), fresh, "umask {umask:o}");
            assert_eq!(mode(&existing), 0o640, "umask {umask:o}");
            assert_eq!(fs::read_to_string(&existing).unwrap(), "new");
        }
    }

    /// An existing file's access ACL is what the rewrite has, not what the
    /// directory's default ACL would hand a new file: no named entry appears
    /// that the target never had.
    #[test]
    fn a_rewrite_does_not_inherit_the_directory_default_acl() {
        let tmp = tempdir().unwrap();
        let existing = tmp.path().join("existing");
        fs::write(&existing, "old").unwrap();
        fs::set_permissions(&existing, Permissions::from_mode(0o640)).unwrap();
        let set = std::process::Command::new("setfacl")
            .args(["-d", "-m", "u:1:r"])
            .arg(tmp.path())
            .status();
        if !set.is_ok_and(|s| s.success()) {
            return; // no setfacl, or a filesystem without ACLs
        }

        write_atomic(&existing, "new").unwrap();

        let acl = std::process::Command::new("getfacl")
            .arg("-nc")
            .arg(&existing)
            .output()
            .unwrap();
        assert!(acl.status.success(), "getfacl failed");
        let acl = String::from_utf8(acl.stdout).unwrap();
        assert!(!acl.contains("user:1:"), "{acl}");
        assert_eq!(fs::metadata(&existing).unwrap().permissions().mode() & 0o777, 0o640);
    }

    /// An ACL past the old fixed buffer (600 named users is over 4096 bytes)
    /// is copied whole, not a reason to refuse the rewrite.
    #[test]
    fn a_rewrite_copies_an_acl_larger_than_4096_bytes() {
        let tmp = tempdir().unwrap();
        let existing = tmp.path().join("existing");
        fs::write(&existing, "old").unwrap();
        let users = (1000..1600).map(|u| format!("u:{u}:r")).collect::<Vec<_>>();
        let set = std::process::Command::new("setfacl")
            .args(["-m", &users.join(",")])
            .arg(&existing)
            .status();
        if !set.is_ok_and(|s| s.success()) {
            return; // no setfacl, or a filesystem without ACLs
        }
        let getfacl = |p: &Path| {
            let out = std::process::Command::new("getfacl")
                .arg("-nc")
                .arg(p)
                .output()
                .unwrap();
            assert!(out.status.success(), "getfacl failed");
            out.stdout
        };
        let before = getfacl(&existing);

        write_atomic(&existing, "new").unwrap();

        assert_eq!(getfacl(&existing), before);
    }

    /// The group is part of who a rewrite's mode grants to: the temp file
    /// would take the directory's, so the target's own is put back.
    #[test]
    fn a_rewrite_keeps_the_existing_files_group() {
        let own = nix::unistd::getegid();
        let Some(other) = nix::unistd::getgroups()
            .unwrap()
            .into_iter()
            .find(|g| *g != own)
        else {
            return; // no supplementary group to give the file
        };
        let tmp = tempdir().unwrap();
        let existing = tmp.path().join("existing");
        fs::write(&existing, "old").unwrap();
        std::os::unix::fs::chown(&existing, None, Some(other.as_raw())).unwrap();

        write_atomic(&existing, "new").unwrap();

        assert_eq!(fs::metadata(&existing).unwrap().gid(), other.as_raw());
    }

    #[test]
    fn find_repo_root_missing_returns_documented_error() {
        let tmp = tempdir().unwrap();
        let err = find_repo_root_from(tmp.path()).unwrap_err();
        assert!(matches!(err, OutrigError::NoRepoConfig));
        assert_eq!(
            err.to_string(),
            "no .agents/outrig/config.toml found in current directory or any parent\n\
             help: run `outrig init` to initialize",
        );
    }

    #[test]
    fn find_repo_root_from_nested_cwd_finds_parent_config() {
        let tmp = tempdir().unwrap();
        write_repo_config(tmp.path());
        let nested = tmp.path().join("a/b/c");
        fs::create_dir_all(&nested).unwrap();

        let root = find_repo_root_from(&nested).unwrap();
        assert_eq!(root, tmp.path());
    }

    #[test]
    fn find_repo_root_from_root_dir_finds_config() {
        let tmp = tempdir().unwrap();
        write_repo_config(tmp.path());

        let root = find_repo_root_from(tmp.path()).unwrap();
        assert_eq!(root, tmp.path());
        assert_eq!(
            repo_config_path(&root),
            tmp.path().join(".agents/outrig/config.toml"),
        );
    }

    #[test]
    fn find_repo_root_skips_agents_dir_without_outrig_config() {
        let tmp = tempdir().unwrap();
        write_repo_config(tmp.path());

        let bare = tmp.path().join("a");
        fs::create_dir_all(bare.join(".agents")).unwrap();
        let nested = bare.join("b/c");
        fs::create_dir_all(&nested).unwrap();

        let root = find_repo_root_from(&nested).unwrap();
        assert_eq!(root, tmp.path());
    }

    /// #829: `.agents/outrig/` the user cannot search must stop the walk
    /// rather than be read as absent -- a config further up, or none, picked
    /// silently in place of one the walk never examined.
    #[test]
    fn find_repo_root_reports_a_config_it_cannot_examine() {
        let tmp = tempdir().unwrap();
        write_repo_config(tmp.path()); // a config further up, of the caller's own
        let proj = tmp.path().join("proj");
        let agents = proj.join(".agents").join("outrig");
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join("config.toml"), b"# fixture
").unwrap();
        let nested = proj.join("sub");
        fs::create_dir_all(&nested).unwrap();
        fs::set_permissions(&agents, Permissions::from_mode(0o000)).unwrap();
        // A superuser searches any directory, so there is nothing to see.
        let searchable = fs::metadata(agents.join("config.toml")).is_ok();

        let result = find_repo_root_from(&nested);

        fs::set_permissions(&agents, Permissions::from_mode(0o755)).unwrap();
        if searchable {
            return;
        }
        let err = result.unwrap_err();
        assert!(
            matches!(&err, OutrigError::Path { op: "stat", path, .. } if *path == agents.join("config.toml")),
            "{err:?}"
        );
        assert!(err.to_string().contains("Permission denied"), "{err}");
    }

    /// A regular file named `.agents` is not the directory the config lives
    /// in, but it is not absence either: the walk goes on past it rather
    /// than erroring or stopping short.
    #[test]
    fn find_repo_root_skips_a_agents_entry_that_is_a_regular_file() {
        let tmp = tempdir().unwrap();
        write_repo_config(tmp.path());

        let bare = tmp.path().join("a");
        fs::create_dir_all(&bare).unwrap();
        fs::write(bare.join(".agents"), b"not a directory
").unwrap();
        let nested = bare.join("b/c");
        fs::create_dir_all(&nested).unwrap();

        let root = find_repo_root_from(&nested).unwrap();
        assert_eq!(root, tmp.path());
    }

    /// #329: a config the walk finds is taken only from its owner. To anyone
    /// else -- the victim below a config planted in `/tmp` -- it is an error
    /// naming the file, not a config to run on and not a missing one to run
    /// config-less past.
    #[test]
    fn find_repo_root_refuses_a_config_another_user_owns() {
        let tmp = tempdir().unwrap();
        let config = write_repo_config(tmp.path());
        let nested = tmp.path().join("victim/scratch");
        fs::create_dir_all(&nested).unwrap();
        let owner = fs::metadata(&config).unwrap().uid();

        assert_eq!(find_repo_root_with(&nested, owner).unwrap(), tmp.path());

        let other = owner + 1;
        let err = find_repo_root_with(&nested, other).unwrap_err();
        assert!(
            matches!(err, OutrigError::Configuration(_)),
            "a refusal, not a missing config: {err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!(
                "configuration: refusing {config}: it is owned by uid {owner}, not by you \
                 (uid {other}), so another user could have written it\n\
                 help: run `outrig init` where you are to start a config of your own; \
                 outrig reads a config you do not own only when --config names it",
                config = config.display(),
            ),
        );
    }

    /// `--config <repo>/.agents/outrig/config.toml` is that repo, wherever the
    /// command runs from: the documented way to point an MCP client at a repo.
    #[test]
    fn explicit_repo_config_is_its_own_repo() {
        let repo = tempdir().unwrap();
        let config = write_repo_config(repo.path());
        let elsewhere = tempdir().unwrap();

        for resolve in [resolve_repo_config, resolve_repo_config_optional] {
            let resolved = resolve(Some(&config), elsewhere.path()).unwrap();
            assert_eq!(resolved, RepoConfig::at_root(repo.path().to_path_buf()));
            assert_eq!(resolved.config_path(), config);
        }
    }

    /// Any other `--config` file is read in place of the repo's own, and the
    /// repo is the one found from the working directory -- not the directory
    /// three levels above the file, which is where #323's `$HOME` came from.
    #[test]
    fn explicit_other_file_is_read_for_the_repo_found_from_cwd() {
        let repo = tempdir().unwrap();
        write_repo_config(repo.path());
        let nested = repo.path().join("a/b");
        fs::create_dir_all(&nested).unwrap();
        let outside = tempdir().unwrap();
        let file = outside.path().join("deep/ci/outrig.toml");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"# fixture\n").unwrap();
        // Where the old derivation looked: three levels above the file.
        write_repo_config(outside.path());

        for resolve in [resolve_repo_config, resolve_repo_config_optional] {
            let resolved = resolve(Some(&file), &nested).unwrap();
            assert_eq!(
                resolved,
                RepoConfig {
                    root: repo.path().to_path_buf(),
                    file: Some(file.clone()),
                },
            );
            assert_eq!(resolved.config_path(), file);
        }
    }

    /// Outside any repo, an out-of-tree `--config` runs against the working
    /// directory, as a config-less run would.
    #[test]
    fn explicit_other_file_outside_a_repo_runs_against_cwd() {
        let cwd = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let file = outside.path().join("outrig.toml");
        fs::write(&file, b"# fixture\n").unwrap();

        for resolve in [resolve_repo_config, resolve_repo_config_optional] {
            let resolved = resolve(Some(&file), cwd.path()).unwrap();
            assert_eq!(resolved.root, cwd.path());
            assert_eq!(resolved.file.as_deref(), Some(file.as_path()));
        }
    }

    /// An explicit `--config` names a file outright, so one that is not there
    /// -- a typo, or a directory -- stops the command and says which, in
    /// either shape and even with a repo config to fall back to.
    #[test]
    fn explicit_config_that_is_not_a_file_is_refused() {
        let repo = tempdir().unwrap();
        write_repo_config(repo.path());
        for missing in [
            repo.path().join(".agents/outrig/confg.toml"),
            repo.path().join("sub/.agents/outrig/config.toml"),
            repo.path().join("ci/outrig.toml"),
            repo.path().join(".agents/outrig"),
        ] {
            for resolve in [resolve_repo_config, resolve_repo_config_optional] {
                let err = resolve(Some(&missing), repo.path()).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!(
                        "configuration: --config {} is not an existing file",
                        missing.display()
                    ),
                );
            }
        }
    }

    /// A `--config` whose `stat` fails for a reason other than absence is not
    /// "not an existing file": that sends the user looking for a file that is
    /// there. The error names the path and the cause instead.
    #[test]
    fn explicit_config_that_cannot_be_examined_reports_why() {
        let repo = tempdir().unwrap();
        write_repo_config(repo.path());
        let locked = repo.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let file = locked.join("outrig.toml");
        fs::write(&file, b"# fixture\n").unwrap();
        fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
        // A superuser searches any directory, so there is nothing to see.
        let searchable = fs::metadata(&file).is_ok();

        let errs: Vec<_> = [resolve_repo_config, resolve_repo_config_optional]
            .map(|resolve| resolve(Some(&file), repo.path()))
            .into();
        fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();
        if searchable {
            return;
        }
        for err in errs {
            let msg = err.unwrap_err().to_string();
            assert!(
                msg.starts_with(&format!(
                    "configuration: --config {} cannot be read: ",
                    file.display()
                )) && msg.contains("Permission denied"),
                "{msg}"
            );
        }
    }

    /// Without the flag, nothing changes: the walk up decides, and a run or
    /// mcp session with nothing to find is config-less in the working
    /// directory.
    #[test]
    fn no_flag_walks_up_or_falls_back_to_cwd() {
        let repo = tempdir().unwrap();
        write_repo_config(repo.path());
        let nested = repo.path().join("a");
        fs::create_dir_all(&nested).unwrap();
        let bare = tempdir().unwrap();

        let expected = RepoConfig::at_root(repo.path().to_path_buf());
        assert_eq!(resolve_repo_config(None, &nested).unwrap(), expected);
        assert_eq!(resolve_repo_config_optional(None, &nested).unwrap(), expected);
        assert!(matches!(
            resolve_repo_config(None, bare.path()),
            Err(OutrigError::NoRepoConfig)
        ));
        assert_eq!(
            resolve_repo_config_optional(None, bare.path()).unwrap(),
            RepoConfig::at_root(bare.path().to_path_buf()),
        );
    }

    /// A relative `--config` is taken against the working directory, so the
    /// root is absolute in every shape: never the empty path three levels
    /// above `.agents/outrig/config.toml`, which would leave every path
    /// resolved against it relative.
    #[test]
    fn relative_explicit_config_resolves_against_cwd() {
        let repo = tempdir().unwrap();
        write_repo_config(repo.path());
        fs::create_dir_all(repo.path().join("ci")).unwrap();
        fs::write(repo.path().join("ci/outrig.toml"), b"# fixture\n").unwrap();

        for canonical in [".agents/outrig/config.toml", "./.agents/outrig/config.toml"] {
            let resolved = resolve_repo_config(Some(Path::new(canonical)), repo.path()).unwrap();
            assert_eq!(resolved.root, repo.path(), "--config {canonical}");
            assert_eq!(resolved.root.as_os_str(), repo.path().as_os_str());
        }
        let resolved = resolve_repo_config(Some(Path::new("ci/outrig.toml")), repo.path()).unwrap();
        assert_eq!(resolved.file, Some(repo.path().join("ci/outrig.toml")));
    }

    /// The home directory and every directory above it are refused as a
    /// default workspace, however they are spelled; anything below or beside
    /// it is not.
    #[test]
    fn home_and_its_ancestors_are_refused_as_a_default_workspace() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home/u");
        let proj = home.join("proj");
        fs::create_dir_all(&proj).unwrap();
        let elsewhere = tmp.path().join("srv");
        fs::create_dir_all(&elsewhere).unwrap();
        let link = tmp.path().join("link-to-home");
        std::os::unix::fs::symlink(&home, &link).unwrap();

        for refused in [
            home.clone(),
            home.join("."),
            proj.join(".."),
            link,
            tmp.path().join("home"),
            PathBuf::from("/"),
        ] {
            let err = refuse_home_workspace_with(&refused, &home, &refused).unwrap_err();
            assert!(
                err.to_string().contains("refusing to mount"),
                "{} must be refused: {err}",
                refused.display(),
            );
        }
        for allowed in [&proj, &elsewhere] {
            refuse_home_workspace_with(allowed, &home, allowed)
                .unwrap_or_else(|e| panic!("{} must be allowed: {e}", allowed.display()));
        }
    }

    /// An absent path compares by its normalized spelling, so a `..` through
    /// a sibling directory does not make it look like it is inside one.
    #[test]
    fn an_absent_path_is_normalized_before_comparing() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("cache")).unwrap();
        let absent = root.join("cache/../conf/config.toml");
        let got = canonical_or_normalized(&absent).unwrap();
        assert_eq!(got, root.join("conf/config.toml"));
        assert!(!got.starts_with(root.join("cache")));
    }

    /// A `..` after a missing component is applied to the symlink-resolved
    /// prefix, not folded across it.
    #[test]
    fn parent_traversal_through_a_missing_component_follows_earlier_symlinks() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("cache")).unwrap();
        fs::create_dir_all(root.join("private/sub")).unwrap();
        std::os::unix::fs::symlink(root.join("private/sub"), root.join("cache/link")).unwrap();
        let spelled = root.join("cache/link/absent/../../conf/outrig/config.toml");
        let got = canonical_or_normalized(&spelled).unwrap();
        assert_eq!(got, root.join("private/conf/outrig/config.toml"));
        assert!(!got.starts_with(root.join("cache")));
    }

    /// `pin_repo_declared_mounts_with` for a repo config, under `root`,
    /// declaring one mount of `host`, against a `global` config path and no
    /// home rule. The refusal's text, if there is one.
    fn refusal(root: &Path, host: &Path, access: &str, global: &Path) -> Option<String> {
        refusal_result(root, host, access, global).err()
    }

    /// [`refusal`], with the success kept: `Err` carries the refusal's text.
    fn refusal_result(
        root: &Path,
        host: &Path,
        access: &str,
        global: &Path,
    ) -> std::result::Result<(), String> {
        let repo = root.join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            format!(
                "[[workspace.mounts]]\nhost-path = \"{}\"\ncontainer-path = \"/g\"\n\
                 access = \"{access}\"\n",
                host.display()
            ),
        )
        .unwrap();
        let mut cfg = Config::load_unvalidated(&repo, None).unwrap();
        pin_repo_declared_mounts_with(&mut cfg, &repo, None, Some(global), false)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// The second link is just as replaceable as the first, whether targets
    /// are absolute or relative. The final config need not exist (#608, #649).
    #[test]
    fn every_link_in_a_global_config_chain_is_protected() {
        for relative in [false, true] {
            for exists in [false, true] {
                let tmp = tempdir().unwrap();
                let root = fs::canonicalize(tmp.path()).unwrap();
                let operator = root.join("operator");
                let project = root.join("project");
                let private = root.join("private");
                for dir in [&operator, &project, &private] {
                    fs::create_dir_all(dir).unwrap();
                }
                if exists {
                    fs::create_dir_all(private.join("outrig")).unwrap();
                    fs::write(private.join("outrig/config.toml"), "").unwrap();
                }
                let first = if relative {
                    PathBuf::from("../project/hop")
                } else {
                    project.join("hop")
                };
                let second = if relative {
                    PathBuf::from("../private")
                } else {
                    private.clone()
                };
                std::os::unix::fs::symlink(first, operator.join("link")).unwrap();
                std::os::unix::fs::symlink(second, project.join("hop")).unwrap();
                let global = operator.join("link/outrig/config.toml");
                let (resolved, lookups) = resolve_lenient(&global).unwrap();
                assert_eq!(resolved, private.join("outrig/config.toml"));
                for dir in [&operator, &project] {
                    assert!(lookups.contains(dir), "missing {}", dir.display());
                    let err = refuse_workspace_covering_global_config(dir, dir, Some(&global))
                        .unwrap_err().to_string();
                    assert!(err.contains(&global.display().to_string()), "{err}");
                    let err = refusal(&root, dir, "read-write", &global).unwrap();
                    assert!(err.contains(&looked_up_through(dir)), "{err}");
                    assert!(refusal(&root, dir, "read-only", &global).is_none());
                }
                // A sibling does not give control over any lookup directory.
                let safe = root.join("safe");
                fs::create_dir_all(&safe).unwrap();
                refuse_workspace_covering_global_config(&safe, &safe, Some(&global)).unwrap();
            }
        }
    }

    /// A dangling target still names directories the agent could populate.
    #[test]
    fn a_dangling_global_config_link_protects_its_missing_target() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let dang = root.join("dang");
        let later = root.join("later");
        fs::create_dir_all(&dang).unwrap();
        fs::create_dir_all(&later).unwrap();
        std::os::unix::fs::symlink("../later/missing/dir", dang.join("cfg")).unwrap();
        let global = dang.join("cfg/outrig/config.toml");
        let (resolved, lookups) = resolve_lenient(&global).unwrap();
        assert_eq!(resolved, later.join("missing/dir/outrig/config.toml"));
        assert!(lookups.contains(&later));
        let err = refuse_workspace_covering_global_config(&later, &later, Some(&global))
            .unwrap_err().to_string();
        assert!(err.contains(&resolved.display().to_string()), "{err}");
        assert!(refusal(&root, &later, "read-write", &global).is_some());
        assert!(refusal(&root, &later, "read-only", &global).is_none());
    }

    /// A finite chain at the budget is accepted; one more hop fails closed.
    #[test]
    fn global_config_link_expansion_has_a_finite_budget() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for i in 0..41 {
            std::os::unix::fs::symlink(format!("hop{}", i + 1), root.join(format!("hop{i}")))
                .unwrap();
        }
        let (resolved, _) = resolve_lenient(&root.join("hop1/config.toml")).unwrap();
        assert_eq!(resolved, root.join("hop41/config.toml"));
        assert!(resolve_lenient(&root.join("hop0/config.toml")).is_err());
    }

    /// A fixed hop budget refuses self, mutual, and ever-growing loops.
    #[test]
    fn a_loop_in_the_global_config_path_is_refused() {
        for target in ["link", "other", "link/more"] {
            let tmp = tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            std::os::unix::fs::symlink(target, root.join("link")).unwrap();
            std::os::unix::fs::symlink("link", root.join("other")).unwrap();
            let global = root.join("link/outrig/config.toml");
            let safe = root.join("safe");
            fs::create_dir_all(&safe).unwrap();
            let err = refuse_workspace_covering_global_config(&safe, &safe, Some(&global))
                .unwrap_err().to_string();
            assert!(err.contains("passes through more than 40 symbolic links"), "{err}");
            assert!(err.contains(&global.display().to_string()), "{err}");
            let err = refusal(&root, &safe, "read-write", &global).unwrap();
            assert!(err.contains("passes through more than 40 symbolic links"), "{err}");
        }
    }

    /// A repo config declaring one read-write mount of `host`, loaded under
    /// `root`, and the pin of it against a global config path.
    fn pin(root: &Path, host: &Path, global: &Path) -> (Config, Vec<PinnedMount>) {
        let repo = root.join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            format!(
                "[[workspace.mounts]]\nhost-path = \"{}\"\ncontainer-path = \"/g\"\n",
                host.display()
            ),
        )
        .unwrap();
        let mut cfg = Config::load_unvalidated(&repo, None).unwrap();
        let pinned =
            pin_repo_declared_mounts_with(&mut cfg, &repo, None, Some(global), false).unwrap();
        (cfg, pinned)
    }

    /// Pinning installs the canonical bytes, and the bind renders them through
    /// `display()`: a target whose name is not UTF-8 would be mounted as its
    /// U+FFFD spelling, which a repo can make a link to home. Refused.
    #[test]
    fn a_repo_mount_resolving_to_a_non_utf8_path_is_refused() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let odd = root.join(OsStr::from_bytes(b"odd\xff"));
        fs::create_dir_all(&odd).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&odd, &link).unwrap();
        let global = root.join("conf/outrig/config.toml");

        let err = refusal(&root, &link, "read-only", &global).expect("non-UTF-8 target");
        assert!(err.contains("not valid UTF-8"), "{err}");
    }

    /// The path the guard validated is the path that is mounted: a symlink
    /// swapped after the check cannot redirect it, and a replaced component
    /// is refused at start (#604).
    #[test]
    fn a_pinned_repo_mount_survives_a_symlink_swap_and_refuses_a_replaced_parent() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (safe, other) = (root.join("safe"), root.join("other"));
        fs::create_dir_all(&safe).unwrap();
        fs::create_dir_all(&other).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&safe, &link).unwrap();
        let global = root.join("conf/outrig/config.toml");

        let (cfg, pinned) = pin(&root, &link, &global);
        let repo = root.join("repo");
        assert_eq!(cfg.workspace.mounts[0].resolved_host_path(&repo), safe);
        recheck_pinned_mounts(&pinned).unwrap();

        // The symlink now points elsewhere; the pin still names `safe`.
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert_eq!(cfg.workspace.mounts[0].resolved_host_path(&repo), safe);
        recheck_pinned_mounts(&pinned).unwrap();

        // The pinned directory itself is replaced by a link elsewhere.
        fs::remove_dir(&safe).unwrap();
        std::os::unix::fs::symlink(&other, &safe).unwrap();
        let err = recheck_pinned_mounts(&pinned).unwrap_err().to_string();
        assert!(err.contains(&other.display().to_string()), "{err}");
    }

    /// The pin moves where a directory is mounted from, never where the
    /// container shows it: a mount stays at the container path its config gave
    /// or defaulted to, and so, in a launch that starts bindings, does a
    /// workspace the pin moved.
    #[test]
    fn a_pinned_mount_appears_where_the_config_put_it() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let [ws, data, more] = ["ws", "data", "more"].map(|name| root.join(name));
        let [ws_link, data_link, more_link] =
            ["ws-link", "data-link", "more-link"].map(|name| root.join(name));
        for (real, link) in [(&ws, &ws_link), (&data, &data_link), (&more, &more_link)] {
            fs::create_dir_all(real).unwrap();
            std::os::unix::fs::symlink(real, link).unwrap();
        }
        let repo = root.join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let global = root.join("conf/outrig/config.toml");
        let binding = "[bindings.x]\ndescription = \"d\"\nfactory = \"m:f\"\n";
        let pinned = |workspace: &Path, binding: &str, starts_bindings: bool| {
            fs::write(
                &file,
                format!(
                    "[workspace]\nhost-path = \"{0}\"\n\
                     [[workspace.mounts]]\nhost-path = \"{1}\"\ncontainer-path = \"{1}\"\n\
                     [[workspace.mounts]]\nhost-path = \"{2}\"\n{binding}",
                    workspace.display(),
                    data_link.display(),
                    more_link.display()
                ),
            )
            .unwrap();
            let mut cfg = Config::load_unvalidated(&repo, None).unwrap();
            pin_repo_declared_mounts_with(&mut cfg, &repo, None, Some(&global), starts_bindings)
                .unwrap();
            cfg.workspace
        };

        // The workspace is at `/workspace` in a launch that ignores bindings
        // or with no binding to start; one the pin did not move is left to
        // the harness.
        for (written, binding, starts_bindings, shown) in [
            (&ws_link, binding, true, Some(ws_link.as_path())),
            (&ws_link, binding, false, None),
            (&ws_link, "", true, None),
            (&ws, binding, true, None),
        ] {
            let workspace = pinned(written, binding, starts_bindings);
            assert_eq!(workspace.resolved_host_path(&repo), ws);
            assert_eq!(workspace.declared_container_path(), shown);
            let mounts = [(&data, &data_link), (&more, &more_link)];
            for (mount, (real, link)) in workspace.mounts.iter().zip(mounts) {
                assert_eq!(mount.resolved_host_path(&repo), *real);
                assert_eq!(mount.declared_container_path(), Some(link.as_path()));
            }
        }
    }

    /// A plugin-only session has the same workspace pinning rules as a binding session.
    #[test]
    fn a_plugin_pins_the_workspace_at_its_declared_host_path() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let workspace = root.join("workspace");
        let link = root.join("link");
        fs::create_dir_all(&workspace).unwrap();
        std::os::unix::fs::symlink(&workspace, &link).unwrap();
        let repo = root.join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, format!("[workspace]\nhost-path = {:?}\n", link.to_str().unwrap())).unwrap();
        let mut cfg = Config::load_unvalidated(&repo, None).unwrap();
        // No real plugins ship yet. Pinning only needs the switch, not its recipe.
        cfg.plugins.insert("fixture".into(), outrig::config::Plugin::default());
        pin_repo_declared_mounts_with(&mut cfg, &repo, None, None, true).unwrap();
        assert_eq!(cfg.workspace.resolved_host_path(&repo), workspace);
        assert_eq!(cfg.workspace.declared_container_path(), Some(link.as_path()));
    }

    /// A host program's launch mounts nothing the configuration names, but is
    /// shown all of it, so a repo-declared path is held to the same rules,
    /// refused in the same words, and never pinned (#646). A path that is not
    /// UTF-8 is the pin's own rule: nothing renders a bind of it here.
    #[test]
    fn the_program_guard_refuses_what_a_repo_may_not_declare_and_pins_nothing() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home/u");
        let conf = root.join("conf");
        let data = root.join("data");
        for dir in [&home, &conf, &data] {
            fs::create_dir_all(dir).unwrap();
        }
        let global = conf.join("config.toml");
        let odd = root.join(OsStr::from_bytes(b"odd\xff"));
        fs::create_dir_all(&odd).unwrap();
        let [odd_link, data_link] = [("link", &odd), ("data-link", &data)].map(|(name, real)| {
            let link = root.join(name);
            std::os::unix::fs::symlink(real, &link).unwrap();
            link
        });
        let repo = root.join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();

        // The refusals of `repo_body`, merged over a `global_body`: the host
        // program's, then the interactive launch's pin, and the config the
        // program's guard left behind.
        let refusals = |repo_body: &str, global_body: &str| {
            fs::write(&file, repo_body).unwrap();
            fs::write(&global, global_body).unwrap();
            let cfg = Config::load_unvalidated(&repo, Some(&global)).unwrap();
            let program = refuse_repo_declared_mounts_with(&cfg, &repo, Some(&home), Some(&global))
                .err()
                .map(|e| e.to_string());
            let mut pinning = cfg.clone();
            let pinned = pin_repo_declared_mounts_with(
                &mut pinning,
                &repo,
                Some(&home),
                Some(&global),
                false,
            )
            .err()
            .map(|e| e.to_string());
            (program, pinned, cfg)
        };
        let mount = |host: &Path, access: &str| {
            format!(
                "[[workspace.mounts]]\nhost-path = \"{}\"\ncontainer-path = \"/g\"\n\
                 access = \"{access}\"\n",
                host.display()
            )
        };

        // The home rule and the global-config rule, in the pin's own words.
        let workspace = format!("[workspace]\nhost-path = \"{}\"\n", home.display());
        let (program, pinned, _) = refusals(&workspace, "");
        assert_eq!(program, pinned);
        let err = program.expect("the home directory");
        assert!(err.contains("it is your home directory or above it"), "{err}");
        assert!(err.contains(&format!("declared in {}", file.display())), "{err}");

        let (program, pinned, _) = refusals(&mount(&conf, "read-write"), "");
        assert_eq!(program, pinned);
        assert!(
            program.expect("the global config").contains("covers the global config"),
            "the global config's directory read-write",
        );
        // Read-only, it rewrites nothing; and the global config declares for
        // the operator, who may name what a repository may not.
        let (program, pinned, _) = refusals(&mount(&conf, "read-only"), "");
        assert_eq!((program, pinned), (None, None));
        let (program, pinned, _) = refusals("", &mount(&home, "read-write"));
        assert_eq!((program, pinned), (None, None));

        // The pin's own rule, about a bind this launch does not make.
        let (program, pinned, _) = refusals(&mount(&odd_link, "read-only"), "");
        assert_eq!(program, None);
        assert!(pinned.expect("non-UTF-8").contains("not valid UTF-8"), "the pin refuses it");

        // Nothing is pinned: the mount still resolves as the config spells it.
        let (program, _, cfg) = refusals(&mount(&data_link, "read-only"), "");
        assert_eq!(program, None);
        assert_eq!(cfg.workspace.mounts[0].resolved_host_path(&repo), data_link);
    }

    /// A repo config under `root/repo` declaring `[workspace] host-path`, one
    /// `[[workspace.mounts]]`, and a mount on each of two sidecars, with every
    /// host path pinned. The four kinds a launch can bind, so a filter over
    /// them is checked against all of them at once.
    fn pin_a_sidecar_repo(root: &Path) -> (PathBuf, Vec<PinnedMount>) {
        let repo = root.join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            format!(
                "[workspace]\nhost-path = \"{ws}\"\n\n\
                 [[workspace.mounts]]\nhost-path = \"{extra}\"\ncontainer-path = \"/x\"\n\n\
                 [sidecars.tools]\nimage = \"img\"\nworkspace = \"ro\"\n\n\
                 [[sidecars.tools.mounts]]\nhost-path = \"{tools}\"\ncontainer-path = \"/t\"\n\n\
                 [sidecars.docs]\nimage = \"img\"\n\n\
                 [[sidecars.docs.mounts]]\nhost-path = \"{docs}\"\ncontainer-path = \"/d\"\n",
                ws = root.join("ws").display(),
                extra = root.join("extra").display(),
                tools = root.join("tools").display(),
                docs = root.join("docs").display(),
            ),
        )
        .unwrap();
        for dir in ["ws", "extra", "tools", "docs"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let mut cfg = Config::load_unvalidated(&repo, None).unwrap();
        let global = root.join("conf/outrig/config.toml");
        let pinned =
            pin_repo_declared_mounts_with(&mut cfg, &repo, None, Some(&global), false).unwrap();
        (repo, pinned)
    }

    /// Each sidecar is created after the primary is already running, so what
    /// it is about to bind is its own question: its declared mounts, and the
    /// workspace when it has a view onto it. The primary's extra mounts are
    /// never a sidecar's to answer for (#732).
    #[test]
    fn a_sidecars_pinned_mounts_are_its_own_plus_the_workspace_it_views() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (_, pinned) = pin_a_sidecar_repo(&root);
        assert_eq!(pinned.len(), 4, "every repo-declared entry is pinned");

        let hosts = |name: &str, workspace: bool| -> Vec<PathBuf> {
            pinned_mounts_for_sidecar(&pinned, name, workspace)
                .map(|p| p.host().to_path_buf())
                .collect()
        };
        assert_eq!(hosts("tools", true), [root.join("ws"), root.join("tools")]);
        assert_eq!(hosts("docs", false), [root.join("docs")]);
        assert_eq!(hosts("absent", false), Vec::<PathBuf>::new());
    }

    /// A sidecar binds long after the guard ran -- after its own image work,
    /// or whenever `/sidecar add` asks -- and the pin only defeats a swapped
    /// symlink. A pinned source directory replaced by a link elsewhere in
    /// that window is refused when the sidecar starts, naming the sidecar
    /// whose mount it is (#732).
    #[test]
    fn a_sidecar_mount_replaced_after_setup_is_refused_when_the_sidecar_starts() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (repo, pinned) = pin_a_sidecar_repo(&root);
        let (tools, other) = (root.join("tools"), root.join("other"));
        fs::create_dir_all(&other).unwrap();
        let for_tools = || pinned_mounts_for_sidecar(&pinned, "tools", true);
        recheck_pinned_mounts(for_tools()).unwrap();

        // The directory the guard validated now leads somewhere else.
        fs::remove_dir(&tools).unwrap();
        std::os::unix::fs::symlink(&other, &tools).unwrap();

        let err = recheck_pinned_mounts(for_tools()).unwrap_err().to_string();
        assert!(err.contains("sidecar \"tools\" mount"), "{err}");
        assert!(err.contains(&tools.display().to_string()), "{err}");
        assert!(err.contains(&other.display().to_string()), "{err}");
        assert!(
            err.contains(&repo_config_path(&repo).display().to_string()),
            "{err}"
        );
        // The sidecar that did not declare it starts regardless.
        recheck_pinned_mounts(pinned_mounts_for_sidecar(&pinned, "docs", false)).unwrap();
    }

    /// The default workspace is pinned to the canonical path the guards saw: a
    /// name swapped for a symlink to the global config's directory afterwards
    /// is neither mounted nor started (#621).
    #[test]
    fn a_default_workspace_swapped_for_a_symlink_to_the_global_config_is_not_mounted() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (proj, conf) = (root.join("proj"), root.join("conf"));
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&conf).unwrap();
        let global = conf.join("config.toml");
        let spelled = proj.join(".");

        let pinned = pin_default_workspace(&spelled, &proj, Some(&global)).unwrap();
        assert_eq!(pinned.host(), proj);
        recheck_pinned_mounts(std::slice::from_ref(&pinned)).unwrap();

        // The name now leads to the global config's directory.
        fs::rename(&proj, root.join("moved")).unwrap();
        std::os::unix::fs::symlink(&conf, &proj).unwrap();
        assert_eq!(pinned.host(), proj, "the pin is not re-spelled");
        let err = recheck_pinned_mounts(&[pinned]).unwrap_err().to_string();
        assert!(err.contains(&conf.display().to_string()), "{err}");
        assert!(err.contains("a component of it was replaced"), "{err}");
        assert!(!err.contains("declared in"), "{err}");

        // Spelled that way to begin with, the guard refuses it.
        let err = pin_default_workspace(&proj, &proj, Some(&global)).unwrap_err();
        assert!(err.to_string().contains("covers the global config"), "{err}");
    }

    /// A link through the spelled workspace is mounted as its target, and the
    /// home directory is judged by where it leads.
    #[test]
    fn a_default_workspace_is_pinned_through_a_symlink_and_judged_by_its_target() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let real = root.join("real");
        fs::create_dir_all(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let pinned = pin_default_workspace(&link, &link, None).unwrap();
        assert_eq!(pinned.host(), real);
        recheck_pinned_mounts(&[pinned]).unwrap();
    }

    /// How a refusal names a directory the global config path is looked up
    /// through.
    fn looked_up_through(dir: &Path) -> String {
        format!("covers {}, which the global config path", dir.display())
    }

    /// A `..` after a missing component is popped without the agent in the
    /// way, yet the next session resolves the path through the kernel: an agent
    /// that makes the component a symlink picks where `config.toml` is read. A
    /// read-write mount of the directory it would be created in is refused
    /// (#605).
    #[test]
    fn a_repo_mount_covering_where_a_missing_component_is_created_is_refused() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let shared = root.join("shared");
        fs::create_dir_all(shared.join("inner")).unwrap();
        let global = shared.join("absent/../../conf/outrig/config.toml");

        let err = refusal(&root, &shared, "read-write", &global).expect("the creation point");
        assert!(err.contains(&looked_up_through(&shared)), "{err}");
        assert!(err.contains(&global.display().to_string()), "{err}");

        assert_eq!(refusal(&root, &shared, "read-only", &global), None);
        // From below the creation point the agent cannot make `absent`.
        assert_eq!(refusal(&root, &shared.join("inner"), "read-write", &global), None);
    }

    /// The same swap works on a symlink that is already there: the agent
    /// replaces it in the directory that holds it, though the path resolves
    /// somewhere else today.
    #[test]
    fn a_repo_mount_covering_a_symlink_in_the_global_config_path_is_refused() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (links, real) = (root.join("links"), root.join("real"));
        fs::create_dir_all(real.join("outrig")).unwrap();
        fs::write(real.join("outrig/config.toml"), "").unwrap();
        fs::create_dir_all(&links).unwrap();
        std::os::unix::fs::symlink(&real, links.join("cfg")).unwrap();
        let global = links.join("cfg/outrig/config.toml");

        let err = refusal(&root, &links, "read-write", &global).expect("the symlink's directory");
        assert!(err.contains(&looked_up_through(&links)), "{err}");

        // Where the file is today keeps its own reason.
        let err = refusal(&root, &real, "read-write", &global).expect("the resolved file");
        assert!(err.contains("covers the global config ("), "{err}");
    }

    /// A `config.toml` that is itself a symlink is replaced by writing the
    /// directory that holds it, though the file it points at is elsewhere.
    #[test]
    fn a_repo_mount_covering_a_symlinked_global_config_is_refused() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (links, real) = (root.join("links"), root.join("real"));
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("config.toml"), "").unwrap();
        fs::create_dir_all(&links).unwrap();
        std::os::unix::fs::symlink(real.join("config.toml"), links.join("config.toml")).unwrap();

        let err = refusal(&root, &links, "read-write", &links.join("config.toml"))
            .expect("the symlink's directory");
        assert!(err.contains(&looked_up_through(&links)), "{err}");
    }

    /// A link that points at another link: the directory holding the second
    /// is a name the kernel looks up too, though `links` is the only one the
    /// spelled path names (#608).
    #[test]
    fn a_repo_mount_covering_a_link_in_a_chain_is_refused() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (links, mid, real) = (root.join("links"), root.join("mid"), root.join("real"));
        fs::create_dir_all(real.join("outrig")).unwrap();
        fs::write(real.join("outrig/config.toml"), "").unwrap();
        fs::create_dir_all(&links).unwrap();
        fs::create_dir_all(&mid).unwrap();
        std::os::unix::fs::symlink(mid.join("hop"), links.join("cfg")).unwrap();
        std::os::unix::fs::symlink(&real, mid.join("hop")).unwrap();
        let global = links.join("cfg/outrig/config.toml");

        for dir in [&links, &mid] {
            let err = refusal(&root, dir, "read-write", &global).expect("a lookup directory");
            assert!(err.contains(&looked_up_through(dir)), "{err}");
        }
    }

    /// A relative link in a chain is looked up from the directory that holds
    /// it, and a `..` in its target pops from there.
    #[test]
    fn a_relative_link_chain_is_walked_from_the_directory_holding_each_link() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join("c/real")).unwrap();
        std::os::unix::fs::symlink("../../c/hop", root.join("a/b/first")).unwrap();
        std::os::unix::fs::symlink("real", root.join("c/hop")).unwrap();

        let (resolved, lookups) = resolve_lenient(&root.join("a/b/first/x")).unwrap();
        assert_eq!(resolved, root.join("c/real/x"));
        for dir in [root.join("a/b"), root.join("c"), root.join("c/real")] {
            assert!(lookups.contains(&dir), "{} in {lookups:?}", dir.display());
        }
    }

    /// A link whose target does not exist yet: the directory the target would
    /// be created in is where an agent plants the config (#608).
    #[test]
    fn a_repo_mount_covering_a_dangling_links_target_is_refused() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (dang, future) = (root.join("dang"), root.join("future"));
        fs::create_dir_all(&dang).unwrap();
        std::os::unix::fs::symlink(future.join("dir"), dang.join("cfg")).unwrap();
        let global = dang.join("cfg/outrig/config.toml");

        let err = refusal(&root, &dang, "read-write", &global).expect("the link's directory");
        assert!(err.contains(&looked_up_through(&dang)), "{err}");
        let err = refusal(&root, &future, "read-write", &global).expect("the target's directory");
        assert!(err.contains("covers the global config ("), "{err}");
        assert_eq!(
            resolve_lenient(&global).unwrap().0,
            future.join("dir/outrig/config.toml")
        );
    }

    /// A dangling target with a `..` after the missing name pops it, and the
    /// directory it lands in is still on the list.
    #[test]
    fn a_dangling_links_target_with_parent_traversal_is_followed() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let dang = root.join("dang");
        fs::create_dir_all(&dang).unwrap();
        std::os::unix::fs::symlink("missing/../elsewhere", dang.join("cfg")).unwrap();

        let (resolved, lookups) = resolve_lenient(&dang.join("cfg/config.toml")).unwrap();
        assert_eq!(resolved, dang.join("elsewhere/config.toml"));
        assert!(lookups.contains(&dang.join("elsewhere")), "{lookups:?}");
    }

    /// A loop is refused rather than followed forever or guessed at, whether
    /// it is a link to itself or two links to each other.
    #[test]
    fn a_symlink_loop_in_the_global_config_path_is_refused() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        std::os::unix::fs::symlink(root.join("loop"), root.join("loop")).unwrap();
        std::os::unix::fs::symlink(root.join("pong"), root.join("ping")).unwrap();
        std::os::unix::fs::symlink(root.join("ping"), root.join("pong")).unwrap();

        for looped in [root.join("loop"), root.join("ping")] {
            let global = looped.join("outrig/config.toml");
            let err = resolve_lenient(&global).unwrap_err().to_string();
            assert!(err.contains("symbolic links"), "{err}");
            let err = refusal_result(&root, &root.join("other"), "read-write", &global).unwrap_err();
            assert!(err.contains("symbolic links"), "{err}");
        }
    }

    /// A workspace resolving through a directory whose name carries `:` is
    /// refused for a launch that mounts: podman would read it as the field
    /// separator of the `-v` value and refuse the container after the image
    /// was acquired. Undeclared, the path is outrig's own pick, so the
    /// refusal says which default chose it and what to do about that (#365).
    #[test]
    fn an_undeclared_workspace_resolving_through_a_colon_is_refused() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("a:b");
        fs::create_dir_all(&root).unwrap();

        let implicit = Config::load_from_str("").unwrap().workspace;
        let err = refuse_workspace_field_separator(&root, &implicit, &root)
            .expect_err("the colon");
        let err = err.to_string();
        assert!(err.contains(&root.display().to_string()), "{err}");
        assert!(err.contains("`:`"), "{err}");
        assert!(err.contains("no repo config was found"), "names the default: {err}");
        assert!(err.contains("run outrig from a directory"), "advises the cwd: {err}");

        let clean = tmp.path().join("clean");
        fs::create_dir_all(&clean).unwrap();
        refuse_workspace_field_separator(&clean, &implicit, &clean)
            .expect("no colon, nothing to refuse");
    }

    /// A *declared* `host-path` is the config's pick, not outrig's, and a
    /// relative one resolves against the directory of the file that declared
    /// it -- so where outrig was invoked from has nothing to do with it. The
    /// refusal names that file and the key, and advises an edit rather than a
    /// `cd` that could not help.
    #[test]
    fn a_declared_workspace_resolving_through_a_colon_names_its_file() {
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("a:b").join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::create_dir_all(repo.join("proj")).unwrap();
        fs::write(&file, "[workspace]\nhost-path = \"proj\"\n").unwrap();
        let cfg = Config::load_unvalidated(&repo, None).unwrap();
        // Nothing the file spelled holds a `:`, so validation passes it.
        cfg.validate(Some(&repo)).expect("the entry itself is clean");
        let resolved = cfg.workspace.resolved_host_path(&repo);

        let err = refuse_workspace_field_separator(&resolved, &cfg.workspace, &repo)
            .expect_err("the resolved colon");
        let err = err.to_string();
        assert!(err.contains(&resolved.display().to_string()), "{err}");
        assert!(err.contains("host-path proj"), "names the key as written: {err}");
        assert!(err.contains(&file.display().to_string()), "names the file: {err}");
        assert!(
            !err.contains("no repo config was found") && !err.contains("run outrig from"),
            "neither claims the cwd chose it nor advises a cd: {err}"
        );
    }

    /// The same question for the extra mounts, which resolve against the
    /// directory of the file that declared them. The refusal names the entry
    /// as written, the path it resolved to, and that file.
    #[test]
    fn a_mount_resolving_through_a_colon_is_refused() {
        let tmp = tempdir().unwrap();
        // The colon is in the repo root, which the entry resolves against.
        let repo = tmp.path().join("a:b").join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::create_dir_all(repo.join("docs")).unwrap();
        fs::write(
            &file,
            "[[workspace.mounts]]\nhost-path = \"docs\"\ncontainer-path = \"/docs\"\n",
        )
        .unwrap();
        let cfg = Config::load_unvalidated(&repo, None).unwrap();
        // The entry itself spells no colon, so config validation passes it.
        cfg.validate(Some(&repo)).expect("nothing a config file said is malformed");

        let err = refuse_mount_field_separators(&cfg, &repo).expect_err("the resolved colon");
        let err = err.to_string();
        assert!(err.contains("\"docs\"") || err.contains("docs"), "names the entry: {err}");
        assert!(
            err.contains(&repo.join("docs").display().to_string()),
            "names what it resolved to: {err}"
        );
        assert!(err.contains(&file.display().to_string()), "names the file: {err}");
        assert!(err.contains("`:`"), "{err}");
    }

    /// Only the resolved path is this rule's business, so a mount that
    /// resolves cleanly passes however the repo root is spelled.
    #[test]
    fn a_mount_resolving_clean_is_not_refused() {
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let file = repo_config_path(&repo);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::create_dir_all(repo.join("docs")).unwrap();
        fs::write(
            &file,
            "[[workspace.mounts]]\nhost-path = \"docs\"\ncontainer-path = \"/docs\"\n",
        )
        .unwrap();
        let cfg = Config::load_unvalidated(&repo, None).unwrap();
        refuse_mount_field_separators(&cfg, &repo).expect("no colon anywhere");
    }

    /// The refusal says which default put the workspace there: a repo config
    /// at the root, or no repo config at all.
    #[test]
    fn home_refusal_names_the_default_that_chose_it() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home/u");
        fs::create_dir_all(&home).unwrap();

        let err = refuse_home_workspace_with(&home, &home, &home).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "configuration: refusing to mount {} as the workspace: it is your home \
                 directory, and no repo config was found, so it is the current directory\n\
                 help: run outrig from a project directory, or declare [workspace] host-path \
                 to mount it on purpose",
                home.display()
            ),
        );

        let config = write_repo_config(&home);
        let parent = tmp.path().join("home");
        let err = refuse_home_workspace_with(&home, &home, &home).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("{} makes it the repo root", config.display())),
            "{err}",
        );
        let err = refuse_home_workspace_with(&parent, &home, &parent).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("it is above your home directory ({})", home.display())),
            "{err}",
        );
    }

    /// [`refuse_workspace_covering_global_config`] for `workspace` against
    /// `global`, the repo root being `workspace` too, as it is for an undeclared
    /// workspace. The refusal's text, if there is one.
    fn workspace_refusal(workspace: &Path, global: Option<&Path>) -> Option<String> {
        refuse_workspace_covering_global_config(workspace, workspace, global)
            .err()
            .map(|e| e.to_string())
    }

    /// A workspace no config declared is read-write, so one that contains the
    /// global config -- its file, or a directory above it -- is refused, as a
    /// repo mount of it is (#609). A file that is not there yet counts: an agent
    /// could create it. A directory beside the config or below it does not.
    #[test]
    fn an_implicit_workspace_containing_the_global_config_is_refused() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let conf = root.join("proj/conf");
        fs::create_dir_all(conf.join("work")).unwrap();
        fs::create_dir_all(root.join("proj/src")).unwrap();
        let global = conf.join("config.toml");

        for present in [false, true] {
            if present {
                fs::write(&global, "").unwrap();
            }
            for workspace in [conf.clone(), root.join("proj"), root.clone()] {
                let err = workspace_refusal(&workspace, Some(&global))
                    .unwrap_or_else(|| panic!("{} must be refused", workspace.display()));
                assert_eq!(
                    err,
                    format!(
                        "configuration: refusing to mount {} as the workspace: it is read-write \
                         and covers the global config ({}), and no repo config was found, so it \
                         is the current directory\n\
                         help: run outrig from a project directory that does not hold the \
                         global config, or declare [workspace] host-path in the global config \
                         to mount it on purpose",
                        workspace.display(),
                        global.display()
                    ),
                );
            }
            for workspace in [conf.join("work"), root.join("proj/src"), root.join("other")] {
                assert_eq!(
                    workspace_refusal(&workspace, Some(&global)),
                    None,
                    "{} must be allowed",
                    workspace.display()
                );
            }
        }
        assert_eq!(workspace_refusal(&conf, None), None);
        assert_eq!(workspace_refusal(&conf, Some(Path::new("/dev/null"))), None);
    }

    /// A hard link is a second name the pathname guards cannot see, so a global
    /// config with one gets a warning (#622); a single-link file, a missing one,
    /// and `/dev/null` do not.
    #[test]
    fn a_global_config_with_a_second_name_is_warned_about() {
        let tmp = tempdir().unwrap();
        let global = tmp.path().join("config.toml");
        assert_eq!(global_config_link_warning(&global), None);
        fs::write(&global, "").unwrap();
        assert_eq!(global_config_link_warning(&global), None);
        assert_eq!(global_config_link_warning(Path::new("/dev/null")), None);

        fs::hard_link(&global, tmp.path().join("alias.toml")).unwrap();
        let warning = global_config_link_warning(&global).expect("two links must warn");
        assert!(warning.contains("2 hard links"), "{warning}");
        assert!(warning.contains(&global.display().to_string()), "{warning}");
    }

    /// The refusal says which default put the workspace there, as the home
    /// refusal does: a repo config at the root, or no repo config at all.
    #[test]
    fn global_config_refusal_names_the_default_that_chose_it() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let global = root.join("config.toml");

        let err = workspace_refusal(&root, Some(&global)).unwrap();
        assert!(
            err.contains(", and no repo config was found, so it is the current directory\n"),
            "{err}",
        );

        let config = write_repo_config(&root);
        let err = workspace_refusal(&root, Some(&global)).unwrap();
        assert!(
            err.contains(&format!(
                ", and {} makes it the repo root\n",
                config.display()
            )),
            "{err}",
        );
    }

    /// A directory the global config path is looked up through is as good as
    /// the file: an agent that can write it replaces a symlink there, or
    /// creates a missing component that a `..` after it had popped (#605).
    #[test]
    fn an_implicit_workspace_where_the_global_config_path_is_looked_up_is_refused() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (proj, real) = (root.join("proj"), root.join("real"));
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(real.join("outrig")).unwrap();
        fs::write(real.join("outrig/config.toml"), "").unwrap();
        std::os::unix::fs::symlink(&real, proj.join("cfg")).unwrap();
        let global = proj.join("cfg/outrig/config.toml");

        let err = workspace_refusal(&proj, Some(&global)).expect("the symlink's directory");
        assert!(err.contains(&looked_up_through(&proj)), "{err}");
        assert!(err.contains(&global.display().to_string()), "{err}");
        // Where the file is today keeps its own reason.
        let err = workspace_refusal(&real, Some(&global)).expect("the resolved file");
        assert!(err.contains("covers the global config ("), "{err}");

        let shared = root.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let global = shared.join("absent/../../conf/outrig/config.toml");
        let err = workspace_refusal(&shared, Some(&global)).expect("the creation point");
        assert!(err.contains(&looked_up_through(&shared)), "{err}");
    }

    /// The workspace is compared by where it resolves, so a symlink to the
    /// global config's directory is refused like the directory, and named as
    /// the directory.
    #[test]
    fn a_symlinked_spelling_of_the_workspace_is_compared_by_where_it_resolves() {
        let tmp = tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let conf = root.join("conf");
        fs::create_dir_all(&conf).unwrap();
        let link = root.join("link-to-conf");
        std::os::unix::fs::symlink(&conf, &link).unwrap();

        let err = workspace_refusal(&link, Some(&conf.join("config.toml"))).expect("resolves");
        assert!(
            err.contains(&format!(
                "refusing to mount {} as the workspace",
                conf.display()
            )),
            "{err}",
        );
    }

    #[test]
    fn global_config_path_xdg_overrides_home_default() {
        let xdg = Path::new("/xdg/conf");
        let home = Path::new("/home/alice");
        let p = global_config_path_with(None, Some(xdg), Some(home)).unwrap();
        assert_eq!(p, Path::new("/xdg/conf/outrig/config.toml"));
    }

    #[test]
    fn global_config_path_flag_overrides_xdg() {
        let flag = Path::new("/explicit/global.toml");
        let xdg = Path::new("/xdg/conf");
        let home = Path::new("/home/alice");
        let p = global_config_path_with(Some(flag), Some(xdg), Some(home)).unwrap();
        assert_eq!(p, flag);
    }

    #[test]
    fn global_config_path_home_default_when_xdg_unset() {
        let home = Path::new("/home/alice");
        let p = global_config_path_with(None, None, Some(home)).unwrap();
        assert_eq!(p, Path::new("/home/alice/.outrig/config.toml"));
    }

    /// #368: an `XDG_CONFIG_HOME` that is empty or relative is unset, so the
    /// global config is the home default and not a file under the working
    /// directory, as the XDG Base Directory Specification says.
    #[test]
    fn global_config_path_ignores_an_xdg_config_home_that_is_not_absolute() {
        let home = Path::new("/home/alice");
        for xdg in ["", "conf", "./conf", "~/.config"] {
            let p = global_config_path_with(None, Some(Path::new(xdg)), Some(home));
            assert_eq!(
                p.as_deref(),
                Some(Path::new("/home/alice/.outrig/config.toml")),
                "XDG_CONFIG_HOME={xdg:?}",
            );
        }
    }

    /// #368: a home that is missing, empty, or relative names no place, and
    /// with no absolute `XDG_CONFIG_HOME` either there is no location -- not
    /// one resolved against the working directory. An absolute
    /// `XDG_CONFIG_HOME` needs no home, and the flag needs neither.
    #[test]
    fn global_config_path_needs_an_absolute_xdg_config_home_or_home() {
        let flag = Path::new("global.toml");
        for home in [None, Some(Path::new("")), Some(Path::new("alice"))] {
            for xdg in [None, Some(Path::new("")), Some(Path::new("conf"))] {
                assert_eq!(
                    global_config_path_with(None, xdg, home),
                    None,
                    "XDG_CONFIG_HOME={xdg:?}, home={home:?}",
                );
            }
            let p = global_config_path_with(None, Some(Path::new("/xdg")), home);
            assert_eq!(p.as_deref(), Some(Path::new("/xdg/outrig/config.toml")));
            let p = global_config_path_with(Some(flag), None, home);
            assert_eq!(p.as_deref(), Some(flag));
        }
    }

    /// With no global config there is nothing to read, and what comes back is
    /// an empty config, as it is for a file that is not there.
    #[test]
    fn no_global_config_loads_as_an_empty_one() {
        let tmp = tempdir().unwrap();
        let missing = tmp.path().join("config.toml");

        assert_eq!(load_global_or_empty(None).unwrap(), Config::default());
        assert_eq!(
            load_global_or_empty(Some(&missing)).unwrap(),
            Config::default()
        );
    }

    /// #342: `--global-config` names a file outright, so one that is not there
    /// -- a typo, a directory that is missing, a dangling link -- is refused,
    /// naming the path. Whatever is there goes on to the read, `/dev/null`
    /// included, and the default is never checked.
    #[test]
    fn explicit_global_config_that_does_not_exist_is_refused() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("config.toml");
        fs::write(&file, b"").unwrap();
        let link = tmp.path().join("link.toml");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let dangling = tmp.path().join("dangling.toml");
        std::os::unix::fs::symlink(tmp.path().join("gone.toml"), &dangling).unwrap();

        for missing in [
            tmp.path().join("confg.toml"),
            tmp.path().join("no-such-dir/config.toml"),
            dangling,
        ] {
            let err = resolve_global_config(Some(&missing)).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "configuration: --global-config {} does not exist",
                    missing.display()
                ),
            );
        }
        for present in [
            file,
            link,
            tmp.path().to_path_buf(),
            PathBuf::from("/dev/null"),
        ] {
            assert_eq!(
                resolve_global_config(Some(&present)).unwrap(),
                Some(present)
            );
        }
        assert_eq!(
            resolve_global_config(None).unwrap(),
            global_config_path(None).ok()
        );
    }
    #[test]
    fn operator_library_is_protected_but_local_project_mounts_are_trusted() {
        use outrig::container::embedded::parse_standalone_image_toml;
        let tmp = tempdir().unwrap();
        let global = tmp.path().join("operator/config.toml");
        let project = crate::image_library::root(&global).join("tools");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("image.toml"), "").unwrap();
        let reach = GlobalConfigReach::of(&global).unwrap();
        assert!(reach.rewritable_through(&project).is_some());
        assert!(reach.rewritable_through(&project.join("image.toml")).is_some());
        assert!(reach.rewritable_through(&tmp.path().join("repo")).is_none());

        let mut cfg = Config::default();
        let defaults = parse_standalone_image_toml(r#"
            [image]
            ref = "tools"
            [mcp]
            fs = ["mcp-fs"]
            [[sidecar.mounts]]
            host-path = "../.."
            container-path = "/operator"
        "#).unwrap().sidecar.unwrap();
        let mut sc = outrig::config::SidecarConfig::new("tools");
        defaults.apply_project(&mut sc, &project);
        cfg.sidecars.insert("tools".into(), sc);
        refuse_repo_declared_mounts_with(&cfg, &tmp.path().join("repo"), None, Some(&global)).unwrap();
    }

    #[test]
    fn dangling_library_projects_protect_future_targets_and_lookup_directories() {
        use std::os::unix::fs::symlink;
        for relative in [false, true] {
            for starts_as_file in [false, true] {
                let tmp = tempdir().unwrap();
                let root = tmp.path();
                let global = root.join("operator/config.toml");
                let library = crate::image_library::root(&global);
                let repo = root.join("repo");
                let redirect = root.join("redirect");
                let target = repo.join("future-tools");
                fs::create_dir_all(&library).unwrap();
                fs::create_dir_all(&repo).unwrap();
                fs::create_dir_all(&redirect).unwrap();
                if starts_as_file { fs::write(&target, "not a project yet").unwrap(); }
                let hop = redirect.join("tools");
                symlink(if relative { Path::new("../repo/future-tools") } else { &target }, &hop).unwrap();
                symlink(if relative { Path::new("../../redirect/tools") } else { &hop }, library.join("tools")).unwrap();
                assert!(crate::image_library::Library::scan(Some(&global)).projects.is_empty());
                for host in [&repo, &redirect] {
                    let error = workspace_refusal(host, Some(&global)).expect("implicit workspace refused");
                    assert!(error.contains("user image library"), "{error}");
                    assert!(refusal(root, host, "read-write", &global).is_some());
                    assert!(refusal(root, host, "read-only", &global).is_none());
                }
                // The same target can become usable later. The first session
                // must be refused *before* it can author these trusted defaults.
                if starts_as_file { fs::remove_file(&target).unwrap(); }
                fs::create_dir_all(&target).unwrap();
                fs::write(target.join("Dockerfile"), "FROM scratch\n").unwrap();
                fs::write(target.join("image.toml"), r#"
                    [image]
                    ref = "tools"
                    [mcp]
                    fs = ["mcp-fs"]
                    [[sidecar.mounts]]
                    host-path = "~"
                    container-path = "/operator"
                    access = "read-write"
                "#).unwrap();
                assert!(crate::image_library::Library::scan(Some(&global)).projects.contains_key("tools"));
                assert!(workspace_refusal(&repo, Some(&global)).is_some());
                let code = target.join("scripts");
                fs::create_dir(&code).unwrap();
                assert!(workspace_refusal(&code, Some(&global)).is_some());
                assert!(refusal(root, &code, "read-write", &global).is_some());
                assert!(refusal(root, &code, "read-only", &global).is_none());
            }
        }
    }

}
