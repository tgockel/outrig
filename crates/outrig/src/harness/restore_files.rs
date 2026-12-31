//! Host-side restoration. Saved host paths are provenance, never authority.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::{Package, cut::open_beneath};
use nix::libc;

#[derive(Debug, Default)]
pub(crate) struct RestoredFiles {
    pub restored: Vec<String>,
    pub kept: Vec<String>,
    pub omitted: Vec<String>,
    /// Actual file replacements/creations and directories created, excluding unchanged paths.
    pub written: Vec<String>,
}

const MAX_ENTRIES: usize = 10_000;
const MAX_BYTES: u64 = 256 << 20;
const MAX_DEPTH: usize = 128;

// Path::components normalizes dots and repeated slashes. Refuse those spellings too, so two
// different serialized keys cannot acquire the same authority after normalization.
fn valid_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    path.is_absolute()
        && !bytes.contains(&0)
        && (bytes == b"/"
            || bytes[1..]
                .split(|b| *b == b'/')
                .all(|part| !part.is_empty() && part != b"." && part != b".."))
}

/// Validate the complete file set before opening any destination for writing.
pub(crate) fn validate_files(package: &Package) -> Result<(), String> {
    if package.manifest().files.len() > MAX_ENTRIES {
        return Err(format!(
            "captured set exceeds restore entry bound ({MAX_ENTRIES})"
        ));
    }
    // Check declared bounds before hashing any bytes. Payload sizes are independently checked
    // below, so a forged small size cannot evade the byte budget.
    let mut declared_bytes = 0_u64;
    for entry in &package.manifest().files {
        if entry
            .path
            .components()
            .filter(|part| matches!(part, Component::Normal(_)))
            .count()
            > MAX_DEPTH
        {
            return Err(format!(
                "captured path exceeds restore depth bound ({MAX_DEPTH}): {}",
                entry.path.display()
            ));
        }
        declared_bytes = declared_bytes
            .checked_add(entry.size)
            .filter(|total| *total <= MAX_BYTES)
            .ok_or_else(|| {
                format!(
                    "captured set exceeds restore byte bound ({MAX_BYTES}): {}",
                    entry.path.display()
                )
            })?;
    }
    let mut entries = BTreeMap::new();
    for entry in &package.manifest().files {
        if !valid_path(&entry.path) {
            return Err(format!("invalid captured path: {}", entry.path.display()));
        }
        if entries.insert(&entry.path, entry).is_some() {
            return Err(format!("duplicate captured path: {}", entry.path.display()));
        }
        if entry.directory {
            if entry.size != 0 || package.file(&entry.path).is_some() {
                return Err(format!(
                    "invalid directory payload: {}",
                    entry.path.display()
                ));
            }
        } else {
            let bytes = package
                .file(&entry.path)
                .ok_or_else(|| format!("missing file bytes: {}", entry.path.display()))?;
            if entry.size != bytes.len() as u64
                || entry.digest != blake3::hash(bytes).to_hex().as_str()
            {
                return Err(format!(
                    "file size/digest mismatch: {}",
                    entry.path.display()
                ));
            }
        }
    }
    for path in package.file_paths() {
        if !valid_path(path) || !entries.contains_key(path) {
            return Err(format!(
                "unmanifested or invalid file payload: {}",
                path.display()
            ));
        }
    }
    let mut children: BTreeMap<&Path, BTreeSet<&std::ffi::OsStr>> = BTreeMap::new();
    for path in entries.keys() {
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            children.entry(parent).or_default().insert(name);
        }
        if path
            .parent()
            .is_some_and(|parent| !entries.contains_key(&parent.to_path_buf()))
            && path
                .ancestors()
                .skip(2)
                .any(|ancestor| entries.contains_key(&ancestor.to_path_buf()))
        {
            return Err(format!(
                "missing captured intermediate directory for {}",
                path.display()
            ));
        }
        for ancestor in path.ancestors().skip(1) {
            if entries
                .get(&ancestor.to_path_buf())
                .is_some_and(|e| !e.directory)
            {
                return Err(format!(
                    "captured file is an ancestor of {}",
                    path.display()
                ));
            }
        }
    }
    for entry in entries.values().filter(|entry| entry.directory) {
        let mut hash = blake3::Hasher::new();
        for name in children.get(entry.path.as_path()).into_iter().flatten() {
            hash.update(&(name.as_bytes().len() as u64).to_le_bytes());
            hash.update(name.as_bytes());
        }
        if entry.digest != hash.finalize().to_hex().as_str() {
            return Err(format!(
                "directory digest mismatch: {}",
                entry.path.display()
            ));
        }
    }
    Ok(())
}

