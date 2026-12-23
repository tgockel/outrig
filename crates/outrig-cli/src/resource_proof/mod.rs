//! Opt-in experiment, not the resource implementation. See scripts/resource-proof/README.md.
//! No ordinary command reaches this module, even in a proof-enabled build.

mod daemon;

use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
const MAX_FRAME: u64 = 4096;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    version: u32,
    nonce: String,
    op: String,
}

fn read_frame(reader: &mut impl BufRead, nonce: &str) -> anyhow::Result<Option<Frame>> {
    let mut bytes = Vec::new();
    reader.take(MAX_FRAME + 1).read_until(b'\n', &mut bytes)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    ensure!(
        bytes.len() <= MAX_FRAME as usize && bytes.last() == Some(&b'\n'),
        "invalid frame size or missing newline"
    );
    let frame: Frame = serde_json::from_slice(&bytes)?;
    ensure!(
        frame.version == VERSION,
        "resource proof protocol version mismatch"
    );
    ensure!(
        frame.nonce == nonce,
        "resource proof session nonce mismatch"
    );
    Ok(Some(frame))
}

fn reply(nonce: &str, op: &str) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(
        &mut out,
        &serde_json::json!({
            "version": VERSION, "nonce": nonce, "op": op, "pid": std::process::id(),
        }),
    )?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

pub(super) fn dispatch() -> Option<ExitCode> {
    let args: Vec<_> = std::env::args_os().collect();
    let mode = args.get(1)?.to_str()?;
    let argc = match mode {
        "__resource-proof-daemon" => 7,
        "__resource-proof-session" => 8,
        _ => return None,
    };
    let result = (|| {
        ensure!(
            args.len() == argc,
            "invalid internal proof entry point arguments"
        );
        let nonce = args[2].to_str().context("nonce is not UTF-8")?;
        ensure!(
            nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid nonce"
        );
        if mode == "__resource-proof-daemon" {
            let allow = args[5].to_str().context("allow-other is not UTF-8")?;
            ensure!(
                matches!(allow, "owner" | "other"),
                "expected owner or other"
            );
            ensure!(args[6] == "v1", "launcher version mismatch");
            daemon::run(
                nonce,
                Path::new(&args[3]),
                Path::new(&args[4]),
                allow == "other",
            )
        } else {
            // An older proof binary must reject this argv, not start before authorization.
            ensure!(
                args[7] == "await-start",
                "missing session authorization marker"
            );
            session(
                nonce,
                Path::new(&args[3]),
                Path::new(&args[4]),
                args[5].to_str().context("image")?,
                args[6].to_str().context("sidecar image")?,
            )
        }
    })();
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("resource proof: {e:#}");
            ExitCode::FAILURE
        }
    })
}

/// A real library-owned session, with no model and no relaxed security. The proof runner knows
/// its nonce-derived name before creation, including when startup is interrupted.
fn session(
    nonce: &str,
    mount: &Path,
    logs: &Path,
    image: &str,
    sidecar: &str,
) -> anyhow::Result<()> {
    use outrig::config::{Config, MountAccess};
    use outrig::harness::{
        DEFAULT_DRAIN, McpServiceOutcome, McpServiceSpec, SessionBuilder, Verdict,
    };
    use outrig::{EmbeddedMcpPolicy, LaunchSpec, MountSpec, SidecarSpec};
    // Popen can outlive a supervisor killed before it journals our identity. Until the
    // supervisor durably records us and sends this grant, EOF means no startup at all.
    // Keep the same reader for shutdown: it may already have buffered a following stop.
    let mut input = io::BufReader::new(io::stdin());
    match read_frame(&mut input, nonce)? {
        None => return Ok(()),
        Some(frame) if frame.op == "start" => {}
        Some(_) => bail!("expected start authorization"),
    }
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let bind = || MountSpec::new(mount, "/resources/context", MountAccess::ReadOnly);
        let spec = LaunchSpec::from_image(image, Default::default(), logs.to_owned())
            .with_session_id(format!("resource-proof-{nonce}"))
            .with_embedded_mcp_policy(EmbeddedMcpPolicy::Ignore)
            .with_mount(bind());
        let session = SessionBuilder::new(Config::default(), None, None)
            .no_primary()
            .container(spec)
            .mcp(
                "reader",
                McpServiceSpec::sidecar(
                    SidecarSpec::from_image("reader", sidecar)
                        .with_mount(bind())
                        .with_entrypoint_server("reader", Vec::<String>::new()),
                ),
            )
            .start()
            .await?;
        let outcome = async {
            for (name, status) in session.mcp().outcomes() {
                ensure!(
                    matches!(status, McpServiceOutcome::Ready { .. }),
                    "{name}: {status:?}"
                );
            }
            reply(nonce, "session-ready")?;
            // The supervisor closes this private pipe to stop the session. Do not wait on a
            // Tokio stdin task: runtime destruction would wait for its blocking read.
            match read_frame(&mut input, nonce)? {
                None => Ok(()),
                Some(frame) if frame.op == "stop" => Ok(()),
                Some(_) => bail!("expected stop"),
            }
        }
        .await;
        let report = session.shutdown(DEFAULT_DRAIN).await;
        ensure!(
            report.verdict() == Verdict::Clean,
            "session cleanup: {report:?}"
        );
        outcome
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_protocol_checks_version_nonce_bounds_and_eof() {
        let frame = |version, nonce, op| {
            serde_json::to_string(&Frame { version, nonce, op }).unwrap() + "\n"
        };
        let good = frame(VERSION, "nonce".into(), "hello".into());
        assert_eq!(
            read_frame(&mut good.as_bytes(), "nonce")
                .unwrap()
                .unwrap()
                .op,
            "hello"
        );
        for bad in [
            frame(99, "nonce".into(), "hello".into()),
            frame(VERSION, "other".into(), "hello".into()),
            "x".repeat(MAX_FRAME as usize + 1),
            good.trim().into(),
        ] {
            assert!(read_frame(&mut bad.as_bytes(), "nonce").is_err());
        }
        assert!(read_frame(&mut &b""[..], "nonce").unwrap().is_none());
    }
}
