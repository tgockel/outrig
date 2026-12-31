//! Host-program mount capture callbacks, using the session's owner callback routing.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;

use crate::harness::{
    MountCapture, MountCaptureRequest, SnapshotEntry, SnapshotGuarantee, StorageFuture,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    pub(super) mount: PathBuf,
    pub(super) guarantee: SnapshotGuarantee,
}

pub(super) struct Adapter(pub(super) Arc<super::storage::Adapter>);

impl MountCapture for Adapter {
    fn capture(
        &self,
        request: MountCaptureRequest,
    ) -> StorageFuture<'_, BTreeMap<PathBuf, SnapshotEntry>> {
        Box::pin(async move {
            let value = self.0.request(json!({"t": "mount_capture.call", "request": {
                "mount": request.mount, "host": request.host, "paths": request.paths,
                "max_bytes": request.max_bytes,
                "timeout": request.deadline.saturating_duration_since(std::time::Instant::now()).as_secs_f64(),
            }})).await?;
            // One string per file, not a JSON node per byte. Decode away from the owner
            // session's event loop; only owned data crosses into the worker.
            tokio::task::spawn_blocking(move || {
                decode_snapshot(value, request.max_bytes, request.deadline)
            })
            .await
            .map_err(|e| e.to_string())?
        })
    }
}

fn decode_snapshot(
    value: serde_json::Value,
    max_bytes: u64,
    deadline: std::time::Instant,
) -> Result<BTreeMap<PathBuf, SnapshotEntry>, String> {
    let files: BTreeMap<PathBuf, Option<String>> =
        serde_json::from_value(value).map_err(|e| format!("invalid owner snapshot: {e}"))?;
    if files.len() > 10_000 {
        return Err("adapter snapshot exceeds capture entry bound".into());
    }
    let mut remaining = max_bytes;
    let mut snapshot = BTreeMap::new();
    for (path, encoded) in files {
        if std::time::Instant::now() >= deadline {
            return Err("capture deadline expired during owner snapshot decoding".into());
        }
        let entry = match encoded {
            None => SnapshotEntry::Directory,
            Some(encoded) => {
                // STANDARD requires padding. Bound decoded allocation before decoding, then
                // let the decoder reject malformed padding, alphabet and trailing bits.
                if encoded.len() % 4 != 0 {
                    return Err("invalid owner snapshot base64 length".into());
                }
                let padding = if encoded.ends_with("==") {
                    2
                } else {
                    usize::from(encoded.ends_with('='))
                };
                let size = (encoded.len() / 4 * 3)
                    .checked_sub(padding)
                    .ok_or("invalid owner snapshot base64 padding")?;
                remaining = remaining
                    .checked_sub(size as u64)
                    .ok_or("adapter snapshot exceeds capture byte budget")?;
                let bytes = STANDARD
                    .decode(encoded)
                    .map_err(|e| format!("invalid owner snapshot base64: {e}"))?;
                SnapshotEntry::File(bytes)
            }
        };
        snapshot.insert(path, entry);
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn mount_capture_base64_decoding_checks_types_padding_and_decoded_byte_budget() {
        let end = Instant::now() + Duration::from_secs(10);
        let value = json!({"/directory": null, "/empty": "", "/one": "/w==", "/two": "/+4="});
        let decoded = decode_snapshot(value.clone(), 3, end).unwrap();
        assert_eq!(
            decoded[&PathBuf::from("/directory")],
            SnapshotEntry::Directory
        );
        assert_eq!(
            decoded[&PathBuf::from("/empty")],
            SnapshotEntry::File(vec![])
        );
        assert_eq!(
            decoded[&PathBuf::from("/one")],
            SnapshotEntry::File(vec![255])
        );
        assert_eq!(
            decoded[&PathBuf::from("/two")],
            SnapshotEntry::File(vec![255, 238])
        );
        assert!(
            decode_snapshot(value, 2, end)
                .unwrap_err()
                .contains("byte budget")
        );
        for invalid in [
            json!([255]),
            json!(42),
            json!("/w="),
            json!("===="),
            json!("AA?="),
            json!("AB=="),
        ] {
            assert!(decode_snapshot(json!({"/file": invalid}), 10, end).is_err());
        }
        let mut oversized = serde_json::Map::new();
        for n in 0..10_001 {
            oversized.insert(format!("/{n}"), serde_json::Value::Null);
        }
        assert!(
            decode_snapshot(oversized.into(), 0, end)
                .unwrap_err()
                .contains("entry bound")
        );
        assert!(
            decode_snapshot(json!({"/file": ""}), 0, Instant::now())
                .unwrap_err()
                .contains("deadline")
        );
    }
}