/// Map exclusively through the current owner's mounts, longest container prefix first.
/// Errors name all paths already changed; restoration deliberately does not roll them back.
pub(crate) fn restore(
    package: &Package,
    mounts: &[(PathBuf, PathBuf)],
    overwrite: bool,
) -> Result<RestoredFiles, String> {
    validate_files(package)?;
    let mut result = RestoredFiles::default();
    let mut written = Vec::new();
    let operation = (|| {
        let mut destinations = BTreeMap::new();
        let mut planned = Vec::new();
        let mut roots: BTreeMap<PathBuf, Arc<File>> = BTreeMap::new();
        for entry in &package.manifest().files {
            let selected = mounts
                .iter()
                .filter(|(container, _)| entry.path.starts_with(container))
                .max_by_key(|(container, _)| container.components().count());
            let Some((container, host)) = selected else {
                result.omitted.push(format!(
                    "{} (not under a current owner mount)",
                    entry.path.display()
                ));
                continue;
            };
            if !valid_path(container) {
                return Err(format!("invalid current mount: {}", container.display()));
            }
            let relative = entry.path.strip_prefix(container).expect("prefix selected");
            // Canonicalizing owner-supplied roots also detects duplicate destinations through
            // aliases. No captured host_path is inspected or opened.
            let root_path = host
                .canonicalize()
                .map_err(|e| format!("mount {}: {e}", host.display()))?;
            let destination = root_path.join(relative);
            if destinations
                .insert(destination.clone(), entry.directory)
                .is_some()
            {
                return Err(format!(
                    "duplicate restore destination: {}",
                    destination.display()
                ));
            }
            let (root_path, relative) = if root_path.is_file() && relative.as_os_str().is_empty() {
                (
                    root_path.parent().expect("file has parent").to_owned(),
                    PathBuf::from(root_path.file_name().expect("file has name")),
                )
            } else {
                (root_path, relative.to_owned())
            };
            let root = match roots.entry(root_path) {
                std::collections::btree_map::Entry::Occupied(root) => Arc::clone(root.get()),
                std::collections::btree_map::Entry::Vacant(root) => {
                    let directory = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(root.key())
                        .map_err(|e| format!("mount {}: {e}", host.display()))?;
                    Arc::clone(root.insert(Arc::new(directory)))
                }
            };
            planned.push((entry, root, relative));
        }
        for destination in destinations.keys() {
            for ancestor in destination.ancestors().skip(1) {
                if destinations.get(ancestor) == Some(&false) {
                    return Err(format!(
                        "restore destination has a file ancestor: {}",
                        destination.display()
                    ));
                }
            }
        }
        // Validate the entire plan before any mkdir/write. Parents sort before children.
        planned.sort_by(|a, b| a.0.path.cmp(&b.0.path));
        for (entry, root, relative) in planned {
            let path = entry.path.display().to_string();
            let outcome = (|| {
                if entry.directory {
                    directories(&root, &relative, &entry.path, &mut written)?;
                    result.restored.push(path.clone());
                    return Ok(());
                }
                // A single-file mount may now be a directory. Its pinned root must never
                // be removed or replaced, but the default policy can preserve it faithfully.
                if relative.as_os_str().is_empty() {
                    if overwrite {
                        return Err("cannot overwrite a mount root directory with a file".into());
                    }
                    result.kept.push(path.clone());
                    return Ok(());
                }
                let parent = directories(
                    &root,
                    relative.parent().unwrap_or(Path::new("")),
                    entry.path.parent().unwrap_or(Path::new("/")),
                    &mut written,
                )?;
                let name = relative
                    .file_name()
                    .ok_or_else(|| "file cannot replace mount root directory".to_string())?;
                let bytes = package.file(&entry.path).expect("validated payload");
                let existing = inspect(&parent, Path::new(name), bytes)?;
                match existing {
                    Existing::Same => result.restored.push(path.clone()),
                    Existing::Different | Existing::Directory if !overwrite => {
                        result.kept.push(path.clone());
                    }
                    Existing::Directory => {
                        return Err("cannot overwrite a current directory with a saved file; refusing to remove directory contents".into());
                    }
                    _ => {
                        publish(&parent, name, bytes, overwrite)?;
                        written.push(path.clone());
                        result.restored.push(path.clone());
                    }
                }
                Ok::<_, String>(())
            })();
            outcome.map_err(|error| format!("{}: {error}", entry.path.display()))?;
        }
        Ok::<_, String>(())
    })();
    operation.map_err(|error| {
        format!(
            "{error}; paths already written (no rollback): {}",
            if written.is_empty() {
                "none".into()
            } else {
                written.join(", ")
            }
        )
    })?;
    result.written = written;
    Ok(result)
}

