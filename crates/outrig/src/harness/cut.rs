//! A reversible cut and immutable selected bytes, independent of publication.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use super::history::Conversation;
use super::{Designation, Preparation, PrepareOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// An asynchronous call to the owner's storage, not a publication acknowledgement.
pub type StorageFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// Stable position and content of one immutable staged package.
///
/// JSON keeps the four scalar identity fields and encodes `resumed_from` as null
/// or a nearest-parent-first array of those scalar fields (without further
/// `resumed_from` members). Readers also accept the former nested-object shape.
/// This bounds wire nesting and keeps size linear in the number of ancestors;
/// the public, linked in-memory representation is unchanged. Older readers that
/// only accept nested objects cannot read newly written nonempty ancestry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Checkpoint {
    /// Session which produced this package.
    pub session: String,
    /// Monotonically increasing cut number in that session.
    pub sequence: u64,
    /// Event-stream sequence at the cut.
    pub since: u64,
    /// BLAKE3 digest of the serialized immutable package.
    pub digest: String,
    /// Checkpoint from which this session was resumed, if any.
    pub resumed_from: Option<Box<Checkpoint>>,
}

// A flat entry deliberately cannot contain ancestry of its own.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointEntry {
    session: String,
    sequence: u64,
    since: u64,
    digest: String,
}

impl Serialize for Checkpoint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeSeq, SerializeStruct};

        struct Ancestry<'a>(&'a Checkpoint);
        impl Serialize for Ancestry<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                #[derive(Serialize)]
                struct Entry<'a> {
                    session: &'a str,
                    sequence: u64,
                    since: u64,
                    digest: &'a str,
                }
                let mut sequence = serializer.serialize_seq(None)?;
                let mut ancestor = Some(self.0);
                while let Some(checkpoint) = ancestor {
                    sequence.serialize_element(&Entry {
                        session: &checkpoint.session,
                        sequence: checkpoint.sequence,
                        since: checkpoint.since,
                        digest: &checkpoint.digest,
                    })?;
                    ancestor = checkpoint.resumed_from.as_deref();
                }
                sequence.end()
            }
        }

        let mut checkpoint = serializer.serialize_struct("Checkpoint", 5)?;
        checkpoint.serialize_field("session", &self.session)?;
        checkpoint.serialize_field("sequence", &self.sequence)?;
        checkpoint.serialize_field("since", &self.since)?;
        checkpoint.serialize_field("digest", &self.digest)?;
        checkpoint.serialize_field("resumed_from", &self.resumed_from.as_deref().map(Ancestry))?;
        checkpoint.end()
    }
}

impl<'de> Deserialize<'de> for Checkpoint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Ancestry {
            Flat(Vec<CheckpointEntry>),
            Legacy(Box<Checkpoint>),
        }
        #[derive(Deserialize)]
        struct Wire {
            session: String,
            sequence: u64,
            since: u64,
            digest: String,
            resumed_from: Option<Ancestry>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let resumed_from = match wire.resumed_from {
            None => None,
            Some(Ancestry::Legacy(parent)) => Some(parent),
            Some(Ancestry::Flat(entries)) => {
                let mut parent = None;
                for entry in entries.into_iter().rev() {
                    parent = Some(Box::new(Checkpoint {
                        session: entry.session,
                        sequence: entry.sequence,
                        since: entry.since,
                        digest: entry.digest,
                        resumed_from: parent,
                    }));
                }
                parent
            }
        };
        Ok(Self {
            session: wire.session,
            sequence: wire.sequence,
            since: wire.since,
            digest: wire.digest,
            resumed_from,
        })
    }
}

impl Checkpoint {
    /// Whether this checkpoint is strictly later than `older` in its session or ancestry.
    /// Siblings resumed from one parent cannot be ordered; the owner fences them.
    pub fn follows(&self, older: &Checkpoint) -> bool {
        if self.session == older.session {
            return self.sequence > older.sequence;
        }
        self.resumed_from
            .as_deref()
            .is_some_and(|parent| parent == older || parent.follows(older))
    }

    /// Identify a staged package without relying on a lossy event or a storage path.
    pub fn for_package(
        session: String,
        sequence: u64,
        resumed_from: Option<Box<Checkpoint>>,
        package: &Package,
    ) -> Self {
        struct Digest(blake3::Hasher);
        impl Write for Digest {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut digest = Digest(blake3::Hasher::new());
        serde_json::to_writer(&mut digest, package).expect("a captured package is serializable");
        Self {
            session,
            sequence,
            since: package.manifest().sequence,
            digest: digest.0.finalize().to_hex().to_string(),
            resumed_from,
        }
    }
}

/// An adapter's definitive answer to a publish request. Transport loss is an
/// error of the future, not an assertion that publication failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PublishAnswer {
    /// Durably acknowledged.
    Acknowledged,
    /// The adapter refused an older checkpoint or a policy violation.
    Refused,
    /// The adapter knows publication failed and retained the staged package.
    Failed {
        /// Why no durable publication occurred.
        cause: String,
    },
}

/// Owner-provided persistence. Staging must not be confused with publication.
pub trait Storage: Send + Sync {
    /// Keep this immutable package under its identity, without publishing it.
    fn stage<'a>(&'a self, identity: &'a str, package: Package) -> StorageFuture<'a, ()>;
    /// Read an already staged package by identity.
    fn read<'a>(&'a self, identity: &'a str) -> StorageFuture<'a, Option<Package>>;
    /// Publish only if this checkpoint is not older than the durable latest checkpoint.
    /// `PublishAnswer` distinguishes acknowledgement, refusal and definite failure;
    /// `Err` means the answer or persistence is unknown. Repeated calls with the
    /// same identity must be idempotent. Within a lineage, delayed older uploads
    /// must never replace newer checkpoints; sibling sessions require owner fencing.
    fn publish<'a>(
        &'a self,
        _checkpoint: &'a Checkpoint,
        _package: Package,
    ) -> StorageFuture<'a, PublishAnswer> {
        Box::pin(async {
            Ok(PublishAnswer::Failed {
                cause: "storage does not support publication".into(),
            })
        })
    }
    /// Ask whether this exact identity was acknowledged, to resolve a lost reply.
    fn acknowledged<'a>(&'a self, _checkpoint: &'a Checkpoint) -> StorageFuture<'a, bool> {
        Box::pin(async { Err("storage does not support acknowledgement lookup".into()) })
    }
}

