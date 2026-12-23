//! Private bounded request shapes, not a stable wire protocol. No requester field:
//! adapters derive that exclusively from the authenticated channel.
#![allow(dead_code)] // Consumed by the controller task, not the contract-only launch.
use serde::Deserialize;
use std::path::PathBuf;

const MAX_FRAME_BYTES: usize = 16 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    View {},
    Add { name: String, path: PathBuf },
    Remove { source_id: u64 },
}

pub(super) fn decode(bytes: &[u8]) -> Result<Request, String> {
    // The transport must enforce this bound before allocating a complete frame too.
    if bytes.len() > MAX_FRAME_BYTES {
        return Err("resource control frame exceeds 16384 bytes".into());
    }
    let request: Request = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    match &request {
        Request::Add { name, path } => {
            if name.is_empty()
                || name.len() > MAX_NAME_BYTES
                || path.as_os_str().len() > MAX_PATH_BYTES
                || !path.is_absolute()
                || path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return Err("invalid or oversized resource addition".into());
            }
        }
        Request::Remove { source_id: 0 } => return Err("invalid source ID".into()),
        _ => {}
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requests_cannot_claim_authority_and_are_bounded() {
        assert!(decode(br#"{"op":"view","requester":"human"}"#).is_err());
        assert!(decode(br#"{"op":"add","name":"docs","path":"/a","requester":"human"}"#).is_err());
        assert!(decode(br#"{"op":"view"}"#).is_ok());
        assert!(decode(br#"{"op":"remove","source_id":1}"#).is_ok());
        assert!(decode(br#"{"op":"add","name":"docs","path":"/a/../b"}"#).is_err());
        assert!(decode(&vec![b' '; MAX_FRAME_BYTES + 1]).is_err());
        let long = serde_json::json!({"op":"add", "name":"docs", "path":format!("/{}", "x".repeat(MAX_PATH_BYTES))});
        assert!(decode(&serde_json::to_vec(&long).unwrap()).is_err());
    }
}
