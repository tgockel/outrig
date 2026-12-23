//! A Default primary-view sidecar can run offline without a resolver file.
//! Needs podman, the embedded launcher, and rustc with the host-architecture musl target.
//! The containers.conf override is confined to a subprocess, never the test host.
#![cfg(feature = "e2e")]

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use outrig::{LaunchSpec, NetworkMode, Outrig, SidecarSpec, SidecarView};

const TEST: &str = "a_no_network_static_primary_view_sidecar_needs_no_resolver";
const IMAGE: &str = "OUTRIG_TEST_OFFLINE_VIEW_IMAGE_PREFIX";
const PRIMARY_RESOLVER: &str = "nameserver 192.0.2.53\nsearch primary.invalid\n";
const SIDECAR_RESOLVER: &str = "nameserver 192.0.2.54\nsearch sidecar.invalid\n";

// No runtime files, dynamic loader, crates, or network are needed by this
// fixture. Its deliberately small protocol accepts only our numeric-id calls.
const SERVER: &str = r##"
use std::io::{self, BufRead, Write};
fn main() {
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let Some((_, tail)) = line.split_once("\"id\"") else { continue };
        let id: String = tail.trim_start().strip_prefix(':').unwrap().trim_start()
            .chars().take_while(char::is_ascii_digit).collect();
        assert!(!id.is_empty());
        let result = if line.contains("\"initialize\"") {
            r#"{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"offline","version":"1"}}"#.to_string()
        } else if line.contains("\"tools/list\"") {
            r#"{"tools":[{"name":"resolver","inputSchema":{"type":"object"}}]}"#.to_string()
        } else if line.contains("\"tools/call\"") {
            let state = match std::fs::read("/etc/resolv.conf") {
                Ok(bytes) if bytes.is_empty() => "empty",
                Ok(bytes) => {
                    assert_eq!(bytes, __SIDECAR_RESOLVER__.as_bytes(), "inherited the primary's resolver");
                    "sidecar"
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => "absent",
                Err(error) => panic!("read resolver: {error}"),
            };
            format!(r#"{{"content":[{{"type":"text","text":"{state}"}}]}}"#)
        } else { "{}".into() };
        println!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}");
        io::stdout().flush().unwrap();
    }
}
"##;

#[tokio::test]
async fn a_no_network_static_primary_view_sidecar_needs_no_resolver() {
    common::init_tracing();
    if let Ok(image_prefix) = std::env::var(IMAGE) {
        for (sidecar_present, present) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let image = format!("{image_prefix}-{sidecar_present}:latest");
            let logs = tempfile::tempdir().unwrap();
            let id = format!(
                "offline-view-{}-{sidecar_present}-{present}",
                std::process::id()
            );
            let primary = format!("outrig-{id}");
            let sidecar = format!("{primary}-offline");
            let spec = LaunchSpec::from_image(common::ALPINE, BTreeMap::new(), logs.path().into())
                .with_session_id(&id);
            let mut session = Outrig::launch(&spec).await.unwrap();
            assert_network_none(&primary);
            // No engine-generated resolver mount exists under netns=none, so
            // the primary can genuinely lack this path or carry its own file.
            common::root_stdout(&primary, &["rm", "-f", "/etc/resolv.conf"]);
            if present {
                common::root_stdout(
                    &primary,
                    &[
                        "sh",
                        "-c",
                        "printf '%s' \"$1\" > /etc/resolv.conf",
                        "sh",
                        PRIMARY_RESOLVER,
                    ],
                );
            }
            session
                .add_sidecar(
                    SidecarSpec::from_image("offline", &image)
                        .with_view(SidecarView::Primary)
                        .with_network_mode(NetworkMode::Default)
                        .with_entrypoint_server("offline", Vec::<String>::new()),
                )
                .await
                .expect("start a static scratch MCP server independently of resolver presence");
            assert_network_none(&sidecar);
            let result = session
                .call_tool("offline", "resolver", serde_json::json!({}))
                .await
                .unwrap();
            assert!(!result.is_error);
            assert_eq!(
                result.render_text(),
                match (sidecar_present, present) {
                    (_, false) => "absent",
                    (false, true) => "empty",
                    (true, true) => "sidecar",
                },
                "sidecar resolver present={sidecar_present}, primary resolver present={present}"
            );
            if present {
                assert_eq!(
                    common::root_stdout(&primary, &["cat", "/etc/resolv.conf"]),
                    PRIMARY_RESOLVER
                );
            } else {
                common::root_stdout(&primary, &["sh", "-c", "test ! -e /etc/resolv.conf"]);
            }
            assert!(
                !logs.path().join("network.jsonl").exists(),
                "Default stays unintercepted"
            );
            session.shutdown().await.unwrap();
        }
        return;
    }

    common::pull_alpine();
    let context = tempfile::tempdir().unwrap();
    let source = context.path().join("server.rs");
    let payload = context.path().join("server");
    std::fs::write(
        &source,
        SERVER.replace("__SIDECAR_RESOLVER__", &format!("{SIDECAR_RESOLVER:?}")),
    )
    .unwrap();
    common::run_capture(
        Command::new("rustc")
            .args(["--edition=2024", "-C", "linker=rust-lld", "--target"])
            .arg(format!("{}-unknown-linux-musl", std::env::consts::ARCH))
            .arg(&source)
            .arg("-o")
            .arg(&payload),
    );
    assert_static(&std::fs::read(&payload).unwrap());
    std::fs::set_permissions(&payload, std::fs::Permissions::from_mode(0o755)).unwrap();
    let resolver = context.path().join("resolver");
    std::fs::write(&resolver, SIDECAR_RESOLVER).unwrap();
    std::fs::set_permissions(&resolver, std::fs::Permissions::from_mode(0o644)).unwrap();
    let image_prefix = format!("localhost/outrig-offline-static-{}", std::process::id());
    for present in [false, true] {
        let resolver = if present {
            "COPY resolver /etc/resolv.conf\n"
        } else {
            ""
        };
        std::fs::write(
            context.path().join("Dockerfile"),
            format!("FROM scratch\nCOPY server /server\n{resolver}ENTRYPOINT [\"/server\"]\n"),
        )
        .unwrap();
        common::run_capture(
            Command::new("podman")
                .args(["build", "-t", &format!("{image_prefix}-{present}:latest")])
                .arg(context.path()),
        );
    }
    let config = context.path().join("containers.conf");
    std::fs::write(&config, "[containers]\nnetns = \"none\"\n").unwrap();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env(IMAGE, &image_prefix)
        .env("CONTAINERS_CONF_OVERRIDE", config)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

fn assert_network_none(name: &str) {
    let output = common::run_capture(Command::new("podman").args([
        "inspect",
        "--format",
        "{{.HostConfig.NetworkMode}}",
        name,
    ]));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "none");
}

/// Prove that the launcher takes its static (no rootfs graft) branch.
fn assert_static(bytes: &[u8]) {
    assert_eq!(&bytes[..6], b"\x7fELF\x02\x01");
    let offset = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
    let size = u16::from_le_bytes(bytes[54..56].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(bytes[56..58].try_into().unwrap()) as usize;
    for index in 0..count {
        let header = offset + size * index;
        assert_ne!(
            u32::from_le_bytes(bytes[header..header + 4].try_into().unwrap()),
            3,
            "the fixture must have no PT_INTERP"
        );
    }
}