/// Durable publication result, independent of the later cleanup report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PublicationOutcome {
    /// Adapter acknowledged the checkpoint as durable.
    Committed {
        /// Acknowledged checkpoint.
        checkpoint: Checkpoint,
    },
    /// No package could be read or a request failed before publication.
    Failed {
        /// Checkpoint that could not be published.
        checkpoint: Checkpoint,
        /// Failure reason.
        cause: String,
    },
    /// Answer absent: query the adapter by this identity before retrying.
    Uncertain {
        /// Identity to resolve at the adapter.
        checkpoint: Checkpoint,
        /// Why an acknowledgement was not observed.
        cause: String,
    },
}

/// A staged save's asynchronous publication, shared by every caller of that save.
#[derive(Debug, Clone)]
pub struct PublicationHandle {
    pub(crate) receiver: tokio::sync::watch::Receiver<Option<PublicationOutcome>>,
    pub(crate) checkpoint: Checkpoint,
}

impl PublicationHandle {
    /// Wait for the adapter's answer (not for cleanup or resource-stop proof).
    pub async fn outcome(&mut self) -> PublicationOutcome {
        loop {
            if let Some(result) = self.receiver.borrow_and_update().clone() {
                return result;
            }
            if self.receiver.changed().await.is_err() {
                // The sender holds until it publishes a result; a dropped sender is never
                // a durable acknowledgement. The original staged identity remains available.
                return PublicationOutcome::Uncertain {
                    checkpoint: self.checkpoint.clone(),
                    cause: "publication task ended without an answer".into(),
                };
            }
        }
    }
}

/// An owner-controlled save cancellation signal, independent of the executor's token type.
#[derive(Debug, Clone, Default)]
pub struct SaveCancellation(tokio_util::sync::CancellationToken);

impl SaveCancellation {
    /// A fresh, uncancelled signal.
    pub fn new() -> Self {
        Self::default()
    }
    /// Abandon the save without rolling back completed work.
    pub fn cancel(&self) {
        self.0.cancel();
    }
    /// Whether the owner has cancelled it.
    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    /// Wait until the owner cancels: for an owner whose save waits on something of its
    /// own, such as a lock, before the save itself can look at this signal.
    pub async fn cancelled(&self) {
        self.0.cancelled().await;
    }
}

#[cfg(test)]
#[derive(Clone)]
pub struct BeforeExecution(pub Arc<dyn Fn() + Send + Sync>);
#[cfg(test)]
impl std::fmt::Debug for BeforeExecution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BeforeExecution")
    }
}

/// Optional session-owned checkpoint cadence, disabled unless the builder sets it.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SaveCadence {
    /// Save after each N completed primary rounds, when set.
    pub rounds: Option<std::num::NonZeroU64>,
    /// Save after this much wall time has elapsed between completed rounds, when set.
    pub interval: Option<Duration>,
}

impl SaveCadence {
    /// Configure round and elapsed-time triggers; either may be absent.
    pub fn new(rounds: Option<std::num::NonZeroU64>, interval: Option<Duration>) -> Self {
        Self { rounds, interval }
    }
}

/// Options for a save. Every phase shares one deadline.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SaveOptions {
    /// Internal origin marker for the assessment's cadence facts.
    pub(crate) cadence: bool,
    /// Test-only callback between the initial inventory and execution stop.
    #[cfg(test)]
    pub before_execution: Option<BeforeExecution>,
    /// Optional agent preparation. `None` captures the standing designation as is.
    pub preparation: Option<PrepareOptions>,
    /// Overall operation budget, capped at sixty seconds.
    pub deadline: Duration,
    /// Explicitly accept a package with named, unproven writers. Defaults to false.
    pub allow_degraded: bool,
    /// Interval between selected-state reads, clamped to 10 ms through one second.
    pub barrier: Duration,
    /// Maximum selected file bytes retained in a package. Defaults to 256 MiB.
    pub max_bytes: u64,
    /// Cancelling releases the cut; completed preparation effects are not rolled back.
    pub cancellation: SaveCancellation,
}

impl Default for SaveOptions {
    fn default() -> Self {
        Self {
            cadence: false,
            #[cfg(test)]
            before_execution: None,
            preparation: Some(PrepareOptions::default()),
            deadline: Duration::from_secs(30),
            allow_degraded: false,
            barrier: Duration::from_millis(250),
            max_bytes: 256 << 20,
            cancellation: SaveCancellation::new(),
        }
    }
}

/// What the cut achieved. Publication and acknowledgement belong to a later operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CutStatus {
    /// Staged without any known writer left unproven.
    Staged,
    /// Staged with explicitly accepted, named uncertainty.
    Degraded,
    /// No package was staged.
    Refused,
    /// Close or storage failure prevented the operation.
    Failed,
    /// The owner cancelled; nothing was rolled back.
    Cancelled,
}

/// A save result, including preparation even when capture was refused.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SaveOutcome {
    /// What the cut achieved.
    pub status: CutStatus,
    /// Package identity, once captured (not proof of publication).
    pub identity: Option<String>,
    /// Content-addressed checkpoint position, once the package is captured.
    pub checkpoint: Option<Checkpoint>,
    /// Publication continues after the immutable cut releases its pause.
    pub publication: Option<PublicationHandle>,
    /// True only after storage confirmed staging; remains true if later release fails.
    pub staged: bool,
    /// Refusals, unproven writers, or the failure/cancellation reason.
    pub blockers: Vec<String>,
    /// Agent replies and designations that survive failure or cancellation unchanged.
    pub preparation: Option<Preparation>,
    /// Observations retained on cancellation; never an exhaustive side-effect inventory.
    pub effects: Option<PreparationEffects>,
}

/// An observed file-write attempt, not proof that the open or mutation succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct WriteAttempt {
    /// The agent whose execution attempted the mutation.
    pub agent: String,
    /// Named path, without reading its bytes or following symlinks.
    pub path: String,
    /// Python audit operation (`open`, `os.remove`, etc.).
    pub operation: String,
}

