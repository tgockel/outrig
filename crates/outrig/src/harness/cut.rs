//! A reversible cut and immutable selected bytes, independent of publication.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Read;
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

/// Owner-provided persistence. Staging must not be confused with publication.
pub trait Storage: Send + Sync {
    /// Keep this immutable package under its identity, without publishing it.
    fn stage<'a>(&'a self, identity: &'a str, package: Package) -> StorageFuture<'a, ()>;
    /// Read an already staged package by identity.
    fn read<'a>(&'a self, identity: &'a str) -> StorageFuture<'a, Option<Package>>;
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
    pub(crate) async fn cancelled(&self) {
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

/// Options for a save. Every phase shares one deadline.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SaveOptions {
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

/// What preparation had visibly done when cancelled. Work already running can finish later.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct PreparationEffects {
    /// Bounded newly committed turns since the save began; no pre-save boundary turn is copied.
    pub turns: BTreeMap<String, Vec<super::history::Turn>>,
    /// Omitted new turns per agent; `None` when a busy store prevented counting them.
    pub turns_omitted: BTreeMap<String, Option<u64>>,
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
    /// Known writers whose quiescence was not proven.
    pub uncontrolled: Vec<String>,
    /// Application and named facilities/services/channels the owner must supply on restore.
    pub obligations: Value,
    /// Reserved for open-work dispositions.
    pub dispositions: Vec<Value>,
    /// Reserved for external-operation uncertainty.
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
);
#[cfg(test)]
impl crate::harness::Storage for MemoryStorage {
    fn stage<'a>(
        &'a self,
        identity: &'a str,
        package: crate::harness::Package,
    ) -> crate::harness::StorageFuture<'a, ()> {
        Box::pin(async move {
            self.0.lock().unwrap().insert(identity.into(), package);
            Ok(())
        })
    }
    fn read<'a>(
        &'a self,
        identity: &'a str,
    ) -> crate::harness::StorageFuture<'a, Option<crate::harness::Package>> {
        Box::pin(async move { Ok(self.0.lock().unwrap().get(identity).cloned()) })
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
