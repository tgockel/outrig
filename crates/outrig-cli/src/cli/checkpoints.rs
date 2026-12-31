//! Read-only checkpoint inspection and the directory adapter's small inspection manifest.
//!
//! This is not the immutable package manifest: publication happens after the cut. Keeping
//! inspection facts beside the package avoids changing its digest or loading saved file bytes.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use outrig::harness::Checkpoint;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::error::Result;
use crate::session;

const MANIFEST: &str = "manifest.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Publication {
    Unknown,
    Staged,
    Committed,
    Failed { cause: String },
    Uncertain { cause: String },
}

impl Publication {
    fn label(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Staged => "staged",
            Self::Committed => "committed",
            Self::Failed { .. } => "failed",
            Self::Uncertain { .. } => "uncertain",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub version: u32,
    pub identity: String,
    /// Checkpoint order, not the package manifest's event-stream sequence.
    pub sequence: u64,
    /// UTC staging time. Old adapters did not record it; never substitute file mtime.
    pub created_at: Option<String>,
    pub publication: Publication,
    pub checkpoint: Option<Checkpoint>,
}

impl Manifest {
    pub fn staged(identity: &str) -> std::result::Result<Self, String> {
        let sequence = identity
            .rsplit('-')
            .next()
            .and_then(|n| n.parse().ok())
            .ok_or("checkpoint sequence is invalid")?;
        Ok(Self {
            version: 1,
            identity: identity.into(),
            sequence,
            created_at: Some(
                session::iso_systime::to_iso(SystemTime::now()).map_err(|e| e.to_string())?,
            ),
            publication: Publication::Staged,
            checkpoint: None,
        })
    }

    /// Atomic replacement: readers see the previous complete observation or the next one.
    pub fn write(&self, directory: &Path) -> std::result::Result<(), String> {
        let write = || -> std::io::Result<()> {
            let mut temp = tempfile::NamedTempFile::new_in(directory)?;
            serde_json::to_writer_pretty(&mut temp, self)?;
            temp.write_all(b"\n")?;
            temp.as_file().sync_all()?;
            temp.persist(directory.join(MANIFEST))?;
            File::open(directory)?.sync_all()
        };
        write().map_err(|e| format!("{}: {e}", directory.join(MANIFEST).display()))
    }

    fn validate(&self, sequence: u64, owner: Option<&str>) -> std::result::Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "unsupported inspection manifest version {}",
                self.version
            ));
        }
        if self.sequence != sequence
            || !self.identity.ends_with(&format!("-{sequence}"))
            || self.checkpoint.as_ref().is_some_and(|c| {
                c.sequence != sequence || self.identity != format!("{}-{}", c.session, c.sequence)
            })
        {
            return Err("checkpoint identity does not match its directory".into());
        }
        if let Some(owner) = owner
            && (self.identity != format!("{owner}-{sequence}")
                || self.checkpoint.as_ref().is_some_and(|c| c.session != owner))
        {
            return Err(format!("checkpoint does not belong to session {owner:?}"));
        }
        if let Some(at) = &self.created_at {
            session::iso_systime::from_iso(at).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// Old directories remain inspectable without rewriting them or guessing publication from
/// the latest pointer, a rename, an event, or file timestamps.
pub(super) fn read(
    directory: &Path,
    sequence: u64,
    owner: Option<&str>,
) -> std::result::Result<Manifest, String> {
    let path = directory.join(MANIFEST);
    let manifest = match File::open(&path) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))
            .map_err(|e| format!("{}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => legacy(directory, sequence)?,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    manifest
        .validate(sequence, owner)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(manifest)
}

fn legacy(directory: &Path, sequence: u64) -> std::result::Result<Manifest, String> {
    let path = directory.join("checkpoint.json");
    let checkpoint: Option<Checkpoint> = match File::open(&path) {
        Ok(file) => Some(
            serde_json::from_reader(BufReader::new(file))
                .map_err(|e| format!("{}: {e}", path.display()))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let identity = if let Some(c) = &checkpoint {
        format!("{}-{}", c.session, c.sequence)
    } else {
        // Deserialize only the identity. Serde skips histories and captured bytes without
        // allocating them; even a large legacy checkpoint needs no package in memory.
        #[derive(Deserialize)]
        struct Package {
            manifest: Identity,
        }
        #[derive(Deserialize)]
        struct Identity {
            identity: String,
        }
        let path = directory.join("package.json");
        let file = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_reader::<_, Package>(BufReader::new(file))
            .map_err(|e| format!("{}: {e}", path.display()))?
            .manifest
            .identity
    };
    Ok(Manifest {
        version: 1,
        identity,
        sequence,
        created_at: None,
        publication: Publication::Unknown,
        checkpoint,
    })
}

#[derive(Default)]
struct Listing {
    checkpoints: BTreeMap<u64, Manifest>,
    skipped: Vec<String>,
}

/// Include retained staged packages as well as numbered directories. Numbered entries win
/// if a concurrent publication is observed in both places. Ignore adapter temp directories.
fn list(session_dir: &Path, owner: Option<&str>) -> Listing {
    let root = session_dir.join("continuation");
    let mut listing = Listing::default();
    scan(&root.join("staging"), true, owner, &mut listing);
    scan(&root, false, owner, &mut listing);
    listing
}

fn scan(directory: &Path, staged: bool, owner: Option<&str>, listing: &mut Listing) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            listing
                .skipped
                .push(format!("{}: {e}", directory.display()));
            return;
        }
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry.and_then(|e| Ok((e.path(), e.file_type()?))) {
            Ok((path, kind)) if kind.is_dir() => paths.push(path),
            Ok(_) => {}
            Err(e) => listing
                .skipped
                .push(format!("{}: {e}", directory.display())),
        }
    }
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let number = if staged {
            name.rsplit('-').next().unwrap_or("")
        } else {
            name
        };
        let Ok(sequence) = number.parse::<u64>() else {
            continue;
        };
        // Match the adapter's canonical spelling; never accept path fragments as selectors.
        if number != sequence.to_string() {
            continue;
        }
        match read(&path, sequence, owner) {
            Ok(manifest) if !staged || manifest.identity == name => {
                listing.checkpoints.insert(sequence, manifest);
            }
            Ok(_) => listing.skipped.push(format!(
                "{}: checkpoint identity does not match its directory",
                path.display()
            )),
            Err(e) => listing.skipped.push(e),
        }
    }
}