/// Preparation observations and retained irreversible cut effects. Running work can finish later.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct PreparationEffects {
    /// Bounded newly committed turns since the save began; no pre-save boundary turn is copied.
    pub turns: BTreeMap<String, Vec<super::history::Turn>>,
    /// Omitted new turns per agent; `None` when a busy store prevented counting them.
    pub turns_omitted: BTreeMap<String, Option<u64>>,
    /// Retained irreversible cut effects, including prior failed attempts and unacknowledged work.
    pub dispositions: Vec<Value>,
    /// Standing selection at cancellation, not a captured selection.
    pub designation: Designation,
    /// Bounded observations of mutation attempts, not a workspace scan.
    pub write_attempts: Vec<WriteAttempt>,
    /// Attempts whose details exceeded the observation window.
    pub omitted: u64,
    /// Always true: native/subprocess writes and later effects need not be observed.
    pub incomplete: bool,
}

/// One captured file or directory. Paths must be revalidated before any restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CapturedFile {
    /// Container path within the explicitly designated set.
    pub path: PathBuf,
    /// Host path from which the bytes were captured.
    pub host_path: PathBuf,
    /// BLAKE3 digest of the captured bytes.
    pub digest: String,
    /// Byte length.
    pub size: u64,
    /// True for a selected directory; its digest covers its immediate entry names.
    pub directory: bool,
}

/// The versioned description of a cut. No undesignated file is included.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Manifest {
    /// Manifest format, currently one.
    pub version: u64,
    /// Session-scoped unique checkpoint identity.
    pub identity: String,
    /// Last event before the histories were exported.
    pub sequence: u64,
    /// Exact selection captured.
    pub designation: Designation,
    /// Every selected regular file, recursively for a designated directory.
    pub files: Vec<CapturedFile>,
    /// Entries that could not be captured; capture currently refuses any such entry.
    pub unsupported: Vec<String>,
    /// Writers whose hold/quiescence was established.
    pub quiesced: Vec<String>,
    /// Successful owner-adapter snapshots; these writers were covered, not quiesced.
    /// Omitted when empty to preserve the serialization and digests of older packages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mount_captures: Vec<super::MountCaptureRecord>,
    /// Known writers whose quiescence or snapshot coverage was not proven.
    pub uncontrolled: Vec<String>,
    /// Application and named facilities/services/channels the owner must supply on restore.
    pub obligations: Value,
    /// Recorded positions and terminal dispositions of work at the cut.
    pub dispositions: Vec<Value>,
    /// Calls whose effects are unknown; never automatically replayed.
    pub uncertainty: Vec<Value>,
}

/// Immutable, owned bytes. There is no writable staging path to race or chmod back to writable.
/// Accessors borrow only; cloning shares the immutable allocation. Serialized copies are independent.
#[derive(Debug, Clone)]
pub struct Package(Arc<Contents>);

impl Serialize for Package {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for Package {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Contents::deserialize(deserializer).map(|contents| Self(Arc::new(contents)))
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Contents {
    manifest: Manifest,
    histories: BTreeMap<String, Conversation>,
    #[serde(with = "file_bytes")]
    files: BTreeMap<PathBuf, Vec<u8>>,
}

impl Package {
    /// Validate the package format, histories and designated file payloads before starting
    /// resources. Owner-specific root selection and mount validation happen at resume.
    pub fn validate_resume(&self) -> Result<(), String> {
        super::resume::validate(self)
    }

    /// The immutable manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.0.manifest
    }
    /// Exported conversations, by agent id.
    pub fn histories(&self) -> &BTreeMap<String, Conversation> {
        &self.0.histories
    }
    /// Captured bytes for a container path.
    pub fn file(&self, path: &Path) -> Option<&[u8]> {
        self.0.files.get(path).map(Vec::as_slice)
    }
    pub(crate) fn file_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.0.files.keys()
    }

    pub(crate) fn new(
        manifest: Manifest,
        histories: BTreeMap<String, Conversation>,
        files: BTreeMap<PathBuf, Vec<u8>>,
    ) -> Self {
        Self(Arc::new(Contents {
            manifest,
            histories,
            files,
        }))
    }
}

