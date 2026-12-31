//! Owner-supplied, mount-local snapshots. Coverage is an explicit promise, not a stopped writer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::{CapturedFile, Designation, StorageFuture};

/// A writer whose filesystem effects an owner-provided snapshot covers.
/// Coverage never settles a call, request, or external side effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SnapshotWriter {
    /// The primary interpreter, its tasks, native threads and descendants.
    Primary,
    /// The hosted bindings process and its descendants.
    Bindings,
    /// An owner-supplied Rust service, by registered name.
    Service(String),
    /// An MCP service, by registered name (not a whole shared placement).
    McpService(String),
    /// A live object, by registered name, including its owner's background work.
    LiveObject(String),
    /// An external writer known to the owner, recorded for audit.
    External(String),
}

/// The owner's promise for one mount, applied only after its adapter succeeds.
///
/// Each invocation must return one coherent, complete snapshot of the requested trees,
/// taken during that invocation and including writes completed before it began. The promise
/// holds while the listed writers continue running; it is not merely crash consistency or
/// two equal reads. It is mount-local, not an atomic transaction across multiple mounts.
/// OutRig checks the returned paths and bounds, but cannot prove this owner assertion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SnapshotGuarantee {
    /// Human-readable mechanism and scope, retained in the manifest.
    pub description: String,
    /// Exact writer identities covered on this mount. No wildcard or name-prefix matching.
    pub writers: Vec<SnapshotWriter>,
}

impl SnapshotGuarantee {
    /// Declare a coherent snapshot guarantee. An empty description is refused at startup.
    pub fn new(description: impl Into<String>, writers: Vec<SnapshotWriter>) -> Self {
        Self {
            description: description.into(),
            writers,
        }
    }
}

/// One invocation, after execution admission has paused and known calls have drained.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MountCaptureRequest {
    /// Exact normalized container mount destination, never an ancestor fallback.
    pub mount: PathBuf,
    /// Host source pinned for this session.
    pub host: PathBuf,
    /// Explicit selections on this mount, as absolute container paths.
    pub paths: Vec<PathBuf>,
    /// Remaining package byte budget. Entry and depth limits also apply.
    pub max_bytes: u64,
    /// End of the save/sleep operation. Dropping the future abandons the capture.
    pub deadline: Instant,
}

/// Owned snapshot data. There are no staging paths, symlinks, or special files to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnapshotEntry {
    /// A regular file's complete bytes.
    File(Vec<u8>),
    /// A directory, including an empty one. Return all descendants of a selected directory.
    Directory,
}

/// An owner-trusted capture implementation registered for one declared directory mount.
///
/// Return every selected root and its complete tree, keyed by normalized absolute container
/// path. No undesignated entries may be returned. The engine computes digests and host mappings
/// itself. Errors, missing selections, invalid output, cancellation and timeouts fail closed:
/// there is no fallback to reading live bytes, even with `allow_degraded`.
///
/// The future must be cancellation-safe and must not block the executor. It must not depend on
/// agent execution or a service held by the cut. Detached work must not mutate returned bytes;
/// the adapter is responsible for releasing its own snapshot resources on every exit.
/// Resume requires a new registration; a saved guarantee never grants coverage to a new cut.
pub trait MountCapture: Send + Sync {
    /// Capture once for this mount in this cut, under the registered guarantee.
    fn capture(
        &self,
        request: MountCaptureRequest,
    ) -> StorageFuture<'_, BTreeMap<PathBuf, SnapshotEntry>>;
}

/// An adapter guarantee actually used for a successfully captured mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MountCaptureRecord {
    /// Container mount destination.
    pub mount: PathBuf,
    /// Owner assertion, not evidence that any writer was quiesced.
    pub guarantee: SnapshotGuarantee,
}

#[derive(Clone)]
pub(crate) struct Registration {
    pub(crate) mount: PathBuf,
    pub(crate) guarantee: SnapshotGuarantee,
    pub(crate) adapter: Arc<dyn MountCapture>,
}

#[derive(Default)]
pub(crate) struct CapturePlan {
    pub(crate) direct: Designation,
    pub(crate) adapted: Vec<(Registration, MountCaptureRequest)>,
}

impl CapturePlan {
    pub(crate) fn new(
        selections: &super::continuation::Selections,
        designation: &Designation,
        registrations: &[Registration],
        max_bytes: u64,
        deadline: Instant,
    ) -> Result<Self, String> {
        let mut plan = Self {
            direct: designation.clone(),
            adapted: Vec::new(),
        };
        plan.direct.paths.clear();
        for selected in &designation.paths {
            let (mount, host) = selections.selected_mount(selected)?;
            if let Some(registration) = registrations.iter().find(|r| r.mount == mount) {
                if let Some((_, request)) = plan.adapted.iter_mut().find(|(r, _)| r.mount == mount)
                {
                    request.paths.push(selected.path.clone());
                } else {
                    plan.adapted.push((
                        registration.clone(),
                        MountCaptureRequest {
                            mount,
                            host,
                            paths: vec![selected.path.clone()],
                            max_bytes,
                            deadline,
                        },
                    ));
                }
            } else {
                plan.direct.paths.push(selected.clone());
            }
        }
        Ok(plan)
    }