/// Open only the selected checkpoint. A damaged sibling cannot prevent inspection, and
/// a damaged selected record is an error, not a claim that the checkpoint is absent.
pub(super) fn select(
    session_dir: &Path,
    sequence: u64,
    owner: Option<&str>,
) -> std::result::Result<Manifest, String> {
    let root = session_dir.join("continuation");
    let published = root.join(sequence.to_string());
    match fs::symlink_metadata(&published) {
        Ok(meta) if meta.is_dir() => return read(&published, sequence, owner),
        Ok(_) => {
            return Err(format!(
                "{} is not a checkpoint directory",
                published.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", published.display())),
    }
    let staging = root.join("staging");
    if let Some(owner) = owner {
        let name = format!("{owner}-{sequence}");
        // An explicit --session-dir can supply an arbitrary record id. It may name
        // a child here, never introduce a parent component, an absolute path, or
        // a private staging name that listings ignore.
        let mut components = Path::new(&name).components();
        if name.starts_with('.')
            || !matches!(components.next(), Some(std::path::Component::Normal(_)))
            || components.next().is_some()
        {
            return Err(format!(
                "session id {owner:?} is not a safe checkpoint directory name"
            ));
        }
        let selected = staging.join(name);
        return match fs::symlink_metadata(&selected) {
            Ok(meta) if meta.is_dir() => read(&selected, sequence, Some(owner)),
            Ok(_) => Err(format!(
                "{} is not a checkpoint directory",
                selected.display()
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
                "checkpoint {sequence} not found in {}",
                session_dir.display()
            )),
            Err(e) => Err(format!("{}: {e}", selected.display())),
        };
    }
    let entries = match fs::read_dir(&staging) {
        Ok(entries) => Some(entries),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", staging.display())),
    };
    let mut selected = None;
    if let Some(entries) = entries {
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", staging.display()))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') || !name.ends_with(&format!("-{sequence}")) {
                continue;
            }
            if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                continue;
            }
            let manifest = read(&entry.path(), sequence, owner)?;
            if manifest.identity != name {
                return Err(format!(
                    "{}: checkpoint identity does not match its directory",
                    entry.path().display()
                ));
            }
            if selected.replace(manifest).is_some() {
                return Err(format!(
                    "multiple staged checkpoints have sequence {sequence}"
                ));
            }
        }
    }
    selected.ok_or_else(|| {
        format!(
            "checkpoint {sequence} not found in {}",
            session_dir.display()
        )
    })
}

pub(super) async fn render<W, E>(
    stdout: &mut W,
    stderr: &mut E,
    session_dir: &Path,
    heading: &str,
    owner: Option<&str>,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let listing = list(session_dir, owner);
    for error in &listing.skipped {
        stderr
            .write_all(format!("[outrig] skipping checkpoint: {error}\n").as_bytes())
            .await?;
    }
    if !listing.checkpoints.is_empty() {
        stdout
            .write_all(
                format!("{heading}\n  SEQUENCE  TIME (UTC)            PUBLICATION\n").as_bytes(),
            )
            .await?;
        for manifest in listing.checkpoints.values() {
            let time = manifest
                .created_at
                .as_deref()
                .and_then(|s| session::iso_systime::from_iso(s).ok())
                .map(session::format_started_at)
                .unwrap_or_else(|| "unknown".into());
            stdout
                .write_all(
                    format!(
                        "  {:<8}  {time:<20}  {}\n",
                        manifest.sequence,
                        manifest.publication.label()
                    )
                    .as_bytes(),
                )
                .await?;
        }
    }
    Ok(())
}