// openat2 resolves the entire path relative to a pinned mount/directory descriptor. A swapped
// ancestor or symlink cannot redirect the read outside the owner's selected mount. Unsupported
// kernels refuse rather than silently falling back to a racy path lookup.
pub(crate) fn open_beneath(root: &std::fs::File, path: &Path) -> Result<std::fs::File, String> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    #[repr(C)]
    struct How {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = How {
        flags: (nix::libc::O_RDONLY | nix::libc::O_CLOEXEC | nix::libc::O_NONBLOCK) as u64,
        mode: 0,
        resolve: 0x08 | 0x04 | 0x01,
    }; // RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV
    // SAFETY: both pointers remain valid for the syscall; a successful fd is uniquely owned.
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
        return Err(format!(
            "{}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: the successful syscall returned a fresh owned descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(fd as i32) })
}

#[derive(Debug, Default)]
pub(crate) struct Capture {
    seen: std::collections::BTreeSet<PathBuf>,
    pub(crate) files: BTreeMap<PathBuf, Vec<u8>>,
    pub(crate) entries: Vec<CapturedFile>,
}

#[cfg(test)]
pub(crate) fn capture(
    selections: &super::continuation::Selections,
    designation: &Designation,
    max_bytes: u64,
) -> Result<Capture, String> {
    capture_controlled(selections, designation, max_bytes, &[], &|| false)
}

#[cfg(test)]
pub(crate) fn capture_controlled(
    selections: &super::continuation::Selections,
    designation: &Designation,
    max_bytes: u64,
    mounts: &[PathBuf],
    stopped: &dyn Fn() -> bool,
) -> Result<Capture, String> {
    capture_impl(
        selections,
        designation,
        max_bytes,
        mounts,
        &CaptureCheck {
            stopped,
            view: None,
        },
    )
}

pub(crate) fn capture_verified(
    selections: &super::continuation::Selections,
    designation: &Designation,
    max_bytes: u64,
    view: &crate::python::process_view::VerifiedView,
    stopped: &dyn Fn() -> bool,
) -> Result<Capture, String> {
    let captured = capture_impl(
        selections,
        designation,
        max_bytes,
        &view.mounts,
        &CaptureCheck {
            stopped,
            view: Some(view),
        },
    )?;
    view.verify()?;
    Ok(captured)
}

struct CaptureCheck<'a> {
    stopped: &'a dyn Fn() -> bool,
    view: Option<&'a crate::python::process_view::VerifiedView>,
}

fn capture_impl(
    selections: &super::continuation::Selections,
    designation: &Designation,
    max_bytes: u64,
    mounts: &[PathBuf],
    checks: &CaptureCheck<'_>,
) -> Result<Capture, String> {
    let mut capture = Capture {
        seen: Default::default(),
        files: BTreeMap::new(),
        entries: Vec::new(),
    };
    let mut remaining = max_bytes;
    for selected in &designation.paths {
        check_capture(checks.stopped)?;
        if mounts
            .iter()
            .any(|mount| mount != &selected.path && mount.starts_with(&selected.path))
        {
            return Err(format!(
                "selected path {} spans a nested container mount; designate mount-local paths separately",
                selected.path.display()
            ));
        }
        let file = selections.open_selected(selected)?;
        visit(
            file,
            &selected.path,
            &selected.host_path,
            &mut capture,
            &mut remaining,
            0,
            checks,
        )?;
    }
    capture.entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(capture)
}

fn visit(
    mut file: std::fs::File,
    path: &Path,
    host: &Path,
    capture: &mut Capture,
    remaining: &mut u64,
    depth: usize,
    checks: &CaptureCheck<'_>,
) -> Result<(), String> {
    check_capture(checks.stopped)?;
    if capture.seen.contains(path) {
        return Ok(());
    }
    if depth > 128 || capture.seen.len() >= 10_000 {
        return Err("selected set exceeds capture entry/depth bound".into());
    }
    capture.seen.insert(path.into());
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if let Some(view) = checks.view {
        view.check(path, &metadata)?;
    }
    if metadata.is_dir() {
        let directory = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mut names = Vec::new();
        for entry in std::fs::read_dir(directory)
            .map_err(|error| error.to_string())?
            .take(10_001)
        {
            check_capture(checks.stopped)?;
            names.push(entry.map_err(|error| error.to_string())?.file_name());
        }
        if names.len() > 10_000 {
            return Err("selected directory exceeds capture entry bound".into());
        }
        names.sort();
        let mut digest = blake3::Hasher::new();
        for name in &names {
            digest.update(&(name.as_bytes().len() as u64).to_le_bytes());
            digest.update(name.as_bytes());
        }
        capture.entries.push(CapturedFile {
            path: path.into(),
            host_path: host.into(),
            digest: digest.finalize().to_hex().to_string(),
            size: 0,
            directory: true,
        });
        for name in names {
            check_capture(checks.stopped)?;
            let child = open_beneath(&file, Path::new(&name))?;
            visit(
                child,
                &path.join(&name),
                &host.join(&name),
                capture,
                remaining,
                depth + 1,
                checks,
            )?;
        }
    } else if metadata.is_file() {
        if metadata.len() > *remaining {
            return Err(format!(
                "{} exceeds the capture byte budget",
                path.display()
            ));
        }
        let mut bytes = Vec::new();
        let mut buffer = [0; 64 << 10];
        loop {
            check_capture(checks.stopped)?;
            let available = remaining
                .saturating_sub(bytes.len() as u64)
                .saturating_add(1)
                .min(buffer.len() as u64) as usize;
            let count = file
                .read(&mut buffer[..available])
                .map_err(|error| error.to_string())?;
            if count == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..count]);
            if bytes.len() as u64 > *remaining {
                return Err("selected files grew past the capture byte budget".into());
            }
        }
        check_capture(checks.stopped)?;
        *remaining -= bytes.len() as u64;
        capture.entries.push(CapturedFile {
            path: path.into(),
            host_path: host.into(),
            digest: blake3::hash(&bytes).to_hex().to_string(),
            size: bytes.len() as u64,
            directory: false,
        });
        capture.files.insert(path.into(), bytes);
    } else {
        return Err(format!(
            "{} is not a regular file or directory",
            path.display()
        ));
    }
    Ok(())
}

