//! Same-filesystem, monotonic directory checkpoint adapter for `run-new`.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use outrig::harness::{Checkpoint, Package, PublishAnswer, Storage, StorageFuture};

/// Makes a directory's entries durable: a name created in a directory survives a crash, on
/// every filesystem, only once that directory itself is synced.
type SyncDir = dyn Fn(&Path) -> std::io::Result<()> + Send + Sync;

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

fn stage(root: &Path, id: &str, package: &Package, sync_dir: &SyncDir) -> Result<(), String> {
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

impl Storage for DirectoryStorage {
    fn stage<'a>(&'a self, id: &'a str, package: Package) -> StorageFuture<'a, ()> {
        if self.exposed_to_agent {
            return Box::pin(async { Err("session directory overlaps an agent-writable mount; checkpoint storage cannot be protected there".into()) });
        }
        let root = self.root.clone();
        let id = id.to_string();
        let sync_dir = Arc::clone(&self.sync_dir);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || stage(&root, &id, &package, &*sync_dir))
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
            publish(&root, &checkpoint, &package, &*sync_dir)
        }).await.map_err(|e| e.to_string())? })
    }
    fn acknowledged<'a>(&'a self, checkpoint: &'a Checkpoint) -> StorageFuture<'a, bool> {
        let root = self.root.clone();
        let checkpoint = checkpoint.clone();
        let sync_dir = Arc::clone(&self.sync_dir);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || acknowledged(&root, &checkpoint, &*sync_dir))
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
