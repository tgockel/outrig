//! Same-filesystem, monotonic directory checkpoint adapter for `run-new`.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use outrig::harness::{Checkpoint, Package, PublishAnswer, Storage, StorageFuture};

use super::super::checkpoints::{self, Manifest, Publication};

/// Makes a directory's entries durable: a name created in a directory survives a crash, on
/// every filesystem, only once that directory itself is synced.
type SyncDir = dyn Fn(&Path) -> std::io::Result<()> + Send + Sync;

/// Separate from the durability operations: inspection failures are diagnostics only.
/// Tests can fail an update after the core adapter has acknowledged publication.
type WriteInspection = dyn Fn(&Manifest, &Path) -> Result<(), String>;

fn inspect_best_effort<T>(directory: &Path, result: Result<T, String>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(target: "outrig", path = %directory.join("manifest.json").display(),
                %error, "checkpoint inspection metadata unavailable; storage outcome is unchanged");
            None
        }
    }
}

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

pub(super) struct DirectoryStorage {
    root: PathBuf,
    exposed_to_agent: bool,
    publishing: Arc<Mutex<()>>,
    sync_dir: Arc<SyncDir>,
    resume: Option<(Checkpoint, Package)>,
}

impl DirectoryStorage {
    pub(super) fn new(session_dir: &Path) -> Self {
        Self {
            root: session_dir.join("continuation"),
            exposed_to_agent: false,
            publishing: Arc::new(Mutex::new(())),
            sync_dir: Arc::new(fsync_dir),
            resume: None,
        }
    }

    /// The old checkpoint can be read, but new saves belong to this session's directory.
    pub(super) fn with_resume(mut self, source: Option<(Checkpoint, Package)>) -> Self {
        self.resume = source;
        self
    }

    pub(super) fn exposed_to_agent(mut self, exposed: bool) -> Self {
        self.exposed_to_agent = exposed;
        self
    }

    /// The adapter, syncing directories with `sync_dir`, for a test to record or fail.
    #[cfg(test)]
    fn sync_dirs_with(mut self, sync_dir: Arc<SyncDir>) -> Self {
        self.sync_dir = sync_dir;
        self
    }
}

/// Read one published checkpoint directory, never a staging package. Validate its identity
/// and continuation before any session resources are started; the builder provisions it.
pub(super) fn resume_package(directory: &Path) -> Result<(Checkpoint, Package), String> {
    let read = || -> Result<(Checkpoint, Package), String> {
        let checkpoint: Checkpoint = serde_json::from_reader(BufReader::new(
            File::open(directory.join("checkpoint.json")).map_err(|e| e.to_string())?,
        ))
        .map_err(|e| e.to_string())?;
        let package = read_at(&directory.join("package.json"))?.ok_or("missing package.json")?;
        if package.manifest().identity != identity(&checkpoint)
            || Checkpoint::for_package(
                checkpoint.session.clone(),
                checkpoint.sequence,
                checkpoint.resumed_from.clone(),
                &package,
            ) != checkpoint
        {
            return Err("package does not match checkpoint identity or digest".into());
        }
        package.validate_resume()?;
        Ok((checkpoint, package))
    };
    read().map_err(|why| {
        format!(
            "{} is not a readable checkpoint directory: {why}",
            directory.display()
        )
    })
}

/// Make `root` reachable after a crash with what it holds: its own entries, and the session
/// directory's entry for it, which the first stage created. Every acknowledgement follows this,
/// a retry's and an answer to a query included.
fn sync_root(root: &Path, sync_dir: &SyncDir) -> Result<(), String> {
    sync_dir(root).map_err(|e| e.to_string())?;
    let session = root.parent().ok_or("checkpoint root has no session directory")?;
    sync_dir(session).map_err(|e| e.to_string())
}

fn identity(checkpoint: &Checkpoint) -> String {
    format!("{}-{}", checkpoint.session, checkpoint.sequence)
}

fn valid_identity(identity: &str) -> Result<(), String> {
    if identity.is_empty() || !identity.bytes().all(|byte|
        byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
        return Err("checkpoint identity is not a safe directory name".into());
    }
    Ok(())
}

