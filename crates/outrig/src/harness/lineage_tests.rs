//! A real save/resume chain through an owner's serialized storage boundary.

use super::*;
use crate::agent::mock_http::{self, MODEL};
use crate::harness::{DEFAULT_DRAIN, SessionBuilder};
use crate::python::testing::within;
use std::sync::Mutex;

#[derive(Default)]
struct WireStorage {
    packages: Mutex<BTreeMap<String, Vec<u8>>>,
    publication: MemoryStorage,
}

impl Storage for WireStorage {
    fn stage<'a>(&'a self, identity: &'a str, package: Package) -> StorageFuture<'a, ()> {
        Box::pin(async move {
            let bytes = serde_json::to_vec(&package).map_err(|e| e.to_string())?;
            let restored = serde_json::from_reader(bytes.as_slice()).map_err(|e| e.to_string())?;
            self.publication.stage(identity, restored).await?;
            self.packages.lock().unwrap().insert(identity.into(), bytes);
            Ok(())
        })
    }

    fn read<'a>(&'a self, identity: &'a str) -> StorageFuture<'a, Option<Package>> {
        Box::pin(async move {
            self.packages
                .lock()
                .unwrap()
                .get(identity)
                .map(|bytes| serde_json::from_reader(bytes.as_slice()).map_err(|e| e.to_string()))
                .transpose()
        })
    }

    fn publish<'a>(
        &'a self,
        checkpoint: &'a Checkpoint,
        package: Package,
    ) -> StorageFuture<'a, PublishAnswer> {
        Box::pin(async move {
            let bytes = serde_json::to_vec(checkpoint).unwrap();
            let restored = serde_json::from_reader(bytes.as_slice()).unwrap();
            self.publication.publish(&restored, package).await
        })
    }
}

#[tokio::test]
async fn serialized_owner_storage_survives_160_real_resume_save_generations() {
    let (addr, _requests) = mock_http::start(vec![]).await;
    let config = crate::config::Config::load_from_str(&format!(
        r#"
default-model = "mock"
[providers.mock]
style = "messages"
base-url = "http://{addr}"
api-key = "${{OUTRIG_TEST_LINEAGE_KEY}}"
[models.mock]
provider = "mock"
identifier = "{MODEL}"
"#
    ))
    .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let storage = Arc::new(WireStorage::default());
    let mut previous: Option<Checkpoint> = None;
    let mut first = None;
    for generation in 0..=160 {
        let mut builder = SessionBuilder::new(config.clone(), None, None)
            .secrets(|_: &str| Some("test".into()))
            .host_workspace(workspace.path())
            .host_no_children()
            .host_id(format!("generation-{generation}"))
            .storage(storage.clone());
        if let Some(checkpoint) = previous.as_ref() {
            builder = builder.resume(checkpoint.clone(), Default::default());
        }
        let session = within(builder.start_on_host()).await.unwrap();
        let saved = within(session.save(SaveOptions {
            preparation: None,
            barrier: Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        assert!(saved.staged, "generation {generation}: {saved:?}");
        assert!(matches!(
            saved.publication.unwrap().outcome().await,
            PublicationOutcome::Committed { .. }
        ));
        let checkpoint = saved.checkpoint.unwrap();
        if let Some(previous) = previous.as_ref() {
            assert!(checkpoint.follows(previous));
            assert!(checkpoint.follows(first.as_ref().unwrap()));
        } else {
            first = Some(checkpoint.clone());
        }
        let package = storage
            .read(saved.identity.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
        package.validate_resume().unwrap();
        assert_eq!(
            Checkpoint::for_package(
                checkpoint.session.clone(),
                checkpoint.sequence,
                checkpoint.resumed_from.clone(),
                &package
            ),
            checkpoint
        );
        // Owner response metadata traverses the ordinary JSON reader too, not just Value.
        let wire = serde_json::to_vec(&checkpoint).unwrap();
        previous = Some(serde_json::from_reader(wire.as_slice()).unwrap());
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}