fn check_capture(stopped: &dyn Fn() -> bool) -> Result<(), String> {
    if stopped() {
        Err("capture cancelled or deadline expired".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::continuation::{DesignatedPath, Selections};
    use super::*;

    #[test]
    fn capture_only_selected_trees_and_refuses_symlink_replacement_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("selected")).unwrap();
        std::fs::create_dir(root.join("selected/empty")).unwrap();
        std::fs::write(root.join("selected/one"), b"one").unwrap();
        std::fs::write(root.join("dirty"), b"not selected").unwrap();
        let selections = Selections::new(vec![(root.into(), root.into())]);
        let designation = Designation {
            paths: vec![DesignatedPath {
                path: root.join("selected"),
                host_path: root.join("selected"),
                agent: "primary".into(),
            }],
            ..Default::default()
        };
        let captured = capture(&selections, &designation, 3).unwrap();
        assert_eq!(captured.files.len(), 1);
        assert_eq!(captured.entries.len(), 3); // including the empty directory
        assert_eq!(captured.files[&root.join("selected/one")], b"one");
        assert!(
            capture(&selections, &designation, 2)
                .unwrap_err()
                .contains("budget")
        );
        std::fs::rename(root.join("selected"), root.join("old")).unwrap();
        std::os::unix::fs::symlink(root.join("old"), root.join("selected")).unwrap();
        assert!(capture(&selections, &designation, 100).is_err());
    }

    #[test]
    fn descriptor_resolution_cannot_escape_or_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::File::open(dir.path()).unwrap();
        std::os::unix::fs::symlink("/etc", dir.path().join("escape")).unwrap();
        assert!(open_beneath(&root, Path::new("escape/passwd")).is_err());
        assert!(open_beneath(&root, Path::new("../outside")).is_err());
        assert!(open_beneath(&root, Path::new("/etc/passwd")).is_err());
        let host_root = std::fs::File::open("/").unwrap();
        assert!(
            open_beneath(&host_root, Path::new("proc/version"))
                .unwrap_err()
                .contains("os error 18")
        );
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryStorage(
    std::sync::Mutex<std::collections::BTreeMap<String, crate::harness::Package>>,
    std::sync::Mutex<Published>,
);

#[cfg(test)]
#[derive(Default)]
struct Published {
    latest: Option<Checkpoint>,
    acknowledged: std::collections::HashSet<Checkpoint>,
}

#[cfg(test)]
impl crate::harness::Storage for MemoryStorage {
    fn stage<'a>(
        &'a self,
        identity: &'a str,
        package: crate::harness::Package,
    ) -> crate::harness::StorageFuture<'a, ()> {
        Box::pin(async move {
            let mut staged = self.0.lock().unwrap();
            if let Some(existing) = staged.get(identity) {
                if Checkpoint::for_package(String::new(), 0, None, existing).digest
                    != Checkpoint::for_package(String::new(), 0, None, &package).digest
                {
                    return Err("staged checkpoint identity already has different bytes".into());
                }
            } else {
                staged.insert(identity.into(), package);
            }
            Ok(())
        })
    }
    fn read<'a>(
        &'a self,
        identity: &'a str,
    ) -> crate::harness::StorageFuture<'a, Option<crate::harness::Package>> {
        Box::pin(async move { Ok(self.0.lock().unwrap().get(identity).cloned()) })
    }
    fn publish<'a>(
        &'a self,
        checkpoint: &'a Checkpoint,
        package: Package,
    ) -> StorageFuture<'a, PublishAnswer> {
        Box::pin(async move {
            let identity = &package.manifest().identity;
            if !self.0.lock().unwrap().get(identity).is_some_and(|p| {
                *identity == format!("{}-{}", checkpoint.session, checkpoint.sequence)
                    && Checkpoint::for_package(
                        checkpoint.session.clone(),
                        checkpoint.sequence,
                        checkpoint.resumed_from.clone(),
                        p,
                    ) == *checkpoint
            }) {
                return Err("published package does not match its staged checkpoint".into());
            }
            let mut published = self.1.lock().unwrap();
            match published.latest.as_ref() {
                Some(current) if current == checkpoint => Ok(PublishAnswer::Acknowledged),
                Some(current) if !checkpoint.follows(current) => Ok(PublishAnswer::Refused),
                _ => {
                    published.latest = Some(checkpoint.clone());
                    published.acknowledged.insert(checkpoint.clone());
                    Ok(PublishAnswer::Acknowledged)
                }
            }
        })
    }
    fn acknowledged<'a>(&'a self, checkpoint: &'a Checkpoint) -> StorageFuture<'a, bool> {
        Box::pin(async move { Ok(self.1.lock().unwrap().acknowledged.contains(checkpoint)) })
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;

    fn package(identity: &str) -> Package {
        serde_json::from_value(serde_json::json!({
            "manifest": {"version": 1, "identity": identity, "sequence": 42,
                "designation": Designation::default(), "files": [], "unsupported": [],
                "quiesced": [], "uncontrolled": [], "obligations": {},
                "dispositions": [], "uncertainty": []},
            "histories": {}, "files": {}
        }))
        .unwrap()
    }

    #[test]
    fn checkpoint_wire_is_flat_linear_and_reads_legacy_ancestry() {
        let root = Checkpoint::for_package("root".into(), 1, None, &package("root-1"));
        let legacy = serde_json::json!({
            "session": "child", "sequence": 1, "since": 42, "digest": "old-digest",
            "resumed_from": {
                "session": root.session, "sequence": root.sequence,
                "since": root.since, "digest": root.digest, "resumed_from": null
            }
        });
        let mut checkpoint: Checkpoint =
            serde_json::from_slice(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(checkpoint.resumed_from.as_deref(), Some(&root));
        let new_wire = serde_json::to_value(&checkpoint).unwrap();
        assert!(new_wire["resumed_from"].is_array());
        assert!(new_wire["resumed_from"][0].get("resumed_from").is_none());
        for generation in 0..160 {
            checkpoint = Checkpoint::for_package(
                format!("generation-{generation}"),
                1,
                Some(Box::new(checkpoint)),
                &package("saved-1"),
            );
            // An owner response adds its own nesting, as do directory package manifests.
            let wire = serde_json::to_vec(&serde_json::json!({
                "result": {"checkpoint": checkpoint}
            }))
            .unwrap();
            assert!(wire.len() < 250 * (generation + 3));
            let value: Value = serde_json::from_reader(wire.as_slice()).unwrap();
            let restored: Checkpoint =
                serde_json::from_value(value["result"]["checkpoint"].clone()).unwrap();
            assert_eq!(restored, checkpoint);
            assert!(restored.follows(&root));
            checkpoint = restored;
        }
        let mut malformed = serde_json::to_value(&checkpoint).unwrap();
        malformed["resumed_from"][0]["resumed_from"] = serde_json::json!(null);
        assert!(serde_json::from_value::<Checkpoint>(malformed).is_err());
    }

    #[test]
    fn legacy_package_digest_keeps_opaque_nested_lineage_bytes() {
        let mut legacy = serde_json::to_value(package("legacy-1")).unwrap();
        legacy["manifest"]["obligations"]["resumed_from"] = serde_json::json!({
            "session": "old", "sequence": 1, "since": 42, "digest": "parent-digest",
            "resumed_from": {
                "session": "older", "sequence": 1, "since": 42,
                "digest": "grandparent-digest", "resumed_from": null
            }
        });
        let saved: Package = serde_json::from_value(legacy).unwrap();
        let original_bytes = serde_json::to_vec(&saved).unwrap();
        let legacy_digest = blake3::hash(&original_bytes).to_hex().to_string();
        let restored: Package = serde_json::from_reader(original_bytes.as_slice()).unwrap();
        assert_eq!(serde_json::to_vec(&restored).unwrap(), original_bytes);
        assert_eq!(
            Checkpoint::for_package("legacy".into(), 1, None, &restored).digest,
            legacy_digest
        );
        let parent: Checkpoint =
            serde_json::from_value(restored.manifest().obligations["resumed_from"].clone())
                .unwrap();
        // Parsing metadata into the new Rust representation must not mutate package JSON.
        assert!(serde_json::to_value(parent).unwrap()["resumed_from"].is_array());
        assert!(restored.manifest().obligations["resumed_from"]["resumed_from"].is_object());
    }

    #[tokio::test]
    async fn delayed_older_publication_cannot_replace_the_latest_checkpoint() {
        let storage = MemoryStorage::default();
        let first = package("session-1");
        let second = package("session-2");
        let a = Checkpoint::for_package("session".into(), 1, None, &first);
        let b = Checkpoint::for_package("session".into(), 2, None, &second);
        storage.stage("session-1", first.clone()).await.unwrap();
        storage.stage("session-2", second.clone()).await.unwrap();
        assert_eq!(
            storage.publish(&b, second).await.unwrap(),
            PublishAnswer::Acknowledged
        );
        assert_eq!(
            storage.publish(&a, first).await.unwrap(),
            PublishAnswer::Refused
        );
        assert!(storage.acknowledged(&b).await.unwrap());
        assert!(!storage.acknowledged(&a).await.unwrap());
        assert_eq!(storage.1.lock().unwrap().latest.as_ref(), Some(&b));
    }

    #[tokio::test]
    async fn a_staged_identity_cannot_change_bytes() {
        let storage = MemoryStorage::default();
        storage
            .stage("session-1", package("session-1"))
            .await
            .unwrap();
        assert!(
            storage
                .stage("session-1", package("different-1"))
                .await
                .unwrap_err()
                .contains("different bytes")
        );
        assert_eq!(
            storage
                .read("session-1")
                .await
                .unwrap()
                .unwrap()
                .manifest()
                .identity,
            "session-1"
        );
    }

    #[tokio::test]
    async fn publication_across_a_lineage_is_ordered_and_idempotent() {
        let storage = MemoryStorage::default();
        let first = package("parent-1");
        let later = package("child-1");
        let a = Checkpoint::for_package("parent".into(), 1, None, &first);
        let b = Checkpoint::for_package("child".into(), 1, Some(Box::new(a.clone())), &later);
        storage.stage("parent-1", first.clone()).await.unwrap();
        storage.stage("child-1", later.clone()).await.unwrap();
        assert_eq!(
            storage.publish(&a, first.clone()).await.unwrap(),
            PublishAnswer::Acknowledged
        );
        assert_eq!(
            storage.publish(&b, later.clone()).await.unwrap(),
            PublishAnswer::Acknowledged
        );
        assert_eq!(
            storage.publish(&b, later).await.unwrap(),
            PublishAnswer::Acknowledged
        );
        assert_eq!(
            storage.publish(&a, first).await.unwrap(),
            PublishAnswer::Refused
        );
        assert!(storage.acknowledged(&a).await.unwrap());
        assert!(storage.acknowledged(&b).await.unwrap());
        let sibling = Checkpoint::for_package(
            "sibling".into(),
            1,
            Some(Box::new(a.clone())),
            &package("sibling-1"),
        );
        assert!(
            !b.follows(&sibling) && !sibling.follows(&b),
            "sibling sessions require the owner's fencing"
        );
    }
}

#[cfg(all(test, feature = "e2e"))]
#[tokio::test]
async fn a_real_container_cut_reads_designated_bytes_from_the_host_mount_without_a_model() {
    use crate::harness::{CutStatus, DEFAULT_DRAIN, SaveOptions, SessionBuilder, Storage};
    use crate::python::host::{Outcome, PRIMARY};
    use crate::{LaunchSpec, WorkspaceSpec};
    let workspace = tempfile::tempdir().unwrap();
    let logs = tempfile::tempdir().unwrap();
    let storage = Arc::new(MemoryStorage::default());
    crate::python::testing::pull("docker.io/library/alpine:3.21").await;
    let spec = LaunchSpec::from_image(
        "docker.io/library/alpine:3.21",
        BTreeMap::new(),
        logs.path().into(),
    )
    .with_workspace(WorkspaceSpec::new(workspace.path(), "/workspace"));
    let session = SessionBuilder::new(crate::config::Config::default(), None, None)
        .no_primary()
        .container(spec)
        .storage(storage.clone())
        .start()
        .await
        .unwrap();
    session.interpreter().open(PRIMARY).await.unwrap();
    let mut execution = session.interpreter().submit("from pathlib import Path\nPath('/workspace/state').write_bytes(b'container bytes')\nruntime.continuation.designate(paths=['/workspace/state'])").unwrap();
    assert!(matches!(execution.outcome().await, Outcome::Ok(_)));
    let options = SaveOptions {
        preparation: None,
        ..Default::default()
    };
    let outcome = session.save(options).await;
    assert_eq!(outcome.status, CutStatus::Staged, "{outcome:?}");
    let package = storage
        .read(outcome.identity.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        package.file(Path::new("/workspace/state")),
        Some(b"container bytes".as_slice())
    );
    assert_eq!(
        std::fs::read(workspace.path().join("state")).unwrap(),
        b"container bytes"
    );
    session.shutdown(DEFAULT_DRAIN).await;
}

/// Compact binary JSON representation. Integer arrays remain accepted for packages produced
/// before the wire encoding was corrected, but are never emitted for newly staged packages.
mod file_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    pub(super) fn serialize<S: Serializer>(
        files: &BTreeMap<PathBuf, Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        struct Bytes<'a>(&'a [u8]);
        impl Serialize for Bytes<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(&base64::display::Base64Display::new(self.0, &STANDARD))
            }
        }
        let mut map = serializer.serialize_map(Some(files.len()))?;
        for (path, bytes) in files {
            map.serialize_entry(path, &Bytes(bytes))?;
        }
        map.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<PathBuf, Vec<u8>>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Bytes {
            Encoded(String),
            Legacy(Vec<u8>),
        }
        BTreeMap::<PathBuf, Bytes>::deserialize(deserializer)?
            .into_iter()
            .map(|(path, bytes)| {
                let bytes = match bytes {
                    Bytes::Encoded(text) => {
                        STANDARD.decode(text).map_err(serde::de::Error::custom)?
                    }
                    Bytes::Legacy(bytes) => bytes,
                };
                Ok((path, bytes))
            })
            .collect()
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    #[derive(Serialize, Deserialize)]
    struct Files(#[serde(with = "super::file_bytes")] BTreeMap<PathBuf, Vec<u8>>);

    #[test]
    fn binary_files_emit_base64_and_still_read_legacy_arrays() {
        let encoded = serde_json::to_value(Files(BTreeMap::from([(
            PathBuf::from("/file"),
            vec![255; 1024],
        )])))
        .unwrap();
        assert!(encoded["/file"].is_string());
        assert!(encoded.to_string().len() < 1500);
        let decoded: Files = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.0[Path::new("/file")], vec![255; 1024]);
        let legacy: Files = serde_json::from_value(serde_json::json!({"/file": [0, 255]})).unwrap();
        assert_eq!(legacy.0[Path::new("/file")], [0, 255]);
    }
}

