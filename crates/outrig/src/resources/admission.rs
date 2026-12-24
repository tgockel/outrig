//! Linux descriptor authority. There is deliberately no pathname-based fallback.
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::{RequesterClass, ResourceSpec};
use crate::config::{ConfigSource, ResourcePolicy};

fn denied(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

fn clean_absolute(path: &Path) -> io::Result<()> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(denied("resource path must be absolute and contain no '..'"));
    }
    Ok(())
}

/// Pin a trusted root. Crossing a filesystem here is an explicit operator grant;
/// subsequent traversal beneath it forbids every crossing, including bind mounts.
pub(super) fn pin(path: &Path) -> io::Result<File> {
    pin_path(path, true)
}

/// Mount inspection also needs regular-file mountpoints. O_PATH never opens
/// their contents for I/O; source and policy roots still require directories.
fn pin_path(path: &Path, directory: bool) -> io::Result<File> {
    clean_absolute(path)?;
    let root = File::open("/")?;
    open(&root, path.strip_prefix("/").unwrap(), directory, false)
}

fn open(root: &File, path: &Path, directory: bool, beneath: bool) -> io::Result<File> {
    if path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(denied(
            "resource traversal must be relative and contain no '..'",
        ));
    }
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let name =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| denied("NUL in resource path"))?;
    #[repr(C)]
    struct How {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = How {
        flags: (nix::libc::O_CLOEXEC
            | if directory {
                nix::libc::O_PATH | nix::libc::O_DIRECTORY
            } else {
                nix::libc::O_PATH
            }) as u64,
        mode: 0,
        // BENEATH | NO_SYMLINKS (also NO_MAGICLINKS) | optionally NO_XDEV.
        resolve: 0x08 | 0x04 | if beneath { 0x01 } else { 0 },
    };
    // SAFETY: pointers live through the syscall; the returned descriptor is uniquely owned.
    let fd = unsafe {
        nix::libc::syscall(
            nix::libc::SYS_openat2,
            root.as_raw_fd(),
            name.as_ptr(),
            &how as *const How,
            std::mem::size_of::<How>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat2 returned a new owned descriptor.
    let file = unsafe { File::from_raw_fd(fd as i32) };
    let meta = file.metadata()?;
    if !meta.is_dir() && !meta.is_file() {
        return Err(io::Error::from_raw_os_error(nix::libc::EOPNOTSUPP));
    }
    Ok(file)
}

fn identity(file: &File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[derive(Debug)]
struct Protected {
    path: PathBuf,
    file: File,
}

impl Protected {
    fn check(&self) -> io::Result<()> {
        if identity(&pin(&self.path)?)? != identity(&self.file)? {
            return Err(denied(format!(
                "protected resource state path was replaced: {}",
                self.path.display()
            )));
        }
        Ok(())
    }
}

/// State which must never be served. Its declared paths and pinned objects both matter:
/// replacing a pathname fails closed, rather than protecting only the old directory.
#[derive(Debug)]
struct Protection(Vec<Protected>);

impl Protection {
    fn check(&self, candidate: &File) -> io::Result<()> {
        let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
        // An unlinked directory cannot acquire new children; an unlinked file is
        // still the object opened from the authorized tree. Neither has a pathname
        // to compare, and neither can expose a new protected subtree. Keep checking
        // the protected paths themselves so their replacement still fails closed.
        let candidate_place = if candidate.metadata()?.nlink() == 0 {
            None
        } else {
            Some(location(candidate, &mounts)?)
        };
        for protected in &self.0 {
            protected.check()?;
            let exclude = |place: &Location| -> io::Result<()> {
                if candidate_place
                    .as_ref()
                    .is_some_and(|candidate| candidate.overlaps(place))
                {
                    return Err(denied(format!(
                        "resource tree overlaps protected state {}",
                        protected.path.display()
                    )));
                }
                Ok(())
            };
            exclude(&location(&protected.file, &mounts)?)?;
            // Filesystem coordinates stop at mount boundaries. A protected tree
            // also contains the roots mounted beneath it, on any filesystem.
            // Compare their coordinates too, so an alias outside the protected
            // pathname cannot grant access to one of those private subtrees.
            for (_, place) in mounted_trees_beneath(&mounts, &protected.path)? {
                // Use each mount record, not a pathname reopen that would see
                // only the top mount and miss a covered private filesystem.
                exclude(&place)?;
            }
            protected.check()?;
        }
        // A namespace mutation invalidates the alias proof; don't retry the operation.
        if mounts != std::fs::read_to_string("/proc/self/mountinfo")? {
            return Err(denied("mount namespace changed during resource admission"));
        }
        Ok(())
    }
}

/// A directory object pinned by admission. Renaming its original pathname is legitimate;
/// replacing that pathname does not replace this object. Not a catalog grant by itself.
#[derive(Debug)]
pub struct AdmittedSource {
    file: File,
    class: RequesterClass,
    protection: Arc<Protection>,
}

impl AdmittedSource {
    pub(super) fn descriptor(&self) -> &File {
        &self.file
    }

    pub(crate) fn identity(&self) -> io::Result<(u64, u64)> {
        identity(&self.file)
    }
    pub(crate) fn check(&self) -> io::Result<()> {
        self.protection.check(&self.file)
    }

    pub fn requester_class(&self) -> RequesterClass {
        self.class
    }

    /// Open the current regular file or directory under the pinned object. No symlinks,
    /// magic links, special files or mount crossings. Already-open files retain normal
    /// live-file semantics. A serving backend MUST also check catalog generation on each
    /// read; possession of this descriptor is not evidence that a grant is still live.
    pub fn open_relative(&self, path: &Path) -> io::Result<File> {
        let file = self.inspect_relative(path)?;
        self.open_inspected(&file)
    }

    /// Reopen an already inspected object, never its former pathname. Callers retain
    /// the checked descriptor until this completes, including merged directory layers.
    pub(super) fn open_inspected(&self, file: &File) -> io::Result<File> {
        self.check()?;
        self.protection.check(file)?;
        let metadata = file.metadata()?;
        if !metadata.is_dir() && !metadata.is_file() {
            return Err(io::Error::from_raw_os_error(nix::libc::EOPNOTSUPP));
        }
        File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }

    /// Directory listings need type/identity, not permission to read each file's contents.
    pub(super) fn inspect_relative(&self, path: &Path) -> io::Result<File> {
        self.inspect_beneath(&self.file, path)
    }

    /// Internal traversal beneath a retained directory of this source. The caller must
    /// supply its matching layer pin, not reconstruct an anchor from a saved pathname.
    pub(super) fn inspect_beneath(&self, directory: &File, path: &Path) -> io::Result<File> {
        self.check()?;
        self.protection.check(directory)?;
        let file = open(directory, path, false, true)?;
        self.protection.check(&file)?;
        Ok(file)
    }
}

/// Library-owned source authority, shared by every launch adapter.
///
/// Session/mountpoint parents, logs, and the host runtime registry must already exist,
/// outside every container-visible tree. Pin them before writing control or audit data.
/// Call `check_visible_tree` for all workspace/static mounts, including late sidecars,
/// and again at bind time. The runtime must bind the checked object, not re-open its path.
/// No constructor or operation starts an engine or probes FUSE.
#[derive(Debug)]
pub struct SourceAdmission {
    roots: Vec<(PathBuf, File)>,
    protection: Arc<Protection>,
    home: File,
}

impl SourceAdmission {
    pub fn new(
        policy: &ResourcePolicy,
        session_dir: &Path,
        log_dir: &Path,
        runtime_dir: &Path,
    ) -> io::Result<Self> {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| denied("HOME is required for repository resource guards"))?;
        Self::with_home(policy, session_dir, log_dir, runtime_dir, Path::new(&home))
    }

    fn with_home(
        policy: &ResourcePolicy,
        session_dir: &Path,
        log_dir: &Path,
        runtime_dir: &Path,
        home: &Path,
    ) -> io::Result<Self> {
        let protection = Arc::new(Protection(
            [session_dir, log_dir, runtime_dir]
                .into_iter()
                .map(|path| {
                    Ok(Protected {
                        path: path.to_path_buf(),
                        file: pin(path)?,
                    })
                })
                .collect::<io::Result<_>>()?,
        ));
        let roots = policy
            .agent_roots
            .iter()
            .map(|path| Ok((path.clone(), pin(path)?)))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            roots,
            protection,
            home: pin(home)?,
        })
    }

    fn admit(&self, file: File, class: RequesterClass) -> io::Result<AdmittedSource> {
        self.protection.check(&file)?;
        Ok(AdmittedSource {
            file,
            class,
            protection: Arc::clone(&self.protection),
        })
    }

    pub(super) fn check_service_paths(
        &self,
        session: &Path,
        logs: &Path,
        runtime: &Path,
    ) -> io::Result<()> {
        for (pinned, path) in self.protection.0.iter().zip([session, logs, runtime]) {
            pinned.check()?;
            if path != pinned.path {
                return Err(denied(
                    "resource service protection paths differ from admission",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn audit_file(&self) -> io::Result<(File, File)> {
        let log = &self.protection.0[1];
        log.check()?;
        let parent = File::open(format!("/proc/self/fd/{}", log.file.as_raw_fd()))?;
        let fd = unsafe {
            nix::libc::openat(
                parent.as_raw_fd(),
                c"resources.jsonl".as_ptr(),
                nix::libc::O_WRONLY
                    | nix::libc::O_CREAT
                    | nix::libc::O_EXCL
                    | nix::libc::O_NOFOLLOW
                    | nix::libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((unsafe { File::from_raw_fd(fd) }, parent))
    }

    /// Only the inherited supervisor channel may supply an already-pinned directory.
    pub(super) fn receive_source(
        &self,
        file: File,
        class: RequesterClass,
    ) -> io::Result<AdmittedSource> {
        if !file.metadata()?.is_dir() {
            return Err(denied("transferred source is not a directory"));
        }
        self.admit(file, class)
    }

    /// Agent authority is fixed by this entry point, not a requester field in JSON.
    /// A root's spelling selects its pinned object even after a legitimate rename.
    pub fn admit_agent(&self, path: &Path) -> io::Result<AdmittedSource> {
        clean_absolute(path)?;
        let (name, root) = self
            .roots
            .iter()
            .filter(|(name, _)| path.starts_with(name))
            .max_by_key(|(name, _)| name.components().count())
            .ok_or_else(|| denied("source is outside resource-policy.agent-roots"))?;
        self.admit(
            open(root, path.strip_prefix(name).unwrap(), true, true)?,
            RequesterClass::Agent,
        )
    }

    /// Explicit operator grant; agent roots do not constrain it. Protected state does.
    pub fn admit_human(&self, path: &Path) -> io::Result<AdmittedSource> {
        self.admit(pin(path)?, RequesterClass::Human)
    }

    /// Admit a configured seed with its provenance. Repository read-only mount guards
    /// apply here in the library: neither the operator's home nor an ancestor is allowed.
    /// Global and hand-built specs are explicit trusted operator grants.
    pub fn admit_seed(&self, spec: &ResourceSpec, index: usize) -> io::Result<AdmittedSource> {
        let path = spec
            .sources()
            .get(index)
            .ok_or_else(|| denied("unknown resource seed index"))?;
        // Relative config sources may legitimately contain '..'. Normalize before the
        // no-symlink walk; unlike canonicalize-then-open, no symlink is ever followed.
        let file = pin(&crate::config::lexical(path))?;
        if matches!(
            spec.config_source(),
            Some(ConfigSource::Repo { .. } | ConfigSource::RepoFile { .. })
        ) {
            let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
            if location(&self.home, &mounts)?.is_under(&location(&file, &mounts)?) {
                return Err(denied(format!(
                    "repository resource in {:?} reaches your home directory or above it",
                    spec.config_source()
                )));
            }
        }
        self.admit(file, RequesterClass::Seed)
    }

    /// Validate a container-visible host directory and retain the checked object.
    /// Required for both initial and late-started sidecars. Also refuses a visible
    /// ancestor containing a nested bind alias of protected state.
    pub fn check_visible_tree(&self, path: &Path) -> io::Result<AdmittedSource> {
        let source = self.admit(pin(path)?, RequesterClass::Human)?;
        let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
        let visible = std::fs::read_link(format!("/proc/self/fd/{}", source.file.as_raw_fd()))?;
        for (mountpoint, _) in mounted_trees_beneath(&mounts, &visible)? {
            let nested = pin_path(&mountpoint, false)?;
            self.protection.check(&nested)?;
        }
        if mounts != std::fs::read_to_string("/proc/self/mountinfo")? {
            return Err(denied("mount namespace changed during visible-tree check"));
        }
        Ok(source)
    }
}

/// Every mounted object beneath a namespace path, including regular-file binds.
fn mounted_trees_beneath(mounts: &str, path: &Path) -> io::Result<Vec<(PathBuf, Location)>> {
    let mut points = Vec::new();
    for row in mounts.lines() {
        let fields: Vec<_> = row.split_whitespace().collect();
        if fields.len() < 6 {
            return Err(denied("invalid mountinfo"));
        }
        let point = unescape(fields[4])?;
        if point.starts_with(path) {
            let (major, minor) = fields[2]
                .split_once(':')
                .ok_or_else(|| denied("invalid mountinfo device"))?;
            let major = major
                .parse()
                .map_err(|_| denied("invalid mountinfo device"))?;
            let minor = minor
                .parse()
                .map_err(|_| denied("invalid mountinfo device"))?;
            points.push((
                point,
                Location {
                    device: nix::libc::makedev(major, minor),
                    path: unescape(fields[3])?,
                },
            ));
        }
    }
    Ok(points)
}

/// Coordinates within a filesystem, not a mount namespace pathname. Comparing
/// mountpoint strings alone misses bind aliases; mountinfo's root identifies them.
#[derive(Debug)]
struct Location {
    device: u64,
    path: PathBuf,
}
impl Location {
    fn is_under(&self, other: &Self) -> bool {
        self.device == other.device && self.path.starts_with(&other.path)
    }
    fn overlaps(&self, other: &Self) -> bool {
        self.is_under(other) || other.is_under(self)
    }
}

fn location(file: &File, mounts: &str) -> io::Result<Location> {
    let fd = file.as_raw_fd();
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:").map(str::trim))
        .ok_or_else(|| denied("missing descriptor mount identity"))?;
    // SCM_RIGHTS preserves the original mount object. In a cloned Podman mount namespace
    // its mnt_id need not occur in our mountinfo. Translate only the protection observation:
    // open a local O_PATH alias, prove it is the SAME object, then use its mount coordinates.
    // The original descriptor remains the sole source authority and serves all contents.
    let local;
    let local_info;
    let id = if mounts
        .lines()
        .any(|line| line.split_whitespace().next() == Some(id))
    {
        id
    } else {
        let name = std::fs::read_link(format!("/proc/self/fd/{fd}"))?;
        local = pin_path(&name, false)?;
        if identity(&local)? != identity(file)?
            || name != std::fs::read_link(format!("/proc/self/fd/{fd}"))?
        {
            return Err(denied(
                "transferred resource has no verifiable local protection alias",
            ));
        }
        local_info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", local.as_raw_fd()))?;
        local_info
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:").map(str::trim))
            .ok_or_else(|| denied("missing local descriptor mount identity"))?
    };
    let row = mounts
        .lines()
        .find(|line| line.split_whitespace().next() == Some(id))
        .ok_or_else(|| denied("descriptor mount no longer present"))?;
    let fields: Vec<_> = row.split_whitespace().collect();
    if fields.len() < 6 {
        return Err(denied("invalid mountinfo"));
    }
    let path = std::fs::read_link(format!("/proc/self/fd/{fd}"))?;
    let mountpoint = unescape(fields[4])?;
    let relative = path
        .strip_prefix(&mountpoint)
        .map_err(|_| denied("descriptor moved outside its mount"))?;
    // Verify the pathname observation still identifies the pinned object. This is only
    // a protection proof: source traversal itself NEVER uses this pathname.
    // O_PATH does not open a device, FIFO or socket for I/O.
    let current = nix::fcntl::open(
        &path,
        nix::fcntl::OFlag::O_PATH | nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )?;
    let current = File::from(current);
    if identity(&current)? != identity(file)?
        || path != std::fs::read_link(format!("/proc/self/fd/{fd}"))?
    {
        return Err(denied("resource object moved during protection check"));
    }
    Ok(Location {
        device: file.metadata()?.dev(),
        path: unescape(fields[3])?.join(relative),
    })
}

fn unescape(text: &str) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = Vec::new();
    let mut input = text.as_bytes().iter().copied();
    while let Some(byte) = input.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let mut value = 0u16;
        for _ in 0..3 {
            let digit = input
                .next()
                .filter(|b| (b'0'..=b'7').contains(b))
                .ok_or_else(|| denied("invalid mountinfo escape"))?;
            value = value * 8 + (digit - b'0') as u16;
        }
        bytes.push(u8::try_from(value).map_err(|_| denied("invalid mountinfo escape"))?);
    }
    Ok(std::ffi::OsString::from_vec(bytes).into())
}

#[cfg(test)]
pub(crate) mod tests;
