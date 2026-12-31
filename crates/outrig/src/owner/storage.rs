//! Owner protocol requests for an application's storage adapter.
use super::connection::Out;
use crate::harness::{Checkpoint, Package, PublishAnswer, Storage, StorageFuture};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

pub(super) struct Adapter {
    handle: u64,
    out: Out,
    next: AtomicU64,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
}
impl Adapter {
    pub(super) fn new(handle: u64, out: Out) -> Arc<Self> {
        Arc::new(Self {
            handle,
            out,
            next: AtomicU64::new(0),
            waiting: Mutex::default(),
        })
    }
    pub(super) fn answer(&self, mut line: Value) {
        if let Some(call) = line["call"].as_u64()
            && let Some(waiter) = self
                .waiting
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&call)
        {
            let answer = match line["error"].as_str() {
                Some(why) => Err(why.to_string()),
                None => Ok(line["value"].take()),
            };
            let _ = waiter.send(answer);
        }
    }
    async fn call(
        &self,
        method: &str,
        identity: &str,
        package: Option<Package>,
        checkpoint: Option<&Checkpoint>,
    ) -> Result<Value, String> {
        if let Some(package) = &package {
            // Leave ample room for both envelopes. Python additionally checks the exact
            // worst-case compact read reply before invoking the owner's stage method.
            check_package_size(package, (1 << 28) - (64 << 10))?;
        }
        self.request(
            json!({"t": "storage.call", "method": method, "identity": identity,
            "package": package, "checkpoint": checkpoint}),
        )
        .await
    }

    /// Storage and mount capture share session routing and a unique callback id space.
    pub(super) async fn request(&self, mut frame: Value) -> Result<Value, String> {
        let call = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(call, tx);
        struct Pending<'a>(&'a Adapter, u64);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                self.0
                    .waiting
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.1);
            }
        }
        let _pending = Pending(self, call);
        // Once admitted, the writer owns the entire frame through its newline. Dropping
        // this call (deadline, cancellation, close) may abandon the wait, not a partial
        // write on the shared owner stream.
        let out = self.out.clone();
        frame["session"] = json!(self.handle);
        frame["call"] = json!(call);
        let writer = tokio::spawn(async move { out.send(frame).await });
        if !matches!(writer.await, Ok(true)) {
            return Err("the owner connection ended during the owner callback".into());
        }
        tokio::select! {
            _ = self.out.gone().cancelled() => Err("the owner connection ended during the owner callback".into()),
            answer = rx => answer.map_err(|e| e.to_string())?,
        }
    }
}
impl Storage for Adapter {
    fn stage<'a>(&'a self, identity: &'a str, package: Package) -> StorageFuture<'a, ()> {
        Box::pin(async move {
            self.call("stage", identity, Some(package), None)
                .await
                .map(|_| ())
        })
    }
    fn read<'a>(&'a self, identity: &'a str) -> StorageFuture<'a, Option<Package>> {
        Box::pin(async move {
            let value = self.call("read", identity, None, None).await?;
            serde_json::from_value(value).map_err(|e| e.to_string())
        })
    }
    fn publish<'a>(
        &'a self,
        checkpoint: &'a Checkpoint,
        package: Package,
    ) -> StorageFuture<'a, PublishAnswer> {
        Box::pin(async move {
            let identity = package.manifest().identity.clone();
            let value = self
                .call("publish", &identity, Some(package), Some(checkpoint))
                .await?;
            match value {
                Value::Bool(true) => Ok(PublishAnswer::Acknowledged),
                Value::Bool(false) => Ok(PublishAnswer::Refused),
                other => serde_json::from_value(other).map_err(|e| e.to_string()),
            }
        })
    }
    fn acknowledged<'a>(&'a self, checkpoint: &'a Checkpoint) -> StorageFuture<'a, bool> {
        Box::pin(async move {
            let identity = format!("{}-{}", checkpoint.session, checkpoint.sequence);
            let value = self
                .call("acknowledged", &identity, None, Some(checkpoint))
                .await?;
            value
                .as_bool()
                .ok_or_else(|| "acknowledged must answer true or false".into())
        })
    }
}

fn check_package_size(package: &Package, limit: usize) -> Result<(), String> {
    struct Bounded {
        remaining: usize,
    }
    impl std::io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.remaining {
                return Err(std::io::Error::other(
                    "package exceeds the owner storage transport limit",
                ));
            }
            self.remaining -= bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Bounded { remaining: limit }, package).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn storage_preflight_refuses_an_oversized_wire_package() {
        let package: Package = serde_json::from_value(json!({
            "manifest": {"version": 1, "identity": "test", "sequence": 0,
                "designation": crate::harness::Designation::default(), "files": [],
                "unsupported": [], "quiesced": [], "uncontrolled": [], "obligations": {},
                "dispositions": [], "uncertainty": []},
            "histories": {}, "files": {"/file": vec![255; 1024]}
        }))
        .unwrap();
        assert!(check_package_size(&package, 4096).is_ok());
        assert!(
            check_package_size(&package, 128)
                .unwrap_err()
                .contains("transport limit")
        );
    }
}
