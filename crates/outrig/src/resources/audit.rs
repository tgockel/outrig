//! Mandatory resource audit, independent of best-effort event subscribers.
use std::fs::File;
use std::io::{self, Write};
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub(super) struct Record {
    pub(super) schema: u32,
    pub(super) sequence: u64,
    pub(super) timestamp: String,
    pub(super) session: String,
    pub(super) request_id: u64,
    pub(super) requester_class: &'static str,
    pub(super) requester_identity: String,
    pub(super) identity_is_claimed: bool,
    pub(super) slot: Option<String>,
    pub(super) source_id: Option<u64>,
    pub(super) requested_path: Option<String>,
    pub(super) admitted_identity: Option<(u64, u64)>,
    pub(super) operation: &'static str,
    pub(super) revision: u64,
    pub(super) outcome: &'static str,
    pub(super) reason: Option<String>,
}

pub(super) trait Audit: Send {
    fn persist(&mut self, record: &Record) -> io::Result<()>;
}

// The cap includes JSON escaping, truncation metadata, and the JSONL terminator.
const MAX_RECORD_BYTES: usize = 32 * 1024;

fn serialize_record(record: &Record) -> io::Result<Vec<u8>> {
    let mut value = serde_json::to_value(record)?;
    let mut bytes = serde_json::to_vec(&value)?;
    let mut truncated_fields = Vec::new();
    // Preserve attribution and state whenever possible: shorten diagnostic text before
    // paths, and paths before other textual identifiers. Nontext fields are never changed.
    // The remaining strings are also bounded, so even an oversized session identifier
    // cannot turn a refusal into a permanent audit failure.
    for field in [
        "reason",
        "requested_path",
        "slot",
        "requester_identity",
        "session",
        "timestamp",
        "requester_class",
        "operation",
        "outcome",
    ] {
        let mut marked = false;
        while bytes.len() >= MAX_RECORD_BYTES {
            let Some(text) = value[field].as_str().filter(|text| !text.is_empty()) else {
                break;
            };
            // Retain a UTF-8 prefix. Re-serialize the complete object after each cut:
            // character counts alone miss six-byte control-character escapes, and
            // adding the metadata itself consumes part of the line budget.
            let mut end = text.len() / 2;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            value[field] = serde_json::Value::String(text[..end].to_owned());
            if !marked {
                truncated_fields.push(field);
                value["truncated_fields"] = serde_json::to_value(&truncated_fields)?;
                marked = true;
            }
            bytes = serde_json::to_vec(&value)?;
        }
        if bytes.len() < MAX_RECORD_BYTES {
            bytes.push(b'\n');
            return Ok(bytes);
        }
    }
    // With the fixed Record schema, empty strings plus the numeric/bool/optional
    // fields and all truncation markers occupy far less than the budget.
    Err(io::Error::other(
        "resource audit nontext fields exceed the record budget",
    ))
}

type WriteRequest = (Vec<u8>, SyncSender<io::Result<()>>);

pub(super) struct Writer {
    sender: SyncSender<WriteRequest>,
    failed: bool,
}

impl Writer {
    pub(super) fn new(mut file: File, parent: File) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<WriteRequest>(1);
        std::thread::Builder::new()
            .name("resource-audit".into())
            .spawn(move || {
                // A stuck filesystem cannot hold up control or revocation: the caller has a
                // finite budget and permanently closes mutation admission on timeout.
                for (bytes, answer) in receiver {
                    let result = file
                        .write_all(&bytes)
                        .and_then(|()| file.sync_all())
                        .and_then(|()| parent.sync_all());
                    let failed = result.is_err();
                    let _ = answer.send(result);
                    if failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            sender,
            failed: false,
        })
    }
}