fn read_at(path: &Path) -> Result<Option<Package>, String> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))
            .map(Some).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn latest(root: &Path) -> Result<Option<Checkpoint>, String> {
    match File::open(root.join("latest.json")) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))
            .map(Some).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn stage(
    root: &Path,
    id: &str,
    package: &Package,
    sync_dir: &SyncDir,
    write_inspection: &WriteInspection,
) -> Result<(), String> {
    valid_identity(id)?;
    if package.manifest().identity != id {
        return Err("staged package identity differs from its key".into());
    }
    let staging = root.join("staging");
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let final_path = staging.join(id);
    if let Some(existing) = read_at(&final_path.join("package.json"))? {
        return if Checkpoint::for_package(String::new(), 0, None, &existing).digest
            == Checkpoint::for_package(String::new(), 0, None, package).digest {
            Ok(())
        } else {
            Err("staged checkpoint identity already has different bytes".into())
        };
    }
    let temp = tempfile::Builder::new().prefix(".stage-").tempdir_in(&staging)
        .map_err(|e| e.to_string())?;
    let path = temp.path().join("package.json");
    let file = File::create(&path).map_err(|e| e.to_string())?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer(&mut writer, package).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    writer.get_ref().sync_all().map_err(|e| e.to_string())?;
    inspect_best_effort(
        temp.path(),
        Manifest::staged(id).and_then(|manifest| write_inspection(&manifest, temp.path())),
    );
    fs::rename(temp.path(), &final_path).map_err(|e| e.to_string())?;
    sync_dir(&staging).map_err(|e| e.to_string())?;
    Ok(())
}

fn acknowledged(root: &Path, checkpoint: &Checkpoint, sync_dir: &SyncDir) -> Result<bool, String> {
    let pointer = latest(root)?;
    if !pointer.as_ref().is_some_and(|current|
        current == checkpoint || current.follows(checkpoint)) { return Ok(false); }
    let dir = root.join(checkpoint.sequence.to_string());
    let Some(package) = read_at(&dir.join("package.json"))? else { return Ok(false); };
    if Checkpoint::for_package(checkpoint.session.clone(), checkpoint.sequence,
        checkpoint.resumed_from.clone(), &package) != *checkpoint {
        return Ok(false);
    }
    let recorded = match File::open(dir.join("checkpoint.json")) {
        Ok(file) => serde_json::from_reader::<_, Checkpoint>(file)
            .map_err(|e| e.to_string())? == *checkpoint,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.to_string()),
    };
    if recorded {
        sync_root(root, sync_dir)?;
    }
    Ok(recorded)
}