    /// Reachability is conservative: a writer may touch every selected mount, even through
    /// another host name. One uncovered mount is enough to require the ordinary writer hold.
    pub(crate) fn covers(&self, writer: &SnapshotWriter) -> bool {
        self.direct.paths.is_empty()
            && !self.adapted.is_empty()
            && self
                .adapted
                .iter()
                .all(|(r, _)| r.guarantee.writers.contains(writer))
    }
}

pub(crate) fn validate_registrations(
    registrations: &[Registration],
    mounts: &[(PathBuf, PathBuf)],
) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    for r in registrations {
        if !r.mount.is_absolute()
            || crate::config::fold_container_path(&r.mount).as_os_str() != r.mount.as_os_str()
        {
            return Err(
                "capture adapter mount must be a normalized absolute container path".into(),
            );
        }
        if !mounts.iter().any(|(mount, _)| mount == &r.mount) {
            return Err(format!(
                "capture adapter mount {} is not a declared mount",
                r.mount.display()
            ));
        }
        if !seen.insert(&r.mount) {
            return Err(format!(
                "duplicate capture adapter for {}",
                r.mount.display()
            ));
        }
        if r.guarantee.description.trim().is_empty() {
            return Err(format!(
                "capture adapter for {} has no snapshot guarantee",
                r.mount.display()
            ));
        }
    }
    Ok(())
}

/// Validate the adapter's logical tree without reading the live filesystem. In particular,
/// never infer a missing directory or silently filter extra files out of an adapter's answer.
pub(crate) fn validate_snapshot(
    request: &MountCaptureRequest,
    snapshot: BTreeMap<PathBuf, SnapshotEntry>,
    stopped: &dyn Fn() -> bool,
) -> Result<super::cut::Capture, String> {
    let check = || {
        if stopped() || Instant::now() >= request.deadline {
            Err("capture cancelled or deadline expired".to_string())
        } else {
            Ok(())
        }
    };
    check()?;
    if snapshot.len() > 10_000 {
        return Err("adapter snapshot exceeds capture entry bound".into());
    }
    let mut roots = BTreeSet::new();
    for selected in &request.paths {
        check()?;
        roots.insert(selected.as_path());
        if !snapshot.contains_key(selected) {
            return Err(format!(
                "adapter omitted selected path {}",
                selected.display()
            ));
        }
    }
    for path in snapshot.keys() {
        check()?;
        if !path.is_absolute()
            || path.to_str().is_none()
            || path.as_os_str().as_encoded_bytes().contains(&0)
            || crate::config::fold_container_path(path).as_os_str() != path.as_os_str()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "adapter returned non-normalized path {}",
                path.display()
            ));
        }
        // Restores bound absolute path depth, not merely depth below a selected root.
        if path
            .components()
            .filter(|part| matches!(part, std::path::Component::Normal(_)))
            .count()
            > 128
        {
            return Err("adapter snapshot exceeds restore depth bound".into());
        }
        // Lookups are bounded by path depth, not by how many roots were selected.
        // Use the outermost selected ancestor so overlapping selections cannot hide a
        // missing intermediate directory or a file used as an ancestor.
        let selected = path
            .ancestors()
            .filter(|ancestor| roots.contains(ancestor))
            .last()
            .ok_or_else(|| format!("adapter returned undesignated path {}", path.display()))?;
        let mut ancestor = path.as_path();
        while ancestor != selected {
            check()?;
            ancestor = ancestor.parent().ok_or("adapter path has no parent")?;
            if snapshot.get(ancestor) != Some(&SnapshotEntry::Directory) {
                return Err(format!(
                    "adapter omitted directory {} or used a file as a parent",
                    ancestor.display()
                ));
            }
        }
    }
    // Directory digests use exactly the direct reader's sorted-name encoding.
    let mut children: BTreeMap<&Path, Vec<&std::ffi::OsStr>> = BTreeMap::new();
    for path in snapshot.keys() {
        check()?;
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            children.entry(parent).or_default().push(name);
        }
    }
    let mut capture = super::cut::Capture::default();
    let mut remaining = request.max_bytes;
    for (path, entry) in &snapshot {
        check()?;
        let (digest, size, directory) = match entry {
            SnapshotEntry::File(bytes) => {
                let size = bytes.len() as u64;
                remaining = remaining
                    .checked_sub(size)
                    .ok_or("adapter snapshot exceeds capture byte budget")?;
                let mut digest = blake3::Hasher::new();
                for chunk in bytes.chunks(64 * 1024) {
                    check()?;
                    digest.update(chunk);
                }
                (digest.finalize().to_hex().to_string(), size, false)
            }
            SnapshotEntry::Directory => {
                let mut digest = blake3::Hasher::new();
                if let Some(names) = children.get_mut(path.as_path()) {
                    names.sort();
                    for name in names {
                        check()?;
                        digest.update(&(name.as_encoded_bytes().len() as u64).to_le_bytes());
                        digest.update(name.as_encoded_bytes());
                    }
                }
                (digest.finalize().to_hex().to_string(), 0, true)
            }
        };
        let relative = path
            .strip_prefix(&request.mount)
            .map_err(|e| e.to_string())?;
        capture.entries.push(CapturedFile {
            path: path.clone(),
            host_path: request.host.join(relative),
            digest,
            size,
            directory,
        });
    }
    for (path, entry) in snapshot {
        check()?;
        if let SnapshotEntry::File(bytes) = entry {
            capture.files.insert(path, bytes);
        }
    }
    check()?;
    Ok(capture)
}

#[cfg(test)]
#[path = "mount_capture_tests.rs"]
mod tests;