impl Audit for Writer {
    fn persist(&mut self, record: &Record) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other(
                "resource audit is disabled after a write failure",
            ));
        }
        let result = (|| {
            let bytes = serialize_record(record)?;
            let (answer, receiver) = mpsc::sync_channel(1);
            self.sender
                .try_send((bytes, answer))
                .map_err(io::Error::other)?;
            receiver
                .recv_timeout(Duration::from_secs(5))
                .map_err(io::Error::other)?
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn record() -> Record {
        Record {
            schema: 1,
            sequence: 17,
            timestamp: "2026-07-09T00:00:00Z".into(),
            session: "session-1".into(),
            request_id: 42,
            requester_class: "agent",
            requester_identity: "claimed-agent".into(),
            identity_is_claimed: true,
            slot: Some("documents".into()),
            source_id: Some(9),
            requested_path: Some("/documents/source".into()),
            admitted_identity: Some((12, 34)),
            operation: "add",
            revision: 5,
            outcome: "refused",
            reason: Some("source refused".into()),
        }
    }

    fn decode(bytes: &[u8]) -> Value {
        assert!(bytes.len() <= MAX_RECORD_BYTES);
        assert_eq!(bytes.last(), Some(&b'\n'));
        assert_eq!(bytes.iter().filter(|&&byte| byte == b'\n').count(), 1);
        serde_json::from_slice(bytes).unwrap()
    }

    #[test]
    fn ordinary_record_is_unchanged() {
        let record = record();
        let value = decode(&serialize_record(&record).unwrap());
        assert_eq!(value, serde_json::to_value(&record).unwrap());
    }

    #[test]
    fn escaped_refusal_is_durable_and_does_not_disable_later_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let mut writer = Writer::new(
            File::create(&path).unwrap(),
            File::open(dir.path()).unwrap(),
        )
        .unwrap();
        let mut refusal = record();
        // Legal UTF-8 Unix path: no NUL, each component below 255 bytes, total
        // below 4096 bytes. JSON expands each control character to six bytes.
        let component = "\u{1}".repeat(250);
        refusal.requested_path = Some(format!("/{}", vec![component; 16].join("/")));
        refusal.reason = Some("\u{2}".repeat(4096));
        assert!(refusal.requested_path.as_ref().unwrap().len() <= 4096);
        assert!(serde_json::to_vec(&refusal).unwrap().len() > MAX_RECORD_BYTES);
        writer.persist(&refusal).unwrap();
        assert!(!writer.failed);

        let bytes = std::fs::read(&path).unwrap();
        let saved = decode(&bytes);
        assert_eq!(saved["truncated_fields"], json!(["reason"]));
        let prefix = saved["reason"].as_str().unwrap();
        let original = refusal.reason.as_ref().unwrap();
        assert!(!prefix.is_empty());
        assert!(prefix.len() < original.len());
        assert!(original.starts_with(prefix));
        // Attribution, source, operation, revision, outcome, and the path all survive.
        for (key, value) in serde_json::to_value(&refusal).unwrap().as_object().unwrap() {
            if key != "reason" {
                assert_eq!(&saved[key], value, "{key}");
            }
        }

        let mut next = record();
        next.sequence += 1;
        next.request_id += 1;
        next.operation = "remove";
        next.outcome = "applied";
        next.reason = None;
        writer.persist(&next).unwrap();
        assert!(!writer.failed);
        let bytes = std::fs::read(&path).unwrap();
        let lines: Vec<_> = bytes.split_inclusive(|&byte| byte == b'\n').collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(decode(lines[0]), saved);
        assert_eq!(decode(lines[1]), serde_json::to_value(&next).unwrap());
    }

    #[test]
    fn budget_includes_line_terminator_and_truncation_metadata() {
        let mut record = record();
        record.reason = Some(String::new());
        let overhead = serde_json::to_vec(&record).unwrap().len();
        record.reason = Some("x".repeat(MAX_RECORD_BYTES - overhead - 1));
        let exact = serialize_record(&record).unwrap();
        assert_eq!(exact.len(), MAX_RECORD_BYTES);
        assert_eq!(decode(&exact), serde_json::to_value(&record).unwrap());

        record.reason.as_mut().unwrap().push('x');
        assert_eq!(serde_json::to_vec(&record).unwrap().len(), MAX_RECORD_BYTES);
        let bounded = decode(&serialize_record(&record).unwrap());
        assert_eq!(bounded["truncated_fields"], json!(["reason"]));
        assert!(bounded["reason"].as_str().unwrap().len() < record.reason.unwrap().len());
    }

    #[test]
    fn oversized_unicode_text_is_bounded_and_every_cut_is_marked() {
        let mut record = record();
        let text = "\u{1}🚀\"\\\n".repeat(10_000);
        record.reason = Some(text.clone());
        record.requested_path = Some(text.clone());
        record.slot = Some(text.clone());
        record.requester_identity = text.clone();
        record.session = text;
        let saved = decode(&serialize_record(&record).unwrap());
        let marked = saved["truncated_fields"].as_array().unwrap();
        for (key, value) in serde_json::to_value(&record).unwrap().as_object().unwrap() {
            if &saved[key] != value {
                assert!(marked.contains(&json!(key)), "unmarked cut: {key}");
                assert!(
                    value
                        .as_str()
                        .unwrap()
                        .starts_with(saved[key].as_str().unwrap())
                );
            } else {
                assert!(!marked.contains(&json!(key)), "spurious cut: {key}");
            }
        }
        assert_eq!(saved["operation"], "add");
        assert_eq!(saved["outcome"], "refused");
        assert_eq!(saved["source_id"], 9);
        assert_eq!(saved["revision"], 5);
    }

    #[test]
    fn write_failure_remains_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, b"").unwrap();
        let mut writer = Writer::new(
            File::open(&path).unwrap(), // Read-only: writing must fail.
            File::open(dir.path()).unwrap(),
        )
        .unwrap();
        assert!(writer.persist(&record()).is_err());
        assert!(writer.failed);
        let error = writer.persist(&record()).unwrap_err();
        assert!(error.to_string().contains("disabled after a write failure"));
        assert!(std::fs::read(&path).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn sync_failure_remains_terminal() {
        let dir = tempfile::tempdir().unwrap();
        // /dev/null accepts writes but cannot be fsynced.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        let mut writer = Writer::new(file, File::open(dir.path()).unwrap()).unwrap();
        assert!(writer.persist(&record()).is_err());
        assert!(writer.failed);
        let error = writer.persist(&record()).unwrap_err();
        assert!(error.to_string().contains("disabled after a write failure"));
    }
}