fn c_name(path: &std::ffi::OsStr) -> Result<CString, String> {
    CString::new(path.as_bytes()).map_err(|e| e.to_string())
}

fn directories(
    root: &File,
    relative: &Path,
    container: &Path,
    written: &mut Vec<String>,
) -> Result<File, String> {
    let mut current = root.try_clone().map_err(|e| e.to_string())?;
    let mut traversed = PathBuf::new();
    let count = relative.components().count();
    for (index, component) in relative.components().enumerate() {
        let Component::Normal(name) = component else {
            return Err("invalid relative destination".into());
        };
        traversed.push(name);
        let cname = c_name(name)?;
        // SAFETY: a single validated component, resolved against our pinned directory.
        let status = unsafe { libc::mkdirat(current.as_raw_fd(), cname.as_ptr(), 0o700) };
        if status == 0 {
            let mut display = container.to_owned();
            for _ in index + 1..count {
                display.pop();
            }
            written.push(format!("{}/ (directory created)", display.display()));
        } else {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EEXIST) {
                return Err(error.to_string());
            }
        }
        // Resolve from the mount root, not a potentially moved ancestor. Refuse symlinks,
        // filesystem crossings, and unsupported kernels rather than weakening containment.
        current = open_beneath(root, &traversed)?;
        if !current.metadata().map_err(|e| e.to_string())?.is_dir() {
            return Err(format!("{} is not a directory", traversed.display()));
        }
    }
    Ok(current)
}

enum Existing {
    Missing,
    Same,
    Different,
    Directory,
}

fn inspect(parent: &File, name: &Path, bytes: &[u8]) -> Result<Existing, String> {
    let cname = c_name(name.as_os_str())?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid output storage and a pinned parent; never follow the final symlink.
    let status = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            cname.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status < 0 {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(Existing::Missing)
        } else {
            Err(error.to_string())
        };
    }
    // SAFETY: successful fstatat initialized the structure.
    match unsafe { stat.assume_init() }.st_mode & libc::S_IFMT {
        libc::S_IFDIR => return Ok(Existing::Directory),
        libc::S_IFREG => {}
        _ => return Err("destination is not a regular file (symlinks are refused)".into()),
    }
    let mut current = open_beneath(parent, name)?;
    let metadata = current.metadata().map_err(|e| e.to_string())?;
    if metadata.is_dir() {
        return Ok(Existing::Directory);
    }
    if !metadata.is_file() {
        return Err("destination changed to a non-regular file".into());
    }
    if metadata.len() != bytes.len() as u64 {
        return Ok(Existing::Different);
    }
    let mut offset = 0;
    let mut buffer = [0; 64 << 10];
    loop {
        let count = current.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 {
            return Ok(if offset == bytes.len() {
                Existing::Same
            } else {
                Existing::Different
            });
        }
        if bytes.get(offset..offset + count) != Some(&buffer[..count]) {
            return Ok(Existing::Different);
        }
        offset += count;
    }
}