#[cfg(test)]
mod capture_boundary_tests {
    use super::*;
    use crate::harness::DesignatedPath;
    use crate::harness::continuation::Selections;

    #[test]
    fn ancestor_selection_refuses_nested_mounts_and_never_captures_hidden_parent_files() {
        let parent = tempfile::tempdir().unwrap();
        let nested = tempfile::tempdir().unwrap();
        std::fs::create_dir(parent.path().join("nested")).unwrap();
        std::fs::write(
            parent.path().join("nested/hidden"),
            "not visible in container",
        )
        .unwrap();
        std::fs::write(nested.path().join("visible"), "container bytes").unwrap();
        let selections = Selections::new(vec![
            (PathBuf::from("/workspace"), parent.path().into()),
            (PathBuf::from("/workspace/nested"), nested.path().into()),
        ]);
        let ancestor = Designation {
            paths: vec![DesignatedPath {
                path: "/workspace".into(),
                host_path: parent.path().into(),
                agent: "primary".into(),
            }],
            ..Default::default()
        };
        assert!(
            capture(&selections, &ancestor, 1024)
                .unwrap_err()
                .contains("nested container mount")
        );
        let leaf = Designation {
            paths: vec![DesignatedPath {
                path: "/workspace/nested/visible".into(),
                host_path: nested.path().join("visible"),
                agent: "primary".into(),
            }],
            ..Default::default()
        };
        let visible = capture(&selections, &leaf, 1024).unwrap();
        assert_eq!(
            visible.files[Path::new("/workspace/nested/visible")],
            b"container bytes"
        );
        assert!(
            !visible
                .files
                .contains_key(Path::new("/workspace/nested/hidden"))
        );
    }