fn publish(root: &Path, checkpoint: &Checkpoint, package: &Package, sync_dir: &SyncDir)
    -> Result<PublishAnswer, String> {
    let id = identity(checkpoint);
    valid_identity(&id)?;
    if package.manifest().identity != id
        || Checkpoint::for_package(checkpoint.session.clone(), checkpoint.sequence,
            checkpoint.resumed_from.clone(), package) != *checkpoint {
        return Ok(PublishAnswer::Failed { cause: "package does not match checkpoint".into() });
    }
    let current = latest(root)?;
    if current.as_ref() == Some(checkpoint) {
        return if acknowledged(root, checkpoint, sync_dir)? { Ok(PublishAnswer::Acknowledged) }
            else { Err("latest pointer has no matching checkpoint directory".into()) };
    }
    if current.as_ref().is_some_and(|current| !checkpoint.follows(current)) {
        return Ok(PublishAnswer::Refused);
    }
    let staged = root.join("staging").join(&id);
    let final_dir = root.join(checkpoint.sequence.to_string());
    let selected = if final_dir.exists() { &final_dir } else { &staged };
    let Some(saved) = read_at(&selected.join("package.json"))? else {
        return Ok(PublishAnswer::Failed { cause: "staged package is missing".into() });
    };
    if Checkpoint::for_package(checkpoint.session.clone(), checkpoint.sequence,
        checkpoint.resumed_from.clone(), &saved) != *checkpoint {
        return Ok(PublishAnswer::Failed { cause: "sequence already has different bytes".into() });
    }
    if !final_dir.exists() { fs::rename(staged, &final_dir).map_err(|e| e.to_string())?; }
    // Anything from here through the pointer's directory sync may have happened when an
    // error is observed; the caller must query by identity, not claim a definite failure.
    let meta = final_dir.join("checkpoint.json");
    if meta.exists() {
        let existing: Checkpoint = serde_json::from_reader(File::open(&meta).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        if existing != *checkpoint {
            return Ok(PublishAnswer::Failed { cause: "sequence already belongs to another checkpoint".into() });
        }
    } else {
        let checkpoint_file = File::create(&meta).map_err(|e| e.to_string())?;
        serde_json::to_writer(&checkpoint_file, checkpoint).map_err(|e| e.to_string())?;
        checkpoint_file.sync_all().map_err(|e| e.to_string())?;
    }
    sync_dir(&final_dir).map_err(|e| e.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(root).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut temp, checkpoint).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(root.join("latest.json")).map_err(|e| e.to_string())?;
    sync_root(root, sync_dir)?;
    Ok(PublishAnswer::Acknowledged)
}

/// Locate metadata independently of the immutable package: publication may have renamed
/// it before failing. Never overwrite another checkpoint's inspection record.
fn inspection_directory(root: &Path, checkpoint: &Checkpoint) -> PathBuf {
    let published = root.join(checkpoint.sequence.to_string());
    if published.exists() {
        published
    } else {
        root.join("staging").join(identity(checkpoint))
    }
}

fn publish_recorded(
    root: &Path,
    checkpoint: &Checkpoint,
    package: &Package,
    sync_dir: &SyncDir,
    write_inspection: &WriteInspection,
) -> Result<PublishAnswer, String> {
    valid_identity(&identity(checkpoint))?;
    // Leave the adapter's existing refusals in charge of invalid/missing packages. There
    // is no truthful record to update in those cases.
    let directory = inspection_directory(root, checkpoint);
    if !directory.exists()
        || package.manifest().identity != identity(checkpoint)
        || Checkpoint::for_package(
            checkpoint.session.clone(),
            checkpoint.sequence,
            checkpoint.resumed_from.clone(),
            package,
        ) != *checkpoint
    {
        return publish(root, checkpoint, package, sync_dir);
    }
    let manifest = inspect_best_effort(&directory, inspection_manifest(&directory, checkpoint));
    let mut manifest = manifest.filter(|manifest|
        // Once committed, a refused retry of an older sequence cannot undo that fact.
        !matches!(manifest.publication, Publication::Committed));
    if let Some(manifest) = &mut manifest {
        manifest.checkpoint = Some(checkpoint.clone());
        manifest.publication = Publication::Uncertain {
            cause: "publication started; no outcome recorded".into(),
        };
        inspect_best_effort(&directory, write_inspection(manifest, &directory));
    }
    // Inspection neither authorizes publication nor changes the core storage answer.
    let answer = publish(root, checkpoint, package, sync_dir);
    if let Some(manifest) = &mut manifest {
        manifest.publication = match &answer {
            Ok(PublishAnswer::Acknowledged) => Publication::Committed,
            Ok(PublishAnswer::Refused) => Publication::Failed {
                cause: "publication refused".into(),
            },
            Ok(PublishAnswer::Failed { cause }) => Publication::Failed {
                cause: cause.clone(),
            },
            Err(cause) => Publication::Uncertain {
                cause: cause.clone(),
            },
            Ok(_) => Publication::Uncertain {
                cause: "unrecognized publication answer".into(),
            },
        };
        let directory = inspection_directory(root, checkpoint);
        inspect_best_effort(&directory, write_inspection(manifest, &directory));
    }
    answer
}

/// Damage remains available to the listing commands to diagnose. Do not replace it with
/// invented timestamps, and never overwrite a record belonging to another checkpoint.
fn inspection_manifest(directory: &Path, checkpoint: &Checkpoint) -> Result<Manifest, String> {
    let manifest = checkpoints::read(directory, checkpoint.sequence, None)?;
    if manifest.identity != identity(checkpoint) {
        return Err("inspection manifest belongs to another checkpoint".into());
    }
    Ok(manifest)
}

fn acknowledged_recorded(
    root: &Path,
    checkpoint: &Checkpoint,
    sync_dir: &SyncDir,
    write_inspection: &WriteInspection,
) -> Result<bool, String> {
    if !acknowledged(root, checkpoint, sync_dir)? {
        return Ok(false);
    }
    let directory = root.join(checkpoint.sequence.to_string());
    if let Some(mut manifest) =
        inspect_best_effort(&directory, inspection_manifest(&directory, checkpoint))
    {
        manifest.checkpoint = Some(checkpoint.clone());
        manifest.publication = Publication::Committed;
        inspect_best_effort(&directory, write_inspection(&manifest, &directory));
    }
    Ok(true)
}

impl Storage for DirectoryStorage {
    fn stage<'a>(&'a self, id: &'a str, package: Package) -> StorageFuture<'a, ()> {
        if self.exposed_to_agent {
            return Box::pin(async { Err("session directory overlaps an agent-writable mount; checkpoint storage cannot be protected there".into()) });
        }
        let root = self.root.clone();
        let id = id.to_string();
        let sync_dir = Arc::clone(&self.sync_dir);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                stage(&root, &id, &package, &*sync_dir, &Manifest::write)
            })
            .await.map_err(|e| e.to_string())?
        })
    }
    fn read<'a>(&'a self, id: &'a str) -> StorageFuture<'a, Option<Package>> {
        if let Some((_, package)) = &self.resume
            && package.manifest().identity == id
        {
            let package = package.clone();
            return Box::pin(async move { Ok(Some(package)) });
        }
        let root = self.root.clone();
        let id = id.to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                valid_identity(&id)?;
                let staged = root.join("staging").join(&id).join("package.json");
                if let Some(package) = read_at(&staged)? { return Ok(Some(package)); }
                let number = id.rsplit('-').next().and_then(|n| n.parse::<u64>().ok())
                    .ok_or("checkpoint sequence is invalid")?;
                read_at(&root.join(number.to_string()).join("package.json"))
            }).await.map_err(|e| e.to_string())?
        })
    }
    fn publish<'a>(&'a self, checkpoint: &'a Checkpoint, package: Package)
        -> StorageFuture<'a, PublishAnswer> {
        let root = self.root.clone();
        let checkpoint = checkpoint.clone();
        let lock = Arc::clone(&self.publishing);
        let sync_dir = Arc::clone(&self.sync_dir);
        Box::pin(async move { tokio::task::spawn_blocking(move || {
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            publish_recorded(&root, &checkpoint, &package, &*sync_dir, &Manifest::write)
        }).await.map_err(|e| e.to_string())? })
    }
    fn acknowledged<'a>(&'a self, checkpoint: &'a Checkpoint) -> StorageFuture<'a, bool> {
        let root = self.root.clone();
        let checkpoint = checkpoint.clone();
        let sync_dir = Arc::clone(&self.sync_dir);
        let lock = Arc::clone(&self.publishing);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                acknowledged_recorded(&root, &checkpoint, &*sync_dir, &Manifest::write)
            })
            .await.map_err(|e| e.to_string())?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(id: &str) -> Package {
        serde_json::from_value(serde_json::json!({
            "manifest": {"version": 1, "identity": id, "sequence": 3,
                "designation": outrig::harness::Designation::default(), "files": [], "unsupported": [],
                "quiesced": [], "uncontrolled": [], "obligations": {},
                "dispositions": [], "uncertainty": []},
            "histories": {}, "files": {}
        })).unwrap()
    }

    fn resumable_package(id: &str) -> Package {
        let mut value = serde_json::to_value(package(id)).unwrap();
        value["histories"] = serde_json::json!({"primary": {
            "format": "outrig.conversation", "version": 1, "turns": []
        }});
        serde_json::from_value(value).unwrap()
    }

    fn with_inspection_log<T>(action: impl FnOnce() -> T) -> (T, String) {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        let result = tracing::subscriber::with_default(subscriber, action);
        (result, fs::read_to_string(log.path()).unwrap())
    }

    #[tokio::test]
    async fn damaged_inspection_cannot_block_publication_acknowledgement_or_resume() {
        for unreadable in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let storage = DirectoryStorage::new(temp.path());
            let saved = resumable_package("session-1");
            let checkpoint = Checkpoint::for_package("session".into(), 1, None, &saved);
            storage.stage("session-1", saved.clone()).await.unwrap();
            let staged = temp.path().join("continuation/staging/session-1");
            let bytes = fs::read(staged.join("package.json")).unwrap();
            let inspection = staged.join("manifest.json");
            if unreadable {
                // A directory is unreadable as JSON even with the container's DAC bypass.
                fs::remove_file(&inspection).unwrap();
                fs::create_dir(&inspection).unwrap();
            } else {
                fs::write(&inspection, "{damaged").unwrap();
            }
            assert_eq!(
                storage.publish(&checkpoint, saved).await.unwrap(),
                PublishAnswer::Acknowledged
            );
            assert!(storage.acknowledged(&checkpoint).await.unwrap());
            assert_eq!(
                latest(&temp.path().join("continuation")).unwrap(),
                Some(checkpoint.clone())
            );
            let published = temp.path().join("continuation/1");
            assert_eq!(fs::read(published.join("package.json")).unwrap(), bytes);
            assert_eq!(resume_package(&published).unwrap().0, checkpoint);
            // The auxiliary damage remains visible; no timestamp or outcome is invented.
            let error = checkpoints::select(temp.path(), 1, None).unwrap_err();
            assert!(error.contains("manifest.json"), "{error}");
        }
    }

    #[test]
    fn inspection_write_failure_after_commit_preserves_both_acknowledgements_and_warns() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("continuation");
        let saved = resumable_package("session-1");
        let checkpoint = Checkpoint::for_package("session".into(), 1, None, &saved);
        stage(&root, "session-1", &saved, &fsync_dir, &Manifest::write).unwrap();
        let expected = checkpoint.clone();
        let store_root = root.clone();
        let fail_after_commit = move |manifest: &Manifest, directory: &Path| {
            if matches!(manifest.publication, Publication::Committed) {
                // Inject the failure only after verifying the durable core answer.
                assert!(acknowledged(&store_root, &expected, &fsync_dir).unwrap());
                return Err("injected committed inspection write failure".into());
            }
            manifest.write(directory)
        };
        let (_, warnings) = with_inspection_log(|| {
            assert_eq!(
                publish_recorded(&root, &checkpoint, &saved, &fsync_dir, &fail_after_commit)
                    .unwrap(),
                PublishAnswer::Acknowledged
            );
            assert!(
                acknowledged_recorded(&root, &checkpoint, &fsync_dir, &fail_after_commit).unwrap()
            );
        });
        assert_eq!(
            warnings
                .matches("injected committed inspection write failure")
                .count(),
            2
        );
        assert!(
            warnings.contains(&root.join("1/manifest.json").display().to_string()),
            "{warnings}"
        );
        assert!(
            warnings.contains("storage outcome is unchanged"),
            "{warnings}"
        );
        // A stale inspection observation is not a downgrade of the durable checkpoint.
        assert!(matches!(
            checkpoints::select(temp.path(), 1, None).unwrap().publication,
            Publication::Uncertain { .. }
        ));
        assert_eq!(resume_package(&root.join("1")).unwrap().0, checkpoint);
    }

    #[test]
    fn inspection_writes_are_optional_for_staging_and_publication() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("continuation");
        let saved = resumable_package("session-1");
        let checkpoint = Checkpoint::for_package("session".into(), 1, None, &saved);
        let fail = |_: &Manifest, _: &Path| Err("injected inspection write failure".into());
        let (_, warnings) = with_inspection_log(|| {
            stage(&root, "session-1", &saved, &fsync_dir, &fail).unwrap();
            assert_eq!(
                publish_recorded(&root, &checkpoint, &saved, &fsync_dir, &fail).unwrap(),
                PublishAnswer::Acknowledged
            );
            assert!(acknowledged_recorded(&root, &checkpoint, &fsync_dir, &fail).unwrap());
            let newer = package("session-2");
            let second = Checkpoint::for_package("session".into(), 2, None, &newer);
            stage(&root, "session-2", &newer, &fsync_dir, &fail).unwrap();
            assert_eq!(
                publish_recorded(&root, &second, &newer, &fsync_dir, &fail).unwrap(),
                PublishAnswer::Acknowledged
            );
            assert_eq!(
                publish_recorded(&root, &checkpoint, &saved, &fsync_dir, &fail).unwrap(),
                PublishAnswer::Refused
            );
        });
        assert!(
            warnings.contains("injected inspection write failure"),
            "{warnings}"
        );
        assert_eq!(resume_package(&root.join("1")).unwrap().0, checkpoint);
        assert!(!root.join("1/manifest.json").exists());
        assert!(matches!(
            checkpoints::select(temp.path(), 1, None).unwrap().publication,
            Publication::Unknown
        ));
    }

    #[test]
    fn inspection_failure_does_not_mask_a_core_storage_error() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("continuation");
        let saved = package("session-1");
        let checkpoint = Checkpoint::for_package("session".into(), 1, None, &saved);
        stage(&root, "session-1", &saved, &fsync_dir, &Manifest::write).unwrap();
        let session = temp.path().to_path_buf();
        let sync = move |directory: &Path| {
            if directory == session {
                Err(std::io::Error::other("injected core sync failure"))
            } else {
                fsync_dir(directory)
            }
        };
        let fail = |_: &Manifest, _: &Path| Err("injected inspection write failure".into());
        let (_, warnings) = with_inspection_log(|| {
            assert_eq!(
                publish_recorded(&root, &checkpoint, &saved, &sync, &fail).unwrap_err(),
                "injected core sync failure"
            );
            assert_eq!(
                acknowledged_recorded(&root, &checkpoint, &sync, &fail).unwrap_err(),
                "injected core sync failure"
            );
        });
        assert!(
            warnings.contains("injected inspection write failure"),
            "{warnings}"
        );
    }

    /// Records each directory an adapter syncs, and fails the sync of `failing` while set.
    #[derive(Default)]
    struct Syncs {
        synced: Mutex<Vec<PathBuf>>,
        failing: Mutex<Option<PathBuf>>,
    }

    impl Syncs {
        fn storage(self: &Arc<Self>, session_dir: &Path) -> DirectoryStorage {
            let syncs = Arc::clone(self);
            DirectoryStorage::new(session_dir).sync_dirs_with(Arc::new(move |dir: &Path| {
                if syncs.failing.lock().unwrap().as_deref() == Some(dir) {
                    return Err(std::io::Error::other("test directory sync failure"));
                }
                syncs.synced.lock().unwrap().push(dir.to_path_buf());
                fsync_dir(dir)
            }))
        }

        fn take(&self) -> Vec<PathBuf> {
            std::mem::take(&mut *self.synced.lock().unwrap())
        }
    }

    /// The first stage creates the checkpoint root in the session directory; the first
    /// publication makes the checkpoint's directory, the root, and the session directory's
    /// entry for the root durable, in that order, before it acknowledges.
    #[tokio::test]
    async fn first_publication_syncs_the_session_directory_before_acknowledging() {
        let temp = tempfile::tempdir().unwrap();
        let syncs = Arc::new(Syncs::default());
        let storage = syncs.storage(temp.path());
        let first = package("session-1");
        let a = Checkpoint::for_package("session".into(), 1, None, &first);
        storage.stage("session-1", first.clone()).await.unwrap();
        syncs.take();
        assert_eq!(storage.publish(&a, first).await.unwrap(), PublishAnswer::Acknowledged);
        let root = temp.path().join("continuation");
        assert_eq!(syncs.take(), [root.join("1"), root.clone(), temp.path().to_path_buf()]);
    }

    /// A session directory that cannot be synced is no acknowledgement: publication answers
    /// an error, for the owner to resolve by identity, and so does the query. Once it can be,
    /// the query and a retried publication each sync it again before acknowledging.
    #[tokio::test]
    async fn a_session_directory_that_cannot_be_synced_is_no_acknowledgement() {
        let temp = tempfile::tempdir().unwrap();
        let syncs = Arc::new(Syncs::default());
        let storage = syncs.storage(temp.path());
        let first = package("session-1");
        let a = Checkpoint::for_package("session".into(), 1, None, &first);
        storage.stage("session-1", first.clone()).await.unwrap();
        *syncs.failing.lock().unwrap() = Some(temp.path().to_path_buf());
        let error = storage.publish(&a, first.clone()).await.unwrap_err();
        assert!(error.contains("test directory sync failure"), "{error}");
        assert!(storage.acknowledged(&a).await.is_err());
        syncs.failing.lock().unwrap().take();
        syncs.take();
        assert!(storage.acknowledged(&a).await.unwrap());
        assert_eq!(syncs.take().last().map(PathBuf::as_path), Some(temp.path()));
        assert_eq!(storage.publish(&a, first).await.unwrap(), PublishAnswer::Acknowledged);
        assert_eq!(syncs.take().last().map(PathBuf::as_path), Some(temp.path()));
    }

    #[tokio::test]
    async fn inspection_never_writes_through_an_invalid_checkpoint_identity() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let session = outside.path().join("escape").display().to_string();
        let id = format!("{session}-1");
        let directory = PathBuf::from(&id);
        fs::create_dir(&directory).unwrap();
        let saved = package(&id);
        let checkpoint = Checkpoint::for_package(session, 1, None, &saved);
        let manifest = Manifest::staged(&id).unwrap();
        manifest.write(&directory).unwrap();
        let before = fs::read(directory.join("manifest.json")).unwrap();
        let storage = DirectoryStorage::new(root.path());
        assert!(
            storage.publish(&checkpoint, saved).await.unwrap_err().contains("safe directory name")
        );
        assert_eq!(fs::read(directory.join("manifest.json")).unwrap(), before);
    }

    #[tokio::test]
    async fn inspection_tracks_staging_commit_and_refused_publication_without_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let storage = DirectoryStorage::new(temp.path());
        let first = package("session-1");
        let second = package("session-2");
        let a = Checkpoint::for_package("session".into(), 1, None, &first);
        let b = Checkpoint::for_package("session".into(), 2, None, &second);
        storage.stage("session-1", first.clone()).await.unwrap();
        let staged = checkpoints::select(temp.path(), 1, None).unwrap();
        assert!(staged.created_at.is_some());
        assert!(matches!(staged.publication, Publication::Staged));
        storage.stage("session-2", second.clone()).await.unwrap();
        storage.publish(&b, second).await.unwrap();
        assert_eq!(
            storage.publish(&a, first).await.unwrap(),
            PublishAnswer::Refused
        );
        let failed = checkpoints::select(temp.path(), 1, None).unwrap();
        assert!(matches!(failed.publication, Publication::Failed { .. }));
        assert_eq!(failed.created_at, staged.created_at);
        assert_eq!(failed.checkpoint, Some(a));
        let committed = checkpoints::select(temp.path(), 2, None).unwrap();
        assert!(matches!(committed.publication, Publication::Committed));
        assert_eq!(committed.checkpoint, Some(b));
        let json = serde_json::to_value(committed).unwrap();
        assert!(json.get("histories").is_none());
        assert!(json.get("files").is_none());
        assert!(
            temp.path()
                .join("continuation/staging/session-1/package.json")
                .exists()
        );
    }

    #[tokio::test]
    async fn inspection_records_uncertainty_then_a_query_resolves_it() {
        let temp = tempfile::tempdir().unwrap();
        let syncs = Arc::new(Syncs::default());
        let storage = syncs.storage(temp.path());
        let first = package("session-1");
        let checkpoint = Checkpoint::for_package("session".into(), 1, None, &first);
        storage.stage("session-1", first.clone()).await.unwrap();
        *syncs.failing.lock().unwrap() = Some(temp.path().to_path_buf());
        assert!(storage.publish(&checkpoint, first).await.is_err());
        let uncertain = checkpoints::select(temp.path(), 1, None).unwrap();
        assert!(matches!(
            uncertain.publication,
            Publication::Uncertain { .. }
        ));
        syncs.failing.lock().unwrap().take();
        assert!(storage.acknowledged(&checkpoint).await.unwrap());
        let committed = checkpoints::select(temp.path(), 1, None).unwrap();
        assert!(matches!(committed.publication, Publication::Committed));
        assert_eq!(committed.created_at, uncertain.created_at);
    }

    #[tokio::test]
    async fn writable_session_directory_refuses_preservation() {
        let temp = tempfile::tempdir().unwrap();
        let storage = DirectoryStorage::new(temp.path()).exposed_to_agent(true);
        let error = storage.stage("session-1", package("session-1")).await.unwrap_err();
        assert!(error.contains("agent-writable mount"), "{error}");
        assert!(!temp.path().join("continuation").exists());
    }

    #[tokio::test]
    async fn directory_adapter_keeps_both_cuts_but_only_the_newest_is_latest() {
        let temp = tempfile::tempdir().unwrap();
        let storage = DirectoryStorage::new(temp.path());
        let first = package("session-1");
        let second = package("session-2");
        let a = Checkpoint::for_package("session".into(), 1, None, &first);
        let b = Checkpoint::for_package("session".into(), 2, None, &second);
        storage.stage("session-1", first.clone()).await.unwrap();
        let mut changed = serde_json::to_value(&first).unwrap();
        changed["manifest"]["obligations"] = serde_json::json!({"different": true});
        assert!(storage.stage("session-1", serde_json::from_value(changed).unwrap())
            .await.unwrap_err().contains("different bytes"));
        storage.stage("session-2", second.clone()).await.unwrap();
        assert!(!storage.acknowledged(&a).await.unwrap());
        assert_eq!(storage.publish(&a, first.clone()).await.unwrap(), PublishAnswer::Acknowledged);
        assert_eq!(storage.publish(&b, second).await.unwrap(), PublishAnswer::Acknowledged);
        assert_eq!(storage.publish(&a, first).await.unwrap(), PublishAnswer::Refused);
        assert!(matches!(
            checkpoints::select(temp.path(), 1, None).unwrap().publication,
            Publication::Committed
        ));
        assert!(storage.acknowledged(&a).await.unwrap());
        assert!(storage.acknowledged(&b).await.unwrap());
        assert_eq!(latest(&temp.path().join("continuation")).unwrap(), Some(b));
        assert!(temp.path().join("continuation/1/package.json").exists());
        assert!(temp.path().join("continuation/2/package.json").exists());
    }
    #[tokio::test]
    async fn resume_reads_only_a_matching_published_checkpoint() {
        let old = tempfile::tempdir().unwrap();
        let store = DirectoryStorage::new(old.path());
        let mut value = serde_json::to_value(package("session-1")).unwrap();
        value["histories"] = serde_json::json!({"primary": {
            "format": "outrig.conversation", "version": 1, "turns": []
        }});
        let saved: Package = serde_json::from_value(value).unwrap();
        let checkpoint = Checkpoint::for_package("session".into(), 1, None, &saved);
        store.stage("session-1", saved.clone()).await.unwrap();
        store.publish(&checkpoint, saved.clone()).await.unwrap();
        let directory = old.path().join("continuation/1");
        let loaded = resume_package(&directory).unwrap();
        assert_eq!(loaded.0, checkpoint);
        assert_eq!(loaded.1.manifest().identity, "session-1");
        let fresh = tempfile::tempdir().unwrap();
        let resumed = DirectoryStorage::new(fresh.path()).with_resume(Some(loaded));
        assert!(resumed.read("session-1").await.unwrap().is_some());
        assert!(!fresh.path().join("continuation").exists());
        fs::write(
            directory.join("package.json"),
            serde_json::to_vec(&package("other-1")).unwrap(),
        )
        .unwrap();
        let error = resume_package(&directory).unwrap_err();
        assert!(error.contains("does not match"), "{error}");
        assert!(error.contains(&directory.display().to_string()), "{error}");
        let error = resume_package(fresh.path()).unwrap_err();
        assert!(error.contains("checkpoint"), "{error}");
    }
    #[tokio::test]
    async fn directory_wire_survives_160_generations_and_legacy_package_digests() {
        let temp = tempfile::tempdir().unwrap();
        let mut previous: Option<Checkpoint> = None;
        for generation in 0..=160 {
            let session = format!("generation-{generation}");
            let id = format!("{session}-1");
            let directory = temp.path().join(&session);
            fs::create_dir(&directory).unwrap();
            let store = DirectoryStorage::new(&directory);
            let mut value = serde_json::to_value(package(&id)).unwrap();
            value["histories"] = serde_json::json!({"primary": {
                "format": "outrig.conversation", "version": 1, "turns": []
            }});
            value["manifest"]["obligations"]["resumed_from"] =
                serde_json::to_value(&previous).unwrap();
            // Seed a shallow pre-flat package. Its opaque obligations must retain the
            // original nested shape, rather than silently changing its digest.
            if generation == 2 {
                let parent = value["manifest"]["obligations"]["resumed_from"]
                    .as_object_mut().unwrap();
                let mut ancestor = parent["resumed_from"][0].clone();
                ancestor["resumed_from"] = serde_json::Value::Null;
                parent.insert("resumed_from".into(), ancestor);
            }
            let saved: Package = serde_json::from_value(value).unwrap();
            let checkpoint = Checkpoint::for_package(session, 1,
                previous.clone().map(Box::new), &saved);
            store.stage(&id, saved.clone()).await.unwrap();
            assert_eq!(store.publish(&checkpoint, saved.clone()).await.unwrap(),
                PublishAnswer::Acknowledged);
            let published = directory.join("continuation/1");
            if generation == 2 {
                // Metadata from old adapters was nested too. Independently replace its
                // parent array with the legacy object and exercise the real file reader.
                let mut metadata = serde_json::to_value(&checkpoint).unwrap();
                let entries = metadata["resumed_from"].as_array().unwrap();
                let mut parent = serde_json::Value::Null;
                for entry in entries.iter().rev() {
                    let mut entry = entry.clone();
                    entry["resumed_from"] = parent;
                    parent = entry;
                }
                metadata["resumed_from"] = parent;
                fs::write(published.join("checkpoint.json"),
                    serde_json::to_vec(&metadata).unwrap()).unwrap();
            }
            let (restored, loaded) = resume_package(&published).unwrap();
            assert_eq!(restored, checkpoint);
            assert_eq!(serde_json::to_vec(&loaded).unwrap(), serde_json::to_vec(&saved).unwrap());
            assert!(store.acknowledged(&checkpoint).await.unwrap());
            assert_eq!(latest(&directory.join("continuation")).unwrap(), Some(checkpoint.clone()));
            if let Some(previous) = previous.as_ref() {
                assert!(restored.follows(previous));
            }
            previous = Some(restored);
        }
    }

}