fn publish(
    parent: &File,
    name: &std::ffi::OsStr,
    bytes: &[u8],
    overwrite: bool,
) -> Result<(), String> {
    let target = c_name(name)?;
    let temporary =
        CString::new(format!(".outrig-restore-{:032x}", rand::random::<u128>())).expect("ASCII");
    // Never truncate an existing inode: it may be hardlinked outside the workspace.
    // SAFETY: valid strings and descriptor. O_EXCL refuses any existing temporary entry.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            temporary.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: openat returned a fresh owned descriptor.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = (|| {
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        // SAFETY: both single-component names are relative to the pinned parent. Rename
        // replaces an entry, never follows its symlink or writes through its hardlink.
        let status = unsafe {
            libc::renameat2(
                parent.as_raw_fd(),
                temporary.as_ptr(),
                parent.as_raw_fd(),
                target.as_ptr(),
                if overwrite { 0 } else { libc::RENAME_NOREPLACE },
            )
        };
        if status < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    })();
    // SAFETY: only our exclusive temporary name is removed; after rename it is absent.
    unsafe {
        libc::unlinkat(parent.as_raw_fd(), temporary.as_ptr(), 0);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::{CapturedFile, DesignatedPath, Designation, Manifest};
    use super::*;

    fn package(paths: &[(&str, &[u8])]) -> Package {
        let entries = paths
            .iter()
            .map(|(path, bytes)| CapturedFile {
                path: path.into(),
                host_path: "/never/use/captured/authority".into(),
                digest: blake3::hash(bytes).to_hex().to_string(),
                size: bytes.len() as u64,
                directory: false,
            })
            .collect();
        Package::new(
            Manifest {
                version: 1,
                identity: "test".into(),
                sequence: 0,
                designation: Designation::default(),
                files: entries,
                unsupported: vec![],
                quiesced: vec![],
                mount_captures: Vec::new(),
                uncontrolled: vec![],
                obligations: serde_json::json!({}),
                dispositions: vec![],
                uncertainty: vec![],
            },
            BTreeMap::new(),
            paths
                .iter()
                .map(|(path, bytes)| (PathBuf::from(path), bytes.to_vec()))
                .collect(),
        )
    }

    fn changed(package: &Package, edit: impl FnOnce(&mut serde_json::Value)) -> Package {
        let mut wire = serde_json::to_value(package).unwrap();
        edit(&mut wire);
        serde_json::from_value(wire).unwrap()
    }

    fn mounts(root: &Path) -> Vec<(PathBuf, PathBuf)> {
        vec![("/workspace".into(), root.into())]
    }

    #[test]
    fn captured_directory_roundtrip_ignores_old_host_paths_and_preserves_conflicts() {
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir(source.path().join("nested")).unwrap();
        std::fs::create_dir(source.path().join("empty")).unwrap();
        std::fs::write(source.path().join("nested/index.json"), b"saved").unwrap();
        let selection = super::super::continuation::Selections::new(mounts(source.path()));
        let designation = Designation {
            paths: vec![DesignatedPath {
                path: "/workspace".into(),
                host_path: source.path().into(),
                agent: "primary".into(),
            }],
            ..Default::default()
        };
        let captured = super::super::cut::capture(&selection, &designation, 1024).unwrap();
        let mut manifest = package(&[]).manifest().clone();
        manifest.designation = designation;
        manifest.files = captured.entries;
        let saved = Package::new(manifest, BTreeMap::new(), captured.files);
        let target = tempfile::tempdir().unwrap();
        let result = restore(&saved, &mounts(target.path()), false).unwrap();
        assert!(
            result
                .restored
                .contains(&"/workspace/nested/index.json".into())
        );
        assert!(target.path().join("empty").is_dir());
        assert_eq!(
            std::fs::read(target.path().join("nested/index.json")).unwrap(),
            b"saved"
        );
        std::fs::write(target.path().join("nested/index.json"), b"newer").unwrap();
        let result = restore(&saved, &mounts(target.path()), false).unwrap();
        assert_eq!(result.kept, ["/workspace/nested/index.json"]);
        assert_eq!(
            std::fs::read(target.path().join("nested/index.json")).unwrap(),
            b"newer"
        );
        restore(&saved, &mounts(target.path()), true).unwrap();
        assert_eq!(
            std::fs::read(target.path().join("nested/index.json")).unwrap(),
            b"saved"
        );
        assert_eq!(
            std::fs::read(source.path().join("nested/index.json")).unwrap(),
            b"saved"
        );
    }

    #[test]
    fn malformed_packages_are_rejected_before_any_write() {
        let saved = package(&[("/workspace/a", b"a"), ("/workspace/z", b"z")]);
        let malformed = [
            changed(&saved, |v| {
                v["manifest"]["files"][1]["digest"] = "bad".into()
            }),
            changed(&saved, |v| v["manifest"]["files"][1]["size"] = 123.into()),
            changed(&saved, |v| {
                v["files"].as_object_mut().unwrap().remove("/workspace/z");
            }),
            changed(&saved, |v| {
                v["files"]["/extra"] = serde_json::json!([1]);
            }),
            changed(&saved, |v| {
                let duplicate = v["manifest"]["files"][0].clone();
                v["manifest"]["files"]
                    .as_array_mut()
                    .unwrap()
                    .push(duplicate);
            }),
            package(&[("/workspace/a", b"a"), ("/workspace/a/child", b"b")]),
            package(&[("/workspace/a", b"a"), ("/workspace/../outside", b"b")]),
            package(&[("/workspace/a", b"a"), ("relative", b"b")]),
            package(&[("/workspace/a", b"a"), ("/workspace/./b", b"b")]),
            package(&[("/workspace/a", b"a"), ("/workspace//b", b"b")]),
        ];
        for malicious in malformed {
            let root = tempfile::tempdir().unwrap();
            assert!(restore(&malicious, &mounts(root.path()), true).is_err());
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn symlinks_and_nonregular_destinations_are_never_followed() {
        for overwrite in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("file"), b"outside").unwrap();
            std::os::unix::fs::symlink(outside.path(), root.path().join("dir")).unwrap();
            std::os::unix::fs::symlink(outside.path().join("file"), root.path().join("link"))
                .unwrap();
            for name in ["/workspace/dir/file", "/workspace/link"] {
                assert!(
                    restore(
                        &package(&[(name, b"saved")]),
                        &mounts(root.path()),
                        overwrite
                    )
                    .is_err()
                );
            }
            assert_eq!(
                std::fs::read(outside.path().join("file")).unwrap(),
                b"outside"
            );
        }
    }

    #[test]
    fn overwriting_a_hardlink_replaces_only_the_destination_entry() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(outside.path(), b"newer").unwrap();
        std::fs::hard_link(outside.path(), root.path().join("file")).unwrap();
        let saved = package(&[("/workspace/file", b"saved")]);
        assert_eq!(
            restore(&saved, &mounts(root.path()), false).unwrap().kept,
            ["/workspace/file"]
        );
        restore(&saved, &mounts(root.path()), true).unwrap();
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"saved");
        assert_eq!(std::fs::read(outside.path()).unwrap(), b"newer");
    }

    #[test]
    fn unmapped_paths_are_omitted_and_nested_current_mount_wins() {
        let root = tempfile::tempdir().unwrap();
        let nested = tempfile::tempdir().unwrap();
        let mut current = mounts(root.path());
        current.push(("/workspace/nested".into(), nested.path().into()));
        let saved = package(&[
            ("/workspace/nested/file", b"saved"),
            ("/unmounted/file", b"omit"),
        ]);
        let result = restore(&saved, &current, false).unwrap();
        assert_eq!(result.omitted.len(), 1);
        assert_eq!(std::fs::read(nested.path().join("file")).unwrap(), b"saved");
        assert!(!root.path().join("nested").exists());
    }

    #[test]
    fn failure_names_prior_writes_without_rolling_them_back() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/", root.path().join("z")).unwrap();
        let saved = package(&[
            ("/workspace/a/file", b"saved"),
            ("/workspace/z/file", b"refused"),
        ]);
        let error = restore(&saved, &mounts(root.path()), true).unwrap_err();
        assert!(
            error.contains("paths already written (no rollback): /workspace/a/"),
            "{error}"
        );
        assert!(error.contains("/workspace/a/file"), "{error}");
        assert_eq!(std::fs::read(root.path().join("a/file")).unwrap(), b"saved");
    }

    #[test]
    fn directory_metadata_and_missing_intermediate_entries_are_validated() {
        let saved = package(&[("/workspace/dir/file", b"saved")]);
        let empty_digest = blake3::hash(b"").to_hex().to_string();
        let forged = changed(&saved, |v| {
            v["manifest"]["files"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "path": "/workspace", "host_path": "/ignored", "size": 0,
                    "directory": true, "digest": empty_digest,
                }));
        });
        assert!(
            validate_files(&forged)
                .unwrap_err()
                .contains("intermediate directory")
        );
        let saved = package(&[("/workspace/file", b"saved")]);
        let forged = changed(&saved, |v| {
            v["manifest"]["files"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "path": "/workspace", "host_path": "/ignored", "size": 0,
                    "directory": true, "digest": empty_digest,
                }));
        });
        assert!(
            validate_files(&forged)
                .unwrap_err()
                .contains("directory digest mismatch")
        );
        let forged = changed(&forged, |v| v["manifest"]["files"][1]["size"] = 1.into());
        assert!(
            validate_files(&forged)
                .unwrap_err()
                .contains("directory payload")
        );
    }

    #[test]
    fn identical_bytes_and_single_file_mounts_are_supported() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("mounted-file");
        std::fs::write(&host, b"saved").unwrap();
        let current = vec![("/workspace/file".into(), host.clone())];
        let saved = package(&[("/workspace/file", b"saved")]);
        let result = restore(&saved, &current, false).unwrap();
        assert_eq!(result.restored, ["/workspace/file"]);
        assert!(result.kept.is_empty());
        std::fs::write(&host, b"newer").unwrap();
        restore(&saved, &current, true).unwrap();
        assert_eq!(std::fs::read(host).unwrap(), b"saved");
    }

    #[test]
    fn written_reports_only_changes_not_restored_or_kept_existing_paths() {
        let root = tempfile::tempdir().unwrap();
        let saved = package(&[("/workspace/nested/file", b"saved")]);
        let first = restore(&saved, &mounts(root.path()), false).unwrap();
        assert_eq!(
            first.written,
            [
                "/workspace/nested/ (directory created)",
                "/workspace/nested/file",
            ]
        );
        let unchanged = restore(&saved, &mounts(root.path()), false).unwrap();
        assert_eq!(unchanged.restored, ["/workspace/nested/file"]);
        assert!(unchanged.written.is_empty());
        std::fs::write(root.path().join("nested/file"), b"newer").unwrap();
        let kept = restore(&saved, &mounts(root.path()), false).unwrap();
        assert_eq!(kept.kept, ["/workspace/nested/file"]);
        assert!(kept.written.is_empty());
        let replaced = restore(&saved, &mounts(root.path()), true).unwrap();
        assert_eq!(replaced.written, ["/workspace/nested/file"]);
    }

    #[test]
    fn current_directories_are_kept_and_never_recursively_removed_for_saved_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("file")).unwrap();
        std::fs::write(root.path().join("file/newer"), b"preserve").unwrap();
        let saved = package(&[("/workspace/file", b"saved")]);
        // Both an ordinary descendant and a file mount that became a directory.
        for current in [
            mounts(root.path()),
            vec![("/workspace/file".into(), root.path().join("file"))],
        ] {
            let kept = restore(&saved, &current, false).unwrap();
            assert_eq!(kept.kept, ["/workspace/file"]);
            assert!(kept.restored.is_empty());
            assert!(kept.written.is_empty());
            let error = restore(&saved, &current, true).unwrap_err();
            assert!(error.contains("directory"), "{error}");
            assert!(
                error.contains("paths already written (no rollback): none"),
                "{error}"
            );
            assert_eq!(
                std::fs::read(root.path().join("file/newer")).unwrap(),
                b"preserve"
            );
        }
    }

    #[test]
    fn entry_and_depth_bounds_are_inclusive_and_checked_before_writes() {
        let names: Vec<String> = (0..=MAX_ENTRIES)
            .map(|n| format!("/workspace/f{n}"))
            .collect();
        let paths: Vec<(&str, &[u8])> = names
            .iter()
            .map(|name| (name.as_str(), b"".as_slice()))
            .collect();
        validate_files(&package(&paths[..MAX_ENTRIES])).unwrap();
        let root = tempfile::tempdir().unwrap();
        let error = restore(&package(&paths), &mounts(root.path()), true).unwrap_err();
        assert!(error.contains("entry bound"), "{error}");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

        let deepest = format!("/{}", vec!["d"; MAX_DEPTH].join("/"));
        validate_files(&package(&[(&deepest, b"")])).unwrap();
        let too_deep = format!("{deepest}/child");
        let error = restore(&package(&[(&too_deep, b"")]), &mounts(root.path()), true).unwrap_err();
        assert!(error.contains("depth bound"), "{error}");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn byte_budget_rejects_oversized_claims_and_aggregate_sizes_before_hashing() {
        let saved = package(&[("/workspace/a", b""), ("/workspace/b", b"")]);
        for sizes in [
            [MAX_BYTES + 1, 0],
            [MAX_BYTES / 2 + 1, MAX_BYTES / 2],
            [u64::MAX, 1],
        ] {
            let oversized = changed(&saved, |wire| {
                wire["manifest"]["files"][0]["size"] = sizes[0].into();
                wire["manifest"]["files"][1]["size"] = sizes[1].into();
            });
            let root = tempfile::tempdir().unwrap();
            let error = restore(&oversized, &mounts(root.path()), true).unwrap_err();
            assert!(error.contains("byte bound"), "{error}");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        }
        // At the inclusive cap, validation reaches the independent payload-length check,
        // rather than accepting the small actual payload or rejecting the allowed budget.
        let at_cap = changed(&saved, |wire| {
            wire["manifest"]["files"][0]["size"] = MAX_BYTES.into()
        });
        let error = validate_files(&at_cap).unwrap_err();
        assert!(error.contains("size/digest mismatch"), "{error}");
    }

    #[test]
    fn duplicate_current_destinations_are_refused_before_writes() {
        let root = tempfile::tempdir().unwrap();
        let current = vec![
            ("/a".into(), root.path().into()),
            ("/b".into(), root.path().into()),
        ];
        let saved = package(&[("/a/file", b"one"), ("/b/file", b"two")]);
        assert!(
            restore(&saved, &current, false)
                .unwrap_err()
                .contains("duplicate restore destination")
        );
        assert!(!root.path().join("file").exists());
    }
}