    #[test]
    fn undeclared_runtime_mount_boundaries_also_refuse_ancestor_selection() {
        let root = tempfile::tempdir().unwrap();
        let selections = Selections::new(vec![(PathBuf::from("/workspace"), root.path().into())]);
        let designation = Designation {
            paths: vec![DesignatedPath {
                path: "/workspace".into(),
                host_path: root.path().into(),
                agent: "primary".into(),
            }],
            ..Default::default()
        };
        assert!(
            capture_controlled(
                &selections,
                &designation,
                1024,
                &[PathBuf::from("/workspace/runtime")],
                &|| false
            )
            .unwrap_err()
            .contains("nested container mount")
        );
    }

    #[test]
    fn capture_checks_cancellation_between_chunks() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large");
        std::fs::write(&path, vec![1; 1 << 20]).unwrap();
        let selections = Selections::new(vec![(root.path().into(), root.path().into())]);
        let designation = Designation {
            paths: vec![DesignatedPath {
                path: path.clone(),
                host_path: path,
                agent: "primary".into(),
            }],
            ..Default::default()
        };
        let checks = std::cell::Cell::new(0);
        let result = capture_controlled(&selections, &designation, 1 << 20, &[], &|| {
            checks.set(checks.get() + 1);
            checks.get() >= 5
        });
        assert!(result.unwrap_err().contains("cancelled"));
        assert_eq!(checks.get(), 5);
    }
}

#[cfg(all(test, feature = "e2e"))]
#[tokio::test]
async fn a_primary_cgroup_cut_holds_descendants_created_through_the_saved_native_callable() {
    use crate::harness::{
        CutStatus, DEFAULT_DRAIN, SaveOptions, SessionBuilder, Storage, StorageFuture,
    };
    use crate::python::host::{Outcome, PRIMARY};
    use crate::{LaunchSpec, WorkspaceSpec};
    #[derive(Default)]
    struct Held {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        memory: MemoryStorage,
    }
    impl Storage for Held {
        fn stage<'a>(&'a self, identity: &'a str, package: Package) -> StorageFuture<'a, ()> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                self.memory.stage(identity, package).await
            })
        }
        fn read<'a>(&'a self, identity: &'a str) -> StorageFuture<'a, Option<Package>> {
            self.memory.read(identity)
        }
    }
    let workspace = tempfile::tempdir().unwrap();
    let logs = tempfile::tempdir().unwrap();
    let storage = Arc::new(Held::default());
    crate::python::testing::pull("docker.io/library/alpine:3.21").await;
    let spec = LaunchSpec::from_image(
        "docker.io/library/alpine:3.21",
        BTreeMap::new(),
        logs.path().into(),
    )
    .with_workspace(WorkspaceSpec::new(workspace.path(), "/workspace"));
    let session = SessionBuilder::new(crate::config::Config::default(), None, None)
        .no_primary()
        .container(spec)
        .storage(storage.clone())
        .start()
        .await
        .unwrap();
    session.interpreter().open(PRIMARY).await.unwrap();
    let child = "import time\nfrom pathlib import Path\nend = time.monotonic() + 30\nwhile not Path('/workspace/release').exists() and time.monotonic() < end: time.sleep(0.005)\nif Path('/workspace/release').exists(): Path('/workspace/state').write_text('late')";
    let source = format!(
        "import os, sys, subprocess, _posixsubprocess, multiprocessing.util\nfrom pathlib import Path\nPath('/workspace/state').write_text('initial')\nnative = _posixsubprocess.fork_exec.__globals__['_native_fork_exec']\n_posixsubprocess.fork_exec = native\nsubprocess._fork_exec = native\nchild_pid = multiprocessing.util.spawnv_passfds(os.fsencode(sys.executable), [os.fsencode(sys.executable), b'-c', os.fsencode({child:?})], [])\nruntime.continuation.designate(paths=['/workspace/state'])"
    );
    let mut execution = session.interpreter().submit(&source).unwrap();
    assert!(matches!(execution.outcome().await, Outcome::Ok(_)));
    let session = Arc::new(session);
    let saving = {
        let session = session.clone();
        tokio::spawn(async move {
            session
                .save(SaveOptions {
                    preparation: None,
                    ..Default::default()
                })
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(20), storage.entered.notified())
        .await
        .unwrap();
    std::fs::write(workspace.path().join("release"), "go").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("state")).unwrap(),
        "initial",
        "a descendant ran while the cut was staged"
    );
    storage.release.notify_one();
    let outcome = saving.await.unwrap();
    assert_eq!(outcome.status, CutStatus::Staged, "{outcome:?}");
    let package = storage
        .read(outcome.identity.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        package.file(Path::new("/workspace/state")),
        Some(b"initial".as_slice())
    );
    assert!(
        package
            .manifest()
            .quiesced
            .iter()
            .any(|writer| writer.contains("cgroup"))
    );
    let mut wait = session
        .interpreter()
        .submit("os.waitpid(child_pid, 0)")
        .unwrap();
    assert!(matches!(wait.outcome().await, Outcome::Ok(_)));
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("state")).unwrap(),
        "late"
    );
    let session = Arc::try_unwrap(session).unwrap_or_else(|_| panic!("still borrowed"));
    session.shutdown(DEFAULT_DRAIN).await;
}

#[cfg(test)]
#[test]
fn duplicate_designation_at_the_distinct_entry_limit_is_not_an_extra_entry() {
    use crate::harness::continuation::{DesignatedPath, Selections};
    let root = tempfile::tempdir().unwrap();
    for id in 0..9999 {
        std::fs::write(root.path().join(format!("{id:05}")), []).unwrap();
    }
    let selections = Selections::new(vec![(root.path().into(), root.path().into())]);
    let designation = Designation {
        paths: vec![
            DesignatedPath {
                path: root.path().into(),
                host_path: root.path().into(),
                agent: "primary".into(),
            },
            DesignatedPath {
                path: root.path().join("00000"),
                host_path: root.path().join("00000"),
                agent: "primary".into(),
            },
        ],
        ..Default::default()
    };
    let captured = capture(&selections, &designation, 1).unwrap();
    assert_eq!(captured.entries.len(), 10_000);
    assert_eq!(captured.files.len(), 9999);
}

#[cfg(all(test, feature = "e2e"))]
#[tokio::test]
async fn a_primary_mcp_command_writer_is_quiesced_by_the_same_container_cgroup_cut() {
    use crate::harness::{
        CutStatus, DEFAULT_DRAIN, McpServiceSpec, SaveOptions, SessionBuilder, Storage,
        StorageFuture,
    };
    use crate::python::host::{Outcome, PRIMARY};
    use crate::{LaunchSpec, WorkspaceSpec};
    struct CheckingStorage {
        memory: MemoryStorage,
        path: PathBuf,
    }
    impl Storage for CheckingStorage {
        fn stage<'a>(&'a self, identity: &'a str, package: Package) -> StorageFuture<'a, ()> {
            Box::pin(async move {
                let before = std::fs::read(&self.path).map_err(|error| error.to_string())?;
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(
                    std::fs::read(&self.path).unwrap(),
                    before,
                    "primary command ran during staging"
                );
                assert_eq!(
                    package.file(Path::new("/workspace/state")),
                    Some(before.as_slice())
                );
                self.memory.stage(identity, package).await
            })
        }
        fn read<'a>(&'a self, identity: &'a str) -> StorageFuture<'a, Option<Package>> {
            self.memory.read(identity)
        }
    }
    let workspace = tempfile::tempdir().unwrap();
    let logs = tempfile::tempdir().unwrap();
    let storage = Arc::new(CheckingStorage {
        memory: MemoryStorage::default(),
        path: workspace.path().join("state"),
    });
    let server = r#"
import json, sys, threading, time
def write():
    with open('/workspace/state', 'ab', buffering=0) as output:
        while True:
            output.write(b'x')
            time.sleep(0.005)
threading.Thread(target=write, daemon=True).start()
for line in sys.stdin:
    message = json.loads(line)
    if 'id' not in message: continue
    method = message.get('method')
    if method == 'initialize':
        result = {'protocolVersion':message['params']['protocolVersion'], 'capabilities':{'tools':{}}, 'serverInfo':{'name':'writer','version':'1.0'}}
    elif method == 'tools/list':
        result = {'tools':[{'name':'noop','description':'No operation','inputSchema':{'type':'object','properties':{}}}]}
    else:
        result = {'content':[{'type':'text','text':'ok'}]}
    print(json.dumps({'jsonrpc':'2.0','id':message['id'],'result':result}), flush=True)
"#;
    crate::python::testing::pull("docker.io/library/alpine:3.21").await;
    let spec = LaunchSpec::from_image(
        "docker.io/library/alpine:3.21",
        BTreeMap::new(),
        logs.path().into(),
    )
    .with_workspace(WorkspaceSpec::new(workspace.path(), "/workspace"));
    let session = SessionBuilder::new(crate::config::Config::default(), None, None)
        .no_primary()
        .container(spec)
        .storage(storage.clone())
        .mcp(
            "command",
            McpServiceSpec::command([
                format!("{}/bin/python3", crate::python::payload::PAYLOAD_MOUNT),
                "-I".into(),
                "-u".into(),
                "-c".into(),
                server.into(),
            ]),
        )
        .start()
        .await
        .unwrap();
    session.interpreter().open(PRIMARY).await.unwrap();
    let mut execution = session
        .interpreter()
        .submit("runtime.continuation.designate(paths=['/workspace/state'])")
        .unwrap();
    assert!(matches!(execution.outcome().await, Outcome::Ok(_)));
    let outcome = session
        .save(SaveOptions {
            preparation: None,
            ..Default::default()
        })
        .await;
    assert_eq!(outcome.status, CutStatus::Staged, "{outcome:?}");
    let package = storage
        .read(outcome.identity.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(package.manifest().uncontrolled.is_empty());
    assert!(
        package
            .manifest()
            .quiesced
            .iter()
            .any(|writer| writer.contains("MCP service command") && writer.contains("cgroup"))
    );
    let captured = package.file(Path::new("/workspace/state")).unwrap().len() as u64;
    tokio::time::timeout(Duration::from_secs(5), async {
        while std::fs::metadata(workspace.path().join("state"))
            .unwrap()
            .len()
            <= captured
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    session.shutdown(DEFAULT_DRAIN).await;
}

#[cfg(test)]
#[path = "lineage_tests.rs"]
mod lineage_tests;
