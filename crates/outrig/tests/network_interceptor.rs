//! End-to-end smoke for audit-mode network interception. Gated behind
//! `--features e2e` because it needs podman/buildah and nftables namespace
//! access. [`a_resolved_name_grants_a_hostname_allow`] and
//! [`a_lookup_sent_to_another_resolver_is_answered`] additionally need working
//! outbound DNS, since resolving through the interceptor is the whole point of
//! them. [`a_lookup_on_a_systemd_resolved_host_goes_through_its_stub`] needs a
//! host whose first resolver is systemd-resolved's stub, from systemd 253 on,
//! and skips itself on any other. The IPv6 tests need the container to have an
//! IPv6 default route, which rootless podman's pasta gives it by default.
//!
//! Run with:
//!
//! ```sh
//! cargo test --features e2e --test network_interceptor -- --nocapture
//! ```

#![cfg(feature = "e2e")]

mod common;

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::Value;

use outrig::config::{NetworkAction, NetworkPolicy};
use outrig::container::{Container, ContainerLaunchSpec};
use outrig::image::{self, ImageTag};
use outrig::network::NetworkInterceptor;

static E2E_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn write_curl_image_context(dir: &Path) {
    std::fs::write(
        dir.join("Dockerfile"),
        r#"
FROM docker.io/library/alpine:latest
RUN apk add --no-cache ca-certificates curl shadow
"#,
    )
    .expect("write Dockerfile");
}

/// A controlled datagram sender, including the errno from one sendto. A
/// client's retry loop under a deny default can flood the NFLOG buffer;
/// these tests need known packets, not a command-line client's retry policy.
fn write_udp_image_context(dir: &Path) {
    std::fs::write(
        dir.join("Dockerfile"),
        r#"
FROM docker.io/library/alpine:latest
RUN apk add --no-cache python3 shadow
"#,
    )
    .expect("write UDP fixture Dockerfile");
}

/// [`write_curl_image_context`] with `dig`, which can ask over TCP.
fn write_dig_image_context(dir: &Path) {
    std::fs::write(
        dir.join("Dockerfile"),
        r#"
FROM docker.io/library/alpine:latest
RUN apk add --no-cache ca-certificates curl shadow bind-tools
"#,
    )
    .expect("write Dockerfile");
}

async fn ensure_curl_image(context: &Path) -> ImageTag {
    let cfg = common::fixture_build_config();
    image::ensure_image(&cfg, context, false)
        .await
        .expect("ensure curl image")
        .tag
}

/// Kernel datagram observations (and DNS lookups) can precede the connection
/// a TCP test is waiting for. Their presence is not evidence it was recorded.
async fn read_tcp_audit_records(log_dir: &Path) -> Vec<Value> {
    read_audit_records_until(log_dir, |records| {
        records.iter().any(|r| r["proto"] == "tcp")
    })
    .await
}

#[tokio::test]
async fn tcp_audit_wait_does_not_finish_on_datagram_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("network.jsonl");
    let datagrams = "{\"proto\":\"icmp\"}\n{\"proto\":\"udp\"}\n";
    std::fs::write(&path, datagrams).unwrap();
    let mut waiting = Box::pin(read_tcp_audit_records(dir.path()));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    std::fs::write(&path, format!("{datagrams}{{\"proto\":\"tcp\"}}\n")).unwrap();
    let records = waiting.await;
    assert_eq!(records.len(), 3);
    assert_eq!(records[2]["proto"], "tcp");
}

/// Polls the audit log until `ready` accepts the parsed records, so tests
/// that expect records from multiple connections do not race their flush.
async fn read_audit_records_until(log_dir: &Path, ready: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let path = log_dir.join("network.jsonl");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let records: Vec<Value> = std::fs::read_to_string(&path)
            .map(|text| {
                text.lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| serde_json::from_str(line).expect("valid audit JSON"))
                    .collect()
            })
            .unwrap_or_default();
        if ready(&records) {
            return records;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for records in {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn run_capture(cmd: &mut Command) -> Output {
    let output = cmd.output().expect("spawn command");
    assert!(
        output.status.success(),
        "command exited non-zero: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn try_capture(cmd: &mut Command) -> Output {
    cmd.output().expect("spawn command")
}

fn container_host_ipv4(container: &Container) -> String {
    let output = run_capture(
        Command::new("podman")
            .arg("exec")
            .arg(container.name())
            .args(["getent", "hosts", "host.containers.internal"]),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let ip = fields.next()?;
            ip.parse::<Ipv4Addr>().is_ok().then(|| ip.to_string())
        })
        .unwrap_or_else(|| panic!("host.containers.internal resolved to no IPv4 address: {stdout}"))
}

fn container_root_pid(container: &Container) -> u32 {
    let output = run_capture(Command::new("podman").args([
        "inspect",
        "--format",
        "{{.State.Pid}}",
        container.name(),
    ]));
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("container pid")
}

/// Runs `nft` in the container's network namespace, the way the interceptor
/// does. Returns the exit status rather than asserting on it: the point of
/// some of these is that the command fails.
fn nft_in_netns(pid: u32, args: &[&str]) -> Output {
    Command::new("nsenter")
        .args(["-t", &pid.to_string(), "-U", "-n", "nft"])
        .args(args)
        .output()
        .expect("spawn nft")
}

/// The name of the table interception installed, from the namespace itself.
fn outrig_table_name(pid: u32) -> Option<String> {
    let listed = nft_in_netns(pid, &["list", "tables"]);
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .find_map(|line| Some(line.split_whitespace().nth(2)?.to_string()))
        .filter(|name| name.starts_with("outrig_"))
}

/// Whether the namespace holds a redirect table of any contents. Right for
/// asking whether one is *gone*: a table left half-made still counts as
/// there. For whether interception is *installed*, see
/// [`netns_has_complete_redirect`].
fn netns_has_outrig_table(pid: u32) -> bool {
    let output = run_capture(Command::new("nsenter").args([
        "-t",
        &pid.to_string(),
        "-U",
        "-n",
        "nft",
        "list",
        "tables",
    ]));
    String::from_utf8_lossy(&output.stdout).contains("outrig_")
}

/// Whether the namespace holds the whole redirect table interception
/// installs, and not only a table by its name: both chains, with every rule
/// the script gives them. An empty table passes the name alone while
/// redirecting nothing.
///
/// Accept the explicit enforcement-only, allow-with-log, and deny-with-log
/// shapes. Counts alone missed both incomplete rules and optional NFLOG rules.
fn netns_has_complete_redirect(pid: u32) -> bool {
    let Some(table) = outrig_table_name(pid) else {
        return false;
    };
    let listed = nft_in_netns(pid, &["list", "table", "inet", &table]);
    listed.status.success() && complete_redirect(&String::from_utf8_lossy(&listed.stdout))
}

fn complete_redirect(listing: &str) -> bool {
    let Some(output) = chain_lines(listing, "output") else {
        return false;
    };
    let Some(egress) = chain_lines(listing, "egress") else {
        return false;
    };
    if output.len() != 6 || egress.len() < 4 {
        return false;
    }
    let redirect = |rule: &str, prefix: &str| {
        rule.strip_prefix(prefix)
            .is_some_and(|port| port.parse::<u16>().is_ok_and(|p| p != 0))
    };
    if output[0] != "type nat hook output priority dstnat; policy accept;"
        || output[1] != "ip daddr 127.0.0.0/8 return"
        || output[2] != "ip6 daddr ::1 return"
        || !redirect(output[3], "tcp dport 53 redirect to :")
        || !redirect(output[4], "meta l4proto tcp redirect to :")
        || !redirect(output[5], "udp dport 53 redirect to :")
        || egress[1] != "ip daddr 127.0.0.0/8 accept"
        || egress[2] != "ip6 daddr ::1 accept"
    {
        return false;
    }
    let allow = match egress[0] {
        "type filter hook output priority filter; policy accept;" => true,
        "type filter hook output priority filter; policy drop;" => false,
        _ => return false,
    };
    let log = |rule: &str| {
        rule.strip_prefix("log group ")
            .and_then(|tail| tail.strip_suffix(" snaplen 512 queue-threshold 1"))
            .is_some_and(|group| group.parse::<u16>().is_ok_and(|g| g != 0))
    };
    const ESTABLISHED: &str = "ct state established,related accept";
    const REPLIES: &str = "ct state established,related ct direction reply accept";
    match &egress[3..] {
        [established] => *established == ESTABLISHED,
        [replies, logged, established] if allow => {
            *replies == REPLIES && log(logged) && *established == ESTABLISHED
        }
        [established, logged] if !allow => *established == ESTABLISHED && log(logged),
        _ => false,
    }
}

/// Header and rules, in order. A missing closing brace is not a chain.
fn chain_lines<'a>(listing: &'a str, chain: &str) -> Option<Vec<&'a str>> {
    let opening = format!("chain {chain} {{");
    let mut lines = listing.lines().map(str::trim);
    lines.find(|line| *line == opening)?;
    let mut rules = Vec::new();
    for line in lines {
        if line == "}" {
            return Some(rules);
        }
        rules.push(line);
    }
    None
}

#[test]
fn redirect_completeness_checks_each_supported_shape_and_required_order() {
    let log = "log group 123 snaplen 512 queue-threshold 1";
    let established = "ct state established,related accept";
    let replies = "ct state established,related ct direction reply accept";
    for (policy, tail) in [
        ("accept", established.to_string()),
        ("drop", established.to_string()),
        ("accept", format!("{replies}\n{log}\n{established}")),
        ("drop", format!("{established}\n{log}")),
    ] {
        let listing = format!(
            "\
chain output {{
    type nat hook output priority dstnat; policy accept;
    ip daddr 127.0.0.0/8 return
    ip6 daddr ::1 return
    tcp dport 53 redirect to :53
    meta l4proto tcp redirect to :4001
    udp dport 53 redirect to :53
}}
chain egress {{
    type filter hook output priority filter; policy {policy};
    ip daddr 127.0.0.0/8 accept
    ip6 daddr ::1 accept
    {tail}
}}
"
        );
        assert!(complete_redirect(&listing), "{listing}");
        // Every mandatory line matters, not only the number of rules.
        for line in listing
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.contains('{') && !line.contains('}'))
        {
            // Removing optional observation lines can produce the valid
            // enforcement-only shape; all other omissions must be refused.
            if line.trim() == log || line.trim() == replies {
                continue;
            }
            assert!(
                !complete_redirect(&listing.replacen(line, "", 1)),
                "missing {line}"
            );
        }
        assert!(!complete_redirect(
            &listing.replace("tcp dport 53", "tcp dport 54")
        ));
        assert!(!complete_redirect(&listing.replace(":4001", ":0")));
        assert!(!complete_redirect(&listing.replace(
            "ct state established,related accept",
            "ct state established accept"
        )));
        assert!(!complete_redirect(
            &listing.replace("ip6 daddr ::1 accept", "accept")
        ));
        if tail.contains(log) {
            assert!(!complete_redirect(
                &listing.replace("snaplen 512", "snaplen 1")
            ));
            let reversed = if policy == "accept" {
                format!("{replies}\n{established}\n{log}")
            } else {
                format!("{log}\n{established}")
            };
            assert!(!complete_redirect(&listing.replace(&tail, &reversed)));
        }
    }
    assert!(!complete_redirect("table inet outrig_empty {}"));
}

/// Wait for the reaper to delete a dropped attachment's redirect table.
async fn wait_for_table_reaped(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while netns_has_outrig_table(pid) {
        assert!(
            Instant::now() < deadline,
            "the redirect table should be deleted by the reaper"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn record_host(record: &Value) -> Option<&str> {
    record.get("outrig.host").and_then(Value::as_str)
}

fn record_container(record: &Value) -> Option<&str> {
    record.get("outrig.container").and_then(Value::as_str)
}

async fn start_bootstrapped_container(image: &ImageTag, workspace: &Path) -> Container {
    let mut container = Container::start(
        image,
        ContainerLaunchSpec::workspace(workspace, PathBuf::from("/workspace")),
    )
    .await
    .expect("start container");
    container.bootstrap_user().await.expect("bootstrap user");
    container
}

fn curl_cmd(container: &Container, extra_args: &[&str], url: &str) -> Command {
    let mut cmd = Command::new("podman");
    cmd.arg("exec")
        .arg(container.name())
        .args(["curl", "-fsS", "--connect-timeout", "5", "--max-time", "10"])
        .args(extra_args)
        .arg(url);
    cmd
}

/// Shuts the interceptor down, asserts no outrig nft table survives in either
/// container's netns, and stops the containers.
async fn shutdown_and_stop(interceptor: NetworkInterceptor, containers: [Container; 2]) {
    let pids = containers.each_ref().map(container_root_pid);
    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    for pid in pids {
        assert!(
            !netns_has_outrig_table(pid),
            "shutdown should delete every attached container's nft table"
        );
    }
    for container in containers {
        container
            .stop(Duration::from_secs(2))
            .await
            .expect("stop container");
    }
}

fn start_http_fixture() -> (SocketAddr, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind(("0.0.0.0", 0)).expect("bind fixture HTTP server");
    listener
        .set_nonblocking(true)
        .expect("fixture listener nonblocking");
    let addr = listener.local_addr().expect("fixture listener addr");
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 4096];
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\n\
                          Content-Length: 2\r\n\
                          Connection: close\r\n\
                          \r\n\
                          ok",
                    );
                    return;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return,
            }
        }
    });
    (addr, handle)
}

/// A fixture that accepts one connection and then holds it open, silent, so a
/// request made through the interceptor stays live -- and unrecorded -- until
/// something cuts it. The channel reports the accept, so a test can be sure it
/// is cutting a connection that exists.
fn start_silent_fixture() -> (
    SocketAddr,
    std::sync::mpsc::Receiver<()>,
    std::thread::JoinHandle<()>,
) {
    let listener = std::net::TcpListener::bind(("0.0.0.0", 0)).expect("bind silent fixture");
    let addr = listener.local_addr().expect("silent fixture addr");
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let _ = accepted_tx.send(());
            // Never answers. The connection ends when the interceptor cuts it
            // or when this fixture gives up, whichever comes first.
            std::thread::sleep(Duration::from_secs(15));
            drop(stream);
        }
    });
    (addr, accepted_rx, handle)
}

fn read_resolv_conf(container: &Container) -> Vec<u8> {
    run_capture(
        Command::new("podman")
            .arg("exec")
            .arg(container.name())
            .args(["cat", "/etc/resolv.conf"]),
    )
    .stdout
}

/// What a session's MCP sidecar stops in this order: stopped while still
/// attached, so what it runs is filtered and audited to its end, then detached
/// -- which finds the namespaces holding its table and resolver gone with it,
/// and succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_stopped_while_attached_detaches_cleanly() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let log_dir = dir.path().join("logs");

    let container = start_bootstrapped_container(&image, &workspace).await;
    let name = container.name().to_string();
    let mut interceptor =
        NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
            .await
            .expect("start interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
    interceptor
        .detach(&name)
        .await
        .expect("a stopped container detaches");
    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
}

/// The inverse-pair property against a real container: what `attach` changed,
/// `detach` changes back, and the connections `attach`'s listeners accepted
/// are cut *and recorded* by the time `detach` returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_restores_the_resolver_and_cuts_what_it_accepted() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let log_dir = dir.path().join("logs");

    let container = start_bootstrapped_container(&image, &workspace).await;
    let before = read_resolv_conf(&container);

    let mut interceptor =
        NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
            .await
            .expect("start interceptor");

    let during = read_resolv_conf(&container);
    assert_ne!(
        during, before,
        "attach should have installed its own resolver"
    );
    assert!(
        String::from_utf8_lossy(&during).contains("nameserver 127.0.0.1"),
        "resolver under interception: {}",
        String::from_utf8_lossy(&during)
    );

    // A request nothing will ever answer, so the connection is still open --
    // and still unrecorded -- when the detach lands on it.
    let (fixture, accepted, fixture_thread) = start_silent_fixture();
    let host = container_host_ipv4(&container);
    let mut held = Command::new("podman")
        .arg("exec")
        .arg(container.name())
        .args(["curl", "-sS", "--max-time", "60"])
        .arg(format!("http://{host}:{}/held", fixture.port()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn the held request");
    accepted
        .recv_timeout(Duration::from_secs(15))
        .expect("the container's request should reach the fixture");

    interceptor
        .detach(container.name())
        .await
        .expect("detach the container");

    // Read the instant `detach` returned, with no polling: the record for a
    // connection detach cut is an obligation it discharges before returning,
    // not one it leaves in flight behind it.
    let log = std::fs::read_to_string(log_dir.join("network.jsonl")).expect("read audit log");
    assert!(
        log.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<Value>(line).expect("valid audit JSON"))
            .any(|record| record["id.resp_p"] == fixture.port()),
        "the cut connection should already be recorded, log was: {log}"
    );

    let status = held.wait().expect("wait for the held request");
    assert!(
        !status.success(),
        "the held request should have been cut, not completed"
    );

    // "Recorded by the time detach returned" and "nothing is written after
    // it" are different claims, and only the first is checked above. A
    // connection that was merely unwatched rather than ended would still be
    // holding a record it had not written yet.
    let settled = log.lines().filter(|line| !line.trim().is_empty()).count();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = std::fs::read_to_string(log_dir.join("network.jsonl")).expect("re-read audit log");
    assert_eq!(
        after.lines().filter(|line| !line.trim().is_empty()).count(),
        settled,
        "no further records may be written after detach returned, log was: {after}"
    );

    let after = read_resolv_conf(&container);
    assert_eq!(
        after, before,
        "detach should restore the resolver byte for byte"
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
    let _ = fixture_thread.join();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn curl_http_host_writes_allow_audit_record() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let mut container = Container::start(
        &image,
        ContainerLaunchSpec::workspace(workspace.path(), PathBuf::from("/workspace")),
    )
    .await
    .expect("start container");
    container.bootstrap_user().await.expect("bootstrap user");
    let host_ip = container_host_ipv4(&container);
    let (server_addr, server_handle) = start_http_fixture();

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("start network interceptor");

    let output = try_capture(
        Command::new("podman")
            .arg("exec")
            .arg(container.name())
            .args(["curl", "-fsS", "--connect-timeout", "5", "--max-time", "10"])
            .args(["-H", "Host: example.com"])
            .arg(format!("http://{host_ip}:{}/", server_addr.port())),
    );
    let _ = server_handle.join();
    assert!(
        output.status.success(),
        "curl through interceptor failed: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let records = read_tcp_audit_records(&log_dir).await;
    let record = records
        .iter()
        .find(|record| {
            record.get("outrig.host").and_then(Value::as_str) == Some("example.com")
                && record.get("id.resp_p").and_then(Value::as_u64)
                    == Some(server_addr.port() as u64)
        })
        .unwrap_or_else(|| panic!("no example.com HTTP audit record in {records:#?}"));

    assert_eq!(
        record.get("outrig.action").and_then(Value::as_str),
        Some("allow")
    );
    assert_eq!(
        record.get("outrig.rule").and_then(Value::as_str),
        Some("default")
    );
    assert_eq!(record.get("proto").and_then(Value::as_str), Some("tcp"));
    assert_eq!(record.get("service").and_then(Value::as_str), Some("http"));
    assert_eq!(
        record.get("id.resp_h").and_then(Value::as_str),
        Some(host_ip.as_str()),
        "audit record should include the host destination IP",
    );
    // The listener takes both families, so an IPv4 client arrives as a
    // v4-mapped IPv6 peer. The record names it the way it connected.
    assert!(
        record
            .get("id.orig_h")
            .and_then(Value::as_str)
            .is_some_and(|orig| orig.parse::<Ipv4Addr>().is_ok()),
        "an IPv4 connection is recorded by its IPv4 address: {record:#?}"
    );
    assert!(
        record
            .get("orig_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0,
        "audit record should include transmitted bytes: {record:#?}"
    );
    assert!(
        record
            .get("resp_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0,
        "audit record should include received bytes: {record:#?}"
    );
    assert!(
        record.get("duration").and_then(Value::as_f64).is_some(),
        "audit record should include duration: {record:#?}"
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container.stop(Duration::from_secs(2)).await.expect("stop");
}

/// The primary under interception is created and initialized, attached, and
/// only then started (#395): attaching neither needs nor causes the image's
/// process to run, the redirect is complete before it does, and `release` is
/// what runs it. The resolver the interceptor would install by exec in a
/// running container is baked in instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_container_is_attached_before_it_runs() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let name = format!("outrig-test-held-{}", std::process::id());
    let mut container = Container::start_named_held(
        &image,
        ContainerLaunchSpec::workspace(workspace.path(), PathBuf::from("/workspace")),
        name,
        None,
    )
    .await
    .expect("start container held");
    assert!(
        !Container::is_running(container.name())
            .await
            .expect("probe"),
        "a held container has its namespaces and has run nothing"
    );

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("attach the interceptor to the held container");
    assert!(
        !Container::is_running(container.name())
            .await
            .expect("probe"),
        "attaching does not start the container"
    );
    assert!(
        netns_has_complete_redirect(container_root_pid(&container)),
        "the redirect is in place before the container's process has run"
    );

    container.release().await.expect("release the container");
    assert!(
        Container::is_running(container.name())
            .await
            .expect("probe")
    );
    container.bootstrap_user().await.expect("bootstrap user");

    let resolv = read_resolv_conf(&container);
    assert!(
        String::from_utf8_lossy(&resolv).contains("nameserver 127.0.0.1"),
        "the resolver baked in at create points at the interceptor: {}",
        String::from_utf8_lossy(&resolv)
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container.stop(Duration::from_secs(2)).await.expect("stop");
}

/// Every IPv4 address the host has, loopback included.
fn host_ipv4_addresses() -> Vec<Ipv4Addr> {
    let mut found: Vec<Ipv4Addr> = nix::ifaddrs::getifaddrs()
        .expect("list the host's addresses")
        .filter_map(|ifaddr| Some(ifaddr.address?.as_sockaddr_in()?.ip()))
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Under interception `host.containers.internal` reaches the very host
/// address it reaches without. A listener on each of the host's IPv4
/// addresses shares one port, and only the one the alias lands on with
/// interception off may hear from it. Under pasta that is an address of
/// pasta's own choosing, which on a host with several need not be the one the
/// container connects from; the host's loopback is never it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_alias_reaches_the_address_it_reaches_without_interception() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;
    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;
    let host_ip = container_host_ipv4(&container);

    // Never accepted from until curl is done, so a connection that reached a
    // listener waits in its backlog for `accept` to find, and nothing answers.
    let landing =
        std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("bind landing listener");
    landing
        .set_nonblocking(true)
        .expect("landing listener nonblocking");
    let landing_port = landing.local_addr().expect("landing addr").port();
    let _ = try_capture(&mut curl_cmd(
        &container,
        &["--max-time", "2"],
        &format!("http://{host_ip}:{landing_port}/"),
    ));
    let (arrived, _) = landing
        .accept()
        .expect("the alias should reach the host without interception");
    let expected = arrived.local_addr().expect("arrival addr").ip();
    let addresses = host_ipv4_addresses();
    assert!(
        addresses.iter().any(|addr| IpAddr::V4(*addr) == expected),
        "the alias landed at {expected}, which is none of the host's addresses: {addresses:?}"
    );

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("start network interceptor");

    let mut port = 0;
    let listeners: Vec<_> = addresses
        .iter()
        .map(|addr| {
            let listener = std::net::TcpListener::bind((*addr, port))
                .unwrap_or_else(|e| panic!("bind {addr}:{port}: {e}"));
            listener
                .set_nonblocking(true)
                .expect("listener nonblocking");
            port = listener.local_addr().expect("listener addr").port();
            (*addr, listener)
        })
        .collect();
    let _ = try_capture(&mut curl_cmd(
        &container,
        &["--max-time", "2"],
        &format!("http://{host_ip}:{port}/"),
    ));
    for (addr, listener) in &listeners {
        let heard = listener.accept().is_ok();
        let should = IpAddr::V4(*addr) == expected;
        assert_eq!(
            heard,
            should,
            "under interception the alias should reach {expected} and nothing else, but \
             {addr}:{port} {} from it",
            if heard { "heard" } else { "did not hear" }
        );
    }

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filter_mode_denies_matching_host_before_upstream_bytes() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let mut container = Container::start(
        &image,
        ContainerLaunchSpec::workspace(workspace.path(), PathBuf::from("/workspace")),
    )
    .await
    .expect("start container");
    container.bootstrap_user().await.expect("bootstrap user");
    let host_ip = container_host_ipv4(&container);

    let policy = NetworkPolicy::builder()
        .default_action(NetworkAction::Allow)
        .deny_host("example.com")
        .build()
        .expect("policy");
    let interceptor = NetworkInterceptor::start_with_policy(
        &container,
        &log_dir,
        container.session_suffix(),
        policy,
    )
    .await
    .expect("start network interceptor");

    let output = try_capture(
        Command::new("podman")
            .arg("exec")
            .arg(container.name())
            .args([
                "curl",
                "-fsS",
                "--connect-timeout",
                "5",
                "--max-time",
                "10",
                "--resolve",
            ])
            .arg(format!("example.com:443:{host_ip}"))
            .arg("https://example.com"),
    );
    assert!(
        !output.status.success(),
        "curl should fail when example.com is denied"
    );

    let records = read_tcp_audit_records(&log_dir).await;
    let record = records
        .iter()
        .find(|record| {
            record.get("outrig.host").and_then(Value::as_str) == Some("example.com")
                && record.get("id.resp_p").and_then(Value::as_u64) == Some(443)
        })
        .unwrap_or_else(|| panic!("no denied example.com:443 audit record in {records:#?}"));

    assert_eq!(
        record.get("outrig.action").and_then(Value::as_str),
        Some("deny")
    );
    assert_eq!(
        record.get("outrig.rule").and_then(Value::as_str),
        Some("deny[0]")
    );
    assert_eq!(
        record.get("id.resp_h").and_then(Value::as_str),
        Some(host_ip.as_str()),
        "audit record should include the curl --resolve destination IP",
    );
    assert_eq!(record.get("service").and_then(Value::as_str), Some("ssl"));
    assert_eq!(
        record.get("server_name").and_then(Value::as_str),
        Some("example.com")
    );
    assert_eq!(record.get("orig_bytes").and_then(Value::as_u64), Some(0));
    assert_eq!(record.get("resp_bytes").and_then(Value::as_u64), Some(0));

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// Starts a container whose `/bin/sh` records when the host ran it.
///
/// The shell writes `/tmp/sh-ran` whenever it runs outside the container's pid
/// namespace, where `/proc/self` names nothing. That is a shell the host
/// started in the container's mount namespace alone, as interception's
/// resolver edits once did. A shell started inside the container records
/// nothing.
///
/// The file holds the names of the environment the shell was handed, never
/// the values. A failure prints it, and the values would be the secrets of
/// whoever ran the test.
async fn start_recording_shell_container(dir: &Path) -> Container {
    let context = dir.join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    std::fs::write(
        context.join("Dockerfile"),
        r#"
FROM docker.io/library/alpine:latest
RUN /bin/busybox rm /bin/sh \
 && printf '%s\n' '#!/bin/busybox sh' \
      '[ -e /proc/self ] || env | /bin/busybox cut -d= -f1 > /tmp/sh-ran' \
      'exec /bin/busybox sh "$@"' > /bin/sh \
 && /bin/busybox chmod 755 /bin/sh
"#,
    )
    .expect("write Dockerfile");
    let image = image::ensure_image(&common::fixture_build_config(), &context, false)
        .await
        .expect("ensure recording-shell image")
        .tag;
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    start_bootstrapped_container(&image, &workspace).await
}

/// Fails with what the image's shell recorded, if it ran from the host.
fn assert_no_host_shell_ran(container: &Container) {
    let ran = try_capture(
        Command::new("podman")
            .arg("exec")
            .arg(container.name())
            .args(["cat", "/tmp/sh-ran"]),
    );
    assert!(
        !ran.status.success(),
        "the image's /bin/sh ran outside the container's namespaces, handed: {}",
        String::from_utf8_lossy(&ran.stdout)
    );
}

/// Installing and removing interception runs nothing from the container's
/// image. Its resolver is read, rewritten and put back by outrig itself, so a
/// hostile image's `sh` never gets outrig's environment or the host's network
/// namespace -- the trust boundary audit and filter mode exist to hold (#328).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_and_detach_run_nothing_from_the_image() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let container = start_recording_shell_container(dir.path()).await;
    let before = read_resolv_conf(&container);

    let mut interceptor = NetworkInterceptor::start(
        &container,
        &dir.path().join("logs"),
        container.session_suffix(),
    )
    .await
    .expect("start interceptor");
    let during = read_resolv_conf(&container);
    assert!(
        String::from_utf8_lossy(&during).contains("nameserver 127.0.0.1"),
        "resolver under interception: {}",
        String::from_utf8_lossy(&during)
    );
    assert_no_host_shell_ran(&container);

    interceptor
        .detach(container.name())
        .await
        .expect("detach the container");
    assert_eq!(
        read_resolv_conf(&container),
        before,
        "detach should restore the resolver byte for byte"
    );
    assert_no_host_shell_ran(&container);

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// An interceptor dropped rather than shut down has put the resolver back by
/// the time the drop returns -- read here with no waiting -- and its redirect
/// table goes shortly after, through the reaper.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_interceptor_has_put_the_resolver_back() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let container = start_recording_shell_container(dir.path()).await;
    let pid = container_root_pid(&container);
    let before = read_resolv_conf(&container);

    let interceptor = NetworkInterceptor::start(
        &container,
        &dir.path().join("logs"),
        container.session_suffix(),
    )
    .await
    .expect("start interceptor");
    assert_ne!(read_resolv_conf(&container), before);
    drop(interceptor);

    assert_eq!(
        read_resolv_conf(&container),
        before,
        "the resolver is back before the drop returns"
    );
    wait_for_table_reaped(pid).await;
    assert_no_host_shell_ran(&container);

    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// `retire_attachment` frees the name the way `drop_attachment` does, but it
/// ends nothing: a container whose removal is only requested stays intercepted
/// until the retired attachment is torn down, which `shutdown` does in order
/// (#501).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retired_attachment_keeps_intercepting_until_shutdown() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let container = start_recording_shell_container(dir.path()).await;
    let before = read_resolv_conf(&container);

    let mut interceptor = NetworkInterceptor::start(
        &container,
        &dir.path().join("logs"),
        container.session_suffix(),
    )
    .await
    .expect("start interceptor");
    let intercepted = read_resolv_conf(&container);
    assert_ne!(intercepted, before);

    assert!(interceptor.retire_attachment(container.name()));
    assert!(
        !interceptor.retire_attachment(container.name()),
        "nothing is left attached to retire"
    );
    assert_eq!(
        read_resolv_conf(&container),
        intercepted,
        "retiring does not put the resolver back while the container lives"
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown tears the retired attachment down");
    assert_eq!(read_resolv_conf(&container), before);
    assert_no_host_shell_ran(&container);

    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// `drop_attachment` is that drop for one container: the resolver is back
/// when it returns, the table goes through the reaper, and the name is free --
/// an attach of the same container afterwards is not refused as already
/// attached, which is what an interrupted `/sidecar add` relies on to be
/// retried (#345).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_attachment_frees_its_name_and_puts_the_resolver_back() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let container = start_recording_shell_container(dir.path()).await;
    let pid = container_root_pid(&container);
    let before = read_resolv_conf(&container);

    let mut interceptor = NetworkInterceptor::start(
        &container,
        &dir.path().join("logs"),
        container.session_suffix(),
    )
    .await
    .expect("start interceptor");
    assert_ne!(read_resolv_conf(&container), before);

    assert!(interceptor.drop_attachment(container.name()));
    assert_eq!(
        read_resolv_conf(&container),
        before,
        "the resolver is back before drop_attachment returns"
    );
    assert!(
        !interceptor.drop_attachment(container.name()),
        "nothing is left attached to drop"
    );
    wait_for_table_reaped(pid).await;

    interceptor
        .attach(&container)
        .await
        .expect("the dropped attachment's name is free to attach again");
    assert_ne!(read_resolv_conf(&container), before);
    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    assert_eq!(read_resolv_conf(&container), before);
    assert_no_host_shell_ran(&container);

    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// A table that replaced interception's own under the same name is not
/// interception's to delete. The undo names the handle the kernel assigned
/// the table `attach` created, and a handle is never reissued -- so a
/// delete-and-recreate by anything else holding `NET_ADMIN` in the namespace
/// leaves the replacement standing, and detach says it could not finish
/// rather than taking someone else's rules with it.
///
/// Needs no traffic, which is why it is here rather than among the record
/// tests: what it exercises is the identity the undo carries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_leaves_a_table_that_replaced_the_one_it_created() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let log_dir = dir.path().join("logs");

    let container = start_bootstrapped_container(&image, &workspace).await;
    let mut interceptor =
        NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
            .await
            .expect("start interceptor");

    let pid = container_root_pid(&container);
    let table = outrig_table_name(pid).expect("attach installs a redirect table");

    // Someone else in the namespace takes the name: what outrig created is
    // gone, and a different table answers to its name from here on.
    let deleted = nft_in_netns(pid, &["delete", "table", "inet", &table]);
    assert!(deleted.status.success(), "{deleted:?}");
    let recreated = nft_in_netns(pid, &["create", "table", "inet", &table]);
    assert!(recreated.status.success(), "{recreated:?}");

    let detached = interceptor.detach(container.name()).await;
    assert!(
        detached.is_err(),
        "a table this attach did not create is not its to delete, and that is \
         a teardown that did not finish"
    );
    assert!(
        netns_has_outrig_table(pid),
        "the replacement must still be there: detach deletes by the handle it \
         was given, which this table does not have"
    );

    let cleaned = nft_in_netns(pid, &["delete", "table", "inet", &table]);
    assert!(cleaned.status.success(), "{cleaned:?}");
    interceptor.shutdown().await.expect("shutdown");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_containers_attribute_audit_records_and_detach_cleanly() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace_a = tempfile::tempdir().expect("workspace a");
    let workspace_b = tempfile::tempdir().expect("workspace b");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container_a = start_bootstrapped_container(&image, workspace_a.path()).await;
    let host_ip_a = container_host_ipv4(&container_a);

    let mut interceptor =
        NetworkInterceptor::start(&container_a, &log_dir, container_a.session_suffix())
            .await
            .expect("start network interceptor");

    let (addr_a, fixture_a) = start_http_fixture();
    run_capture(&mut curl_cmd(
        &container_a,
        &["-H", "Host: example-a.com"],
        &format!("http://{host_ip_a}:{}/", addr_a.port()),
    ));
    let _ = fixture_a.join();

    // Attach the second container mid-session, after traffic already flowed
    // through the first -- the shape dynamic sidecar addition relies on.
    let container_b = start_bootstrapped_container(&image, workspace_b.path()).await;
    let host_ip_b = container_host_ipv4(&container_b);
    interceptor
        .attach(&container_b)
        .await
        .expect("attach container b");

    let (addr_b, fixture_b) = start_http_fixture();
    run_capture(&mut curl_cmd(
        &container_b,
        &["-H", "Host: example-b.com"],
        &format!("http://{host_ip_b}:{}/", addr_b.port()),
    ));
    let _ = fixture_b.join();

    let records = read_audit_records_until(&log_dir, |records| {
        ["example-a.com", "example-b.com"]
            .iter()
            .all(|host| records.iter().any(|r| record_host(r) == Some(host)))
    })
    .await;
    for (host, container) in [
        ("example-a.com", container_a.name()),
        ("example-b.com", container_b.name()),
    ] {
        let record = records
            .iter()
            .find(|r| record_host(r) == Some(host))
            .unwrap_or_else(|| panic!("no {host} audit record in {records:#?}"));
        assert_eq!(
            record_container(record),
            Some(container),
            "record for {host} should be attributed to {container}: {record:#?}"
        );
    }

    let pid_a = container_root_pid(&container_a);
    let pid_b = container_root_pid(&container_b);
    assert!(
        netns_has_complete_redirect(pid_a),
        "container a's redirect table should be whole"
    );
    assert!(
        netns_has_complete_redirect(pid_b),
        "container b's redirect table should be whole"
    );

    interceptor
        .detach(container_b.name())
        .await
        .expect("detach container b");
    assert!(
        !netns_has_outrig_table(pid_b),
        "detach should delete container b's nft table"
    );
    assert!(
        netns_has_complete_redirect(pid_a),
        "detach of b must not disturb container a's nft table"
    );

    shutdown_and_stop(interceptor, [container_a, container_b]).await;
}

/// A Default primary is never attached, even when a sidecar opts into filtering.
/// Run both declaration paths: an initial sidecar and the first intercepted
/// container added to a session that launched without any interception.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sidecar_policy_does_not_filter_a_default_primary() {
    use outrig::{LaunchSpec, NetworkMode, Outrig, SidecarSpec};
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();
    let context = tempfile::tempdir().unwrap();
    write_curl_image_context(context.path());
    let image = ensure_curl_image(context.path()).await;

    for at_launch in [true, false] {
        let logs = tempfile::tempdir().unwrap();
        let id = format!("own-policy-{}-{at_launch}", std::process::id());
        let primary = Container::attach(format!("outrig-{id}"), image.clone(), None, None);
        let sidecar = Container::attach(format!("outrig-{id}-web"), image.clone(), None, None);
        let mut spec =
            LaunchSpec::from_image(image.as_str(), Default::default(), logs.path().into())
                .with_session_id(&id);
        // Pasta's host alias is link-local. Also deny private/CGNAT/IPv6 local
        // ranges, as a public-egress sidecar would; loopback stays exempt.
        let policy = NetworkPolicy::builder()
            .allow_host("*")
            .deny_host("10.0.0.0/8")
            .deny_host("172.16.0.0/12")
            .deny_host("192.168.0.0/16")
            .deny_host("169.254.0.0/16")
            .deny_host("100.64.0.0/10")
            .deny_host("fc00::/7")
            .deny_host("fe80::/10")
            .build()
            .unwrap();
        let web = SidecarSpec::from_image("web", image.as_str()).with_network_filter(policy);
        if at_launch {
            spec = spec.with_sidecar(web.clone());
        }
        let mut session = Outrig::launch(&spec).await.unwrap();
        if !at_launch {
            assert!(!logs.path().join("network.jsonl").exists());
            session.add_sidecar(web).await.unwrap();
        }
        let host_ip = container_host_ipv4(&primary);
        assert!(!netns_has_outrig_table(container_root_pid(&primary)));
        assert!(netns_has_complete_redirect(container_root_pid(&sidecar)));
        let (addr, fixture) = start_http_fixture();
        let url = format!("http://{host_ip}:{}/", addr.port());
        assert!(
            !try_capture(&mut curl_cmd(&sidecar, &[], &url))
                .status
                .success()
        );
        run_capture(&mut curl_cmd(&primary, &[], &url));
        fixture.join().unwrap();
        let records = read_audit_records_until(logs.path(), |records| {
            records
                .iter()
                .any(|r| record_container(r) == Some(sidecar.name()) && r["proto"] == "tcp")
        })
        .await;
        assert!(
            records
                .iter()
                .any(|r| record_container(r) == Some(sidecar.name())
                    && r["id.resp_p"] == addr.port()
                    && r["outrig.action"] == "deny")
        );
        assert!(
            records
                .iter()
                .all(|r| record_container(r) != Some(primary.name()))
        );

        // An explicit Default sidecar must not inherit the fact that a sibling
        // caused the session interceptor to start (including DNS preconfiguration).
        session
            .add_sidecar(
                SidecarSpec::from_image("plain", image.as_str())
                    .with_network_mode(NetworkMode::Default),
            )
            .await
            .unwrap();
        let plain = Container::attach(format!("outrig-{id}-plain"), image.clone(), None, None);
        assert!(!netns_has_outrig_table(container_root_pid(&plain)));
        session.shutdown().await.unwrap();
    }
}

/// Different policies in one audit sink, plus legacy inheritance from the
/// session. Audit overrides saved filter rules, while Default installs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sidecars_can_inherit_a_filter_or_override_it_with_audit_or_default() {
    use outrig::{LaunchSpec, NetworkMode, Outrig, SidecarSpec};
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();
    let context = tempfile::tempdir().unwrap();
    write_curl_image_context(context.path());
    let image = ensure_curl_image(context.path()).await;
    let logs = tempfile::tempdir().unwrap();
    let id = format!("inherited-policy-{}", std::process::id());
    let policy = NetworkPolicy::builder()
        .allow_host("allowed.example")
        .build()
        .unwrap();
    let spec = LaunchSpec::from_image(image.as_str(), Default::default(), logs.path().into())
        .with_session_id(&id)
        .with_network_filter(policy.clone())
        .with_sidecar(SidecarSpec::from_image("inherited", image.as_str()))
        .with_sidecar(
            SidecarSpec::from_image("audit", image.as_str())
                .with_network_filter(policy)
                .with_network_mode(NetworkMode::Audit),
        )
        .with_sidecar(
            SidecarSpec::from_image("plain", image.as_str())
                .with_network_mode(NetworkMode::Default),
        );
    let session = Outrig::launch(&spec).await.unwrap();
    let primary = Container::attach(format!("outrig-{id}"), image.clone(), None, None);
    let host_ip = container_host_ipv4(&primary);
    for (name, action) in [
        (primary.name().to_string(), "deny"),
        (format!("outrig-{id}-inherited"), "deny"),
        (format!("outrig-{id}-audit"), "allow"),
        (format!("outrig-{id}-plain"), "unobserved"),
    ] {
        let container = Container::attach(&name, image.clone(), None, None);
        let denied_listener = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
        denied_listener.set_nonblocking(true).unwrap();
        let (addr, fixture) = if action == "deny" {
            (denied_listener.local_addr().unwrap(), None)
        } else {
            let (addr, fixture) = start_http_fixture();
            (addr, Some(fixture))
        };
        let output = try_capture(&mut curl_cmd(
            &container,
            &[],
            &format!("http://{host_ip}:{}/", addr.port()),
        ));
        assert_eq!(
            output.status.success(),
            action != "deny",
            "{name}: {output:?}"
        );
        if let Some(fixture) = fixture {
            fixture.join().unwrap();
        } else {
            assert_eq!(
                denied_listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
        if action == "unobserved" {
            assert!(!netns_has_outrig_table(container_root_pid(&container)));
        } else {
            let records = read_audit_records_until(logs.path(), |records| {
                records
                    .iter()
                    .any(|r| record_container(r) == Some(&name) && r["id.resp_p"] == addr.port())
            })
            .await;
            assert!(records.iter().any(|r| record_container(r) == Some(&name)
                && r["id.resp_p"] == addr.port()
                && r["outrig.action"] == action));
            let rules = nft_in_netns(container_root_pid(&container), &["list", "ruleset"]);
            assert!(
                String::from_utf8_lossy(&rules.stdout).contains(if action == "deny" {
                    "policy drop"
                } else {
                    "policy accept"
                })
            );
        }
    }
    session.shutdown().await.unwrap();
    let log = std::fs::read_to_string(logs.path().join("network.jsonl")).unwrap();
    assert!(!log.contains(&format!("outrig-{id}-plain")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_containers_filter_mode_attributes_denials() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace_a = tempfile::tempdir().expect("workspace a");
    let workspace_b = tempfile::tempdir().expect("workspace b");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container_a = start_bootstrapped_container(&image, workspace_a.path()).await;
    let container_b = start_bootstrapped_container(&image, workspace_b.path()).await;
    let host_ip_a = container_host_ipv4(&container_a);
    let host_ip_b = container_host_ipv4(&container_b);

    let policy = NetworkPolicy::builder()
        .default_action(NetworkAction::Allow)
        .deny_host("example.com")
        .build()
        .expect("policy");
    let mut interceptor = NetworkInterceptor::start_with_policy(
        &container_a,
        &log_dir,
        container_a.session_suffix(),
        policy,
    )
    .await
    .expect("start network interceptor");
    interceptor
        .attach(&container_b)
        .await
        .expect("attach container b");

    for (container, host_ip) in [(&container_a, &host_ip_a), (&container_b, &host_ip_b)] {
        let output = try_capture(&mut curl_cmd(
            container,
            &["--resolve", &format!("example.com:443:{host_ip}")],
            "https://example.com",
        ));
        assert!(
            !output.status.success(),
            "curl from {} should fail when example.com is denied",
            container.name()
        );
    }

    let records = read_audit_records_until(&log_dir, |records| {
        [container_a.name(), container_b.name()]
            .iter()
            .all(|container| {
                records.iter().any(|r| {
                    record_container(r) == Some(container)
                        && r["proto"] == "tcp"
                        && r["id.resp_p"] == 443
                })
            })
    })
    .await;
    for container in [container_a.name(), container_b.name()] {
        let record = records
            .iter()
            .find(|r| {
                record_container(r) == Some(container)
                    && r["proto"] == "tcp"
                    && r["id.resp_p"] == 443
            })
            .unwrap_or_else(|| panic!("no audit record for {container} in {records:#?}"));
        assert_eq!(record_host(record), Some("example.com"));
        assert_eq!(
            record.get("outrig.action").and_then(Value::as_str),
            Some("deny")
        );
        assert_eq!(
            record.get("outrig.rule").and_then(Value::as_str),
            Some("deny[0]")
        );
        assert_eq!(record.get("orig_bytes").and_then(Value::as_u64), Some(0));
        assert_eq!(record.get("resp_bytes").and_then(Value::as_u64), Some(0));
    }

    shutdown_and_stop(interceptor, [container_a, container_b]).await;
}

/// A hostname rule grants against a destination the container resolved through
/// the interceptor's own DNS listener. This is the test that fails if the fix
/// for the forged-identity bypass stops at refusing client-asserted names: with
/// nothing else granting, `allow[0]` can only have come from a validated
/// binding.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolved_name_grants_a_hostname_allow() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;

    let policy = NetworkPolicy::builder()
        .default_action(NetworkAction::Deny)
        .allow_host_port("example.com", 443)
        .build()
        .expect("policy");
    let interceptor = NetworkInterceptor::start_with_policy(
        &container,
        &log_dir,
        container.session_suffix(),
        policy,
    )
    .await
    .expect("start network interceptor");

    // No `--resolve`: the name has to go through the interceptor's DNS
    // listener, which is what earns the binding.
    let _ = try_capture(&mut curl_cmd(&container, &[], "https://example.com/"));

    let records = read_audit_records_until(&log_dir, |records| {
        records
            .iter()
            .any(|record| record.get("id.resp_p").and_then(Value::as_u64) == Some(443))
    })
    .await;
    let record = records
        .iter()
        .find(|record| record.get("id.resp_p").and_then(Value::as_u64) == Some(443))
        .unwrap_or_else(|| panic!("no example.com:443 audit record in {records:#?}"));

    assert_eq!(
        record.get("outrig.action").and_then(Value::as_str),
        Some("allow"),
        "a resolved name should grant its hostname rule: {record:#?}"
    );
    assert_eq!(
        record.get("outrig.rule").and_then(Value::as_str),
        Some("allow[0]")
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// The audited bypass, live: connect straight to an address and claim the
/// allowlisted name in the `ClientHello`. The claim never reaches the allow
/// list, and the record says the name in it was asserted rather than resolved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forged_sni_does_not_grant_a_hostname_allow() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;
    let host_ip = container_host_ipv4(&container);

    let policy = NetworkPolicy::builder()
        .default_action(NetworkAction::Deny)
        .allow_host_port("allowed.test", 443)
        .build()
        .expect("policy");
    let interceptor = NetworkInterceptor::start_with_policy(
        &container,
        &log_dir,
        container.session_suffix(),
        policy,
    )
    .await
    .expect("start network interceptor");

    let output = try_capture(&mut curl_cmd(
        &container,
        &["--resolve", &format!("allowed.test:443:{host_ip}")],
        "https://allowed.test/",
    ));
    assert!(
        !output.status.success(),
        "a client-asserted name must not grant a hostname allow"
    );

    let records = read_tcp_audit_records(&log_dir).await;
    let record = records
        .iter()
        .find(|record| record.get("id.resp_p").and_then(Value::as_u64) == Some(443))
        .unwrap_or_else(|| panic!("no allowed.test:443 audit record in {records:#?}"));

    assert_eq!(
        record.get("outrig.action").and_then(Value::as_str),
        Some("deny")
    );
    assert_eq!(
        record.get("outrig.rule").and_then(Value::as_str),
        Some("default"),
        "the allow entry must not have matched: {record:#?}"
    );
    assert_eq!(record_host(record), Some("allowed.test"));
    assert_eq!(
        record.get("outrig.host_source").and_then(Value::as_str),
        Some("asserted"),
        "the record should say the name in it was a claim: {record:#?}"
    );
    assert_eq!(record.get("orig_bytes").and_then(Value::as_u64), Some(0));

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// Whether the container has an IPv6 default route, which it needs for an
/// IPv6 connect to get as far as the redirect. Rootless podman's pasta gives
/// it one by default, even on a host with no global IPv6 address of its own.
fn assert_container_has_ipv6_route(container: &Container) {
    let output = run_capture(
        Command::new("podman")
            .arg("exec")
            .arg(container.name())
            .args(["ip", "-6", "route"]),
    );
    let routes = String::from_utf8_lossy(&output.stdout);
    assert!(
        routes.lines().any(|line| line.starts_with("default")),
        "this test needs the container to have an IPv6 default route, as pasta \
         gives it by default; its IPv6 routes were: {routes}"
    );
}

/// IPv6 connections reach the interceptor, are recorded, and are decided by
/// the IPv6 CIDR and literal entries the policy holds. Both destinations are
/// denied on purpose: a denial is recorded at once, where an allowed one
/// would first wait out an upstream connect to an address nothing answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipv6_connections_are_intercepted_recorded_and_filtered() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;
    assert_container_has_ipv6_route(&container);

    let policy = NetworkPolicy::builder()
        .default_action(NetworkAction::Allow)
        .deny_host("2001:db8:b::/48")
        .deny_host_port("2001:db8:c::1", 9443)
        .build()
        .expect("policy");
    let interceptor = NetworkInterceptor::start_with_policy(
        &container,
        &log_dir,
        container.session_suffix(),
        policy,
    )
    .await
    .expect("start network interceptor");

    // `-g`, because curl otherwise reads the brackets around an IPv6 literal
    // as a glob.
    for url in [
        "http://[2001:db8:b::1]:9443/",
        "http://[2001:db8:c::1]:9443/",
    ] {
        let output = try_capture(&mut curl_cmd(&container, &["-g"], url));
        assert!(!output.status.success(), "{url} should have been denied");
    }

    let records = read_audit_records_until(&log_dir, |records| {
        ["2001:db8:b::1", "2001:db8:c::1"].iter().all(|dst| {
            records
                .iter()
                .any(|r| r["proto"] == "tcp" && r["id.resp_h"] == *dst && r["id.resp_p"] == 9443)
        })
    })
    .await;
    for (dst, rule) in [("2001:db8:b::1", "deny[0]"), ("2001:db8:c::1", "deny[1]")] {
        let record = records
            .iter()
            .find(|record| record.get("id.resp_h").and_then(Value::as_str) == Some(dst))
            .unwrap_or_else(|| panic!("no audit record for [{dst}]:9443 in {records:#?}"));
        assert_eq!(
            record.get("outrig.action").and_then(Value::as_str),
            Some("deny"),
            "{record:#?}"
        );
        assert_eq!(
            record.get("outrig.rule").and_then(Value::as_str),
            Some(rule),
            "{record:#?}"
        );
        assert_eq!(record.get("id.resp_p").and_then(Value::as_u64), Some(9443));
        assert!(
            record
                .get("id.orig_h")
                .and_then(Value::as_str)
                .is_some_and(|orig| orig.parse::<Ipv6Addr>().is_ok()),
            "an IPv6 connection comes from the container's IPv6 address: {record:#?}"
        );
    }

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// A lookup sent to a resolver other than the one interception installed is
/// redirected to the interceptor's DNS listener and answered, over either
/// family. Nothing else could answer it: both addresses are from the
/// documentation ranges, so an answer at all is the proof. The answer has to
/// come back from the address the redirect rewrote the query to, or the
/// client never sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lookup_sent_to_another_resolver_is_answered() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;
    assert_container_has_ipv6_route(&container);

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("start network interceptor");

    for resolver in ["192.0.2.53", "2001:db8::53"] {
        let output = try_capture(
            Command::new("podman")
                .arg("exec")
                .arg(container.name())
                .args(["nslookup", "example.com", resolver]),
        );
        assert!(
            output.status.success(),
            "a lookup sent to {resolver} should be answered: {:?}\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// A lookup made over TCP is answered, whether the container's own resolver
/// is asked -- where a stub's retry after a truncated answer goes -- or
/// another one, which the redirect brings to the listener. Nothing but the
/// listener could answer the second: the address is from a documentation
/// range.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lookup_over_tcp_is_answered() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_dig_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("start network interceptor");

    for args in [
        &["+tcp", "+tries=1", "example.com"][..],
        &["+tcp", "+tries=1", "@192.0.2.53", "example.com"][..],
    ] {
        let output = try_capture(
            Command::new("podman")
                .arg("exec")
                .arg(container.name())
                .arg("dig")
                .args(args),
        );
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("status: NOERROR"),
            "dig {args:?} should be answered: {:?}\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// A name resolved over TCP grants its hostname `allow` as one resolved over
/// UDP does: the connection to the address `dig +tcp` returned is decided by
/// `allow[0]`, with nothing but the lookup to have named it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_resolved_over_tcp_grants_a_hostname_allow() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_dig_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;

    let policy = NetworkPolicy::builder()
        .default_action(NetworkAction::Deny)
        .allow_host_port("example.com", 443)
        .build()
        .expect("policy");
    let interceptor = NetworkInterceptor::start_with_policy(
        &container,
        &log_dir,
        container.session_suffix(),
        policy,
    )
    .await
    .expect("start network interceptor");

    let looked_up = try_capture(
        Command::new("podman")
            .arg("exec")
            .arg(container.name())
            .args(["dig", "+tcp", "+short", "+tries=1", "example.com", "A"]),
    );
    let stdout = String::from_utf8_lossy(&looked_up.stdout);
    let address = stdout
        .lines()
        .find(|line| line.parse::<std::net::Ipv4Addr>().is_ok())
        .unwrap_or_else(|| panic!("dig +tcp returned no address: {stdout}"))
        .to_string();

    // `--resolve` makes the client dial the address itself, so the lookup is
    // the only thing that can have bound it to the name.
    let _ = try_capture(&mut curl_cmd(
        &container,
        &["--resolve", &format!("example.com:443:{address}")],
        "https://example.com/",
    ));

    let records = read_audit_records_until(&log_dir, |records| {
        records
            .iter()
            .any(|record| record.get("id.resp_p").and_then(Value::as_u64) == Some(443))
    })
    .await;
    let record = records
        .iter()
        .find(|record| record.get("id.resp_p").and_then(Value::as_u64) == Some(443))
        .unwrap_or_else(|| panic!("no example.com:443 audit record in {records:#?}"));
    assert_eq!(
        record.get("outrig.action").and_then(Value::as_str),
        Some("allow"),
        "a name resolved over TCP should grant its hostname rule: {record:#?}"
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// The lookup records `records` holds for `name`: what the DNS listener wrote
/// when a container asked it, as opposed to the connections that followed.
fn lookup_records<'a>(records: &'a [Value], name: &str) -> Vec<&'a Value> {
    records
        .iter()
        .filter(|record| {
            record.get("service").and_then(Value::as_str) == Some("dns")
                && record_host(record) == Some(name)
        })
        .collect()
}

/// Under a deny default a name resolves only if some hostname `allow` could
/// cover it, and every lookup is recorded either way. The refused name never
/// reaches a resolver -- the listener answers REFUSED itself -- so nothing of
/// it leaves the container's namespace but the record. Needs working outbound
/// DNS for the name that is allowed.
///
/// Asked with `nslookup`, not `curl`: musl's resolver does not take REFUSED
/// as an answer and waits out its timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lookup_under_a_deny_default_is_refused_unless_a_hostname_allow_covers_it() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;

    let policy = NetworkPolicy::builder()
        .default_action(NetworkAction::Deny)
        .allow_host_port("example.com", 443)
        .build()
        .expect("policy");
    let interceptor = NetworkInterceptor::start_with_policy(
        &container,
        &log_dir,
        container.session_suffix(),
        policy,
    )
    .await
    .expect("start network interceptor");

    let nslookup = |name: &str| {
        try_capture(
            Command::new("podman")
                .arg("exec")
                .arg(container.name())
                .args(["nslookup", name]),
        )
    };
    let allowed = nslookup("example.com");
    assert!(
        allowed.status.success(),
        "a name an allow entry covers should resolve: {:?}\nstdout: {}\nstderr: {}",
        allowed.status,
        String::from_utf8_lossy(&allowed.stdout),
        String::from_utf8_lossy(&allowed.stderr)
    );
    let refused = nslookup("data.attacker.example.net");
    assert!(
        !refused.status.success(),
        "a name no allow entry covers should be refused: {}",
        String::from_utf8_lossy(&refused.stdout)
    );

    let records = read_audit_records_until(&log_dir, |records| {
        !lookup_records(records, "example.com").is_empty()
            && !lookup_records(records, "data.attacker.example.net").is_empty()
    })
    .await;
    for (name, action, rule) in [
        ("example.com", "allow", "allow[0]"),
        ("data.attacker.example.net", "deny", "default"),
    ] {
        for record in lookup_records(&records, name) {
            assert_eq!(record["proto"], "udp", "{record:#?}");
            assert_eq!(record["id.resp_p"], 53, "{record:#?}");
            assert_eq!(record["outrig.host_source"], "asserted", "{record:#?}");
            assert_eq!(record["outrig.action"], action, "{record:#?}");
            assert_eq!(record["outrig.rule"], rule, "{record:#?}");
        }
    }

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// systemd-resolved's stub listener address.
const RESOLVED_STUB: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 53);

/// The first `nameserver` in the host's `/etc/resolv.conf`, read the way the
/// interceptor reads it: the resolver it forwards to first.
fn host_first_nameserver() -> Option<IpAddr> {
    std::fs::read_to_string("/etc/resolv.conf")
        .ok()?
        .lines()
        .find_map(|line| {
            let line = line.split('#').next().unwrap_or("").trim();
            line.strip_prefix("nameserver")?.trim().parse().ok()
        })
}

/// Whether the host's systemd-resolved answers `_localdnsstub` itself, which
/// it does from systemd 253 on.
fn host_resolved_answers_localdnsstub() -> bool {
    Command::new("resolvectl")
        .args(["query", "_localdnsstub"])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// On a systemd-resolved host the interceptor forwards to resolved's stub, so
/// resolved decides where each container lookup goes -- a VPN's domains to
/// the VPN's server -- rather than every name going to the servers its
/// upstream file lists, which leave out a VPN that is not a default route.
/// That routing cannot be staged without privileges, so this asks for the one
/// name only resolved answers: `_localdnsstub`, which it synthesizes as the
/// stub's own address. That address coming back is the proof the stub
/// answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lookup_on_a_systemd_resolved_host_goes_through_its_stub() {
    // Before the lock, so a host that skips does not wait out the suite.
    if host_first_nameserver() != Some(IpAddr::V4(RESOLVED_STUB)) {
        eprintln!("skipping: /etc/resolv.conf does not name systemd-resolved's stub first");
        return;
    }
    if !host_resolved_answers_localdnsstub() {
        eprintln!("skipping: the host's systemd-resolved does not answer _localdnsstub itself");
        return;
    }
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("start network interceptor");

    // `-type=a`, or busybox asks for AAAA as well, which resolved answers
    // with no records. The trailing dot, because busybox puts any search
    // domain it finds on a dotless name and then never asks for the name
    // itself.
    let output = try_capture(
        Command::new("podman")
            .arg("exec")
            .arg(container.name())
            .args(["nslookup", "-type=a", "_localdnsstub."]),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The answer's line. The one naming the server asked carries a port.
    let answered = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("Address:"))
        .any(|address| address.trim().parse::<Ipv4Addr>().ok() == Some(RESOLVED_STUB));
    assert!(
        output.status.success() && answered,
        "_localdnsstub should resolve to {RESOLVED_STUB} through the interceptor: {:?}\n\
         stdout: {stdout}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// What the redirects do not carry -- here a UDP datagram to a port that is
/// not 53 -- is dropped under a deny default rather than leaving by podman's
/// default route. The sink on the host is the proof: it hears nothing while
/// the interceptor is attached, and hears the same datagram once the
/// interceptor is gone, so the path works and the drop was the chain's doing.
/// The datagram is to the host, which is the one destination a test can be
/// sure to hear at; what the kernel drops it drops before any route.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_datagram_the_redirects_do_not_carry_is_dropped_under_a_deny_default() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_udp_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;
    // A host socket for the container to send to. Read under a timeout, so
    // silence is the negative result rather than a hang.
    let sink = UdpSocket::bind(("0.0.0.0", 0)).expect("bind UDP sink");
    let sink_port = sink.local_addr().expect("UDP sink addr").port();
    let mut buf = [0u8; 64];
    let host_ip = container_host_ipv4(&container);
    let send_probe = || {
        let mut cmd = Command::new("podman");
        cmd.arg("exec").arg(container.name()).args([
            "python3",
            "-c",
            &format!("import socket; s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.sendto(b'probe', ('{host_ip}', {sink_port}))"),
        ]);
        try_capture(&mut cmd)
    };

    let policy = NetworkPolicy::builder()
        .default_action(NetworkAction::Deny)
        .allow_host_port("example.com", 443)
        .build()
        .expect("policy");
    let interceptor = NetworkInterceptor::start_with_policy(
        &container,
        &log_dir,
        container.session_suffix(),
        policy,
    )
    .await
    .expect("start network interceptor");

    let dropped = send_probe();
    assert!(
        !dropped.status.success()
            && String::from_utf8_lossy(&dropped.stderr).contains("Operation not permitted"),
        "sendto must be refused by the kernel: {dropped:?}"
    );
    sink.set_read_timeout(Some(Duration::from_millis(500)))
        .expect("sink read timeout");
    let leaked = sink
        .recv_from(&mut buf)
        .map(|(len, _)| String::from_utf8_lossy(&buf[..len]).into_owned());
    assert!(
        leaked.is_err(),
        "a UDP datagram left a deny-default container: {leaked:?}; sender exited {:?}, stderr: {}",
        dropped.status,
        String::from_utf8_lossy(&dropped.stderr)
    );

    if has_nflog(&container) {
        let records = read_audit_records_until(&log_dir, |records| {
            records
                .iter()
                .any(|r| r["proto"] == "udp" && r["id.resp_p"] == sink_port)
        })
        .await;
        let record = records
            .iter()
            .find(|r| r["proto"] == "udp" && r["id.resp_p"] == sink_port)
            .unwrap();
        assert_eq!(record["outrig.action"], "deny", "{record:#?}");
        assert_eq!(record["outrig.rule"], "default", "{record:#?}");
        assert_eq!(record["conn_state"], "S0", "{record:#?}");
        assert_eq!(record["id.resp_h"], host_ip, "{record:#?}");
    }

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");

    let delivered = send_probe();
    sink.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("sink read timeout");
    let (len, _) = sink.recv_from(&mut buf).unwrap_or_else(|e| {
        panic!(
            "the same datagram should reach the host once the interceptor is gone: {e}; \
             sender exited {:?}, stderr: {}",
            delivered.status,
            String::from_utf8_lossy(&delivered.stderr)
        )
    });
    assert_eq!(String::from_utf8_lossy(&buf[..len]).trim(), "probe");

    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// NFLOG is optional on the host. The enforcement test above must pass even
/// without it; these audit assertions need CONFIG_NETFILTER_NETLINK_LOG.
fn has_nflog(container: &Container) -> bool {
    let pid = container_root_pid(container);
    let table = outrig_table_name(pid).expect("interception table");
    let rules = nft_in_netns(pid, &["list", "table", "inet", &table]);
    let present = String::from_utf8_lossy(&rules.stdout).contains("log group");
    if !present {
        eprintln!(
            "NFLOG unavailable: skipping datagram audit assertions (filtering remains tested)"
        );
    }
    present
}

/// Uses one UDP socket across a reply and an idle window: a logger placed
/// after `ct state established accept` would miss its second observation.
/// Both audit and filter/allow-default must record it as the default, never
/// as a hostname deny entry (UDP is not mediated by those entries).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passed_datagrams_are_audited_even_after_becoming_established() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();
    let context = tempfile::tempdir().expect("image context");
    write_udp_image_context(context.path());
    let image = ensure_curl_image(context.path()).await;
    let workspace = tempfile::tempdir().expect("workspace");
    let container = start_bootstrapped_container(&image, workspace.path()).await;
    let host_ip = container_host_ipv4(&container);
    for policy in [
        None,
        Some(
            NetworkPolicy::builder()
                .default_action(NetworkAction::Allow)
                .deny_host("example.invalid")
                .build()
                .expect("policy"),
        ),
    ] {
        let session = tempfile::tempdir().expect("session");
        let log_dir = session.path().join("logs");
        let interceptor = match policy {
            None => {
                NetworkInterceptor::start(&container, &log_dir, container.session_suffix()).await
            }
            Some(policy) => {
                NetworkInterceptor::start_with_policy(
                    &container,
                    &log_dir,
                    container.session_suffix(),
                    policy,
                )
                .await
            }
        }
        .expect("interceptor");
        if !has_nflog(&container) {
            interceptor.shutdown().await.expect("shutdown");
            break;
        }
        let sink = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .expect("sink");
        let port = sink.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            let mut buf = [0; 64];
            for _ in 0..3 {
                let (len, peer) =
                    tokio::time::timeout(Duration::from_secs(15), sink.recv_from(&mut buf))
                        .await
                        .expect("receive deadline")
                        .expect("receive");
                sink.send_to(&buf[..len], peer).await.expect("reply");
            }
        });
        // Two packets in one burst, then the same 5-tuple after the idle window.
        let script = format!(
            r#"
import socket, time
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
for delay in (0, 0, 6):
    time.sleep(delay)
    s.sendto(b'probe', ('{host_ip}', {port}))
    assert s.recv(64) == b'probe'
"#
        );
        run_capture(Command::new("podman").args([
            "exec",
            container.name(),
            "python3",
            "-c",
            &script,
        ]));
        echo.await.expect("echo task");
        let records = read_audit_records_until(&log_dir, |records| {
            records
                .iter()
                .filter(|r| r["proto"] == "udp" && r["id.resp_p"] == port)
                .count()
                >= 2
        })
        .await;
        let flows: Vec<_> = records
            .iter()
            .filter(|r| r["proto"] == "udp" && r["id.resp_p"] == port)
            .collect();
        assert_eq!(flows.len(), 2, "{records:#?}");
        for record in flows {
            assert_eq!(record["outrig.action"], "allow", "{record:#?}");
            assert_eq!(record["outrig.rule"], "default", "{record:#?}");
            assert_eq!(record["conn_state"], "S0", "{record:#?}");
            assert_eq!(record["outrig.container"], container.name(), "{record:#?}");
        }
        interceptor.shutdown().await.expect("shutdown");
    }
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// The port the interceptor's TCP listener has, read from the redirect it
/// installed in the container's namespace.
fn listener_port(pid: u32) -> u16 {
    let table = outrig_table_name(pid).expect("the redirect table");
    let rules = nft_in_netns(pid, &["list", "table", "inet", &table]);
    String::from_utf8_lossy(&rules.stdout)
        .lines()
        .find_map(|line| {
            let (_, port) = line.split_once("meta l4proto tcp redirect to :")?;
            port.trim().parse().ok()
        })
        .unwrap_or_else(|| {
            panic!(
                "no TCP redirect in {table}: {}",
                String::from_utf8_lossy(&rules.stdout)
            )
        })
}

/// The redirect leaves loopback alone, so a process in the container that
/// connects to the listener itself -- its port is in `/proc/net/tcp`, and in
/// the redirect -- is not redirected, and the destination the interceptor
/// reads for it is the listener's own address. Dialed from the host's
/// namespace, that is whatever the host has on the same port. It must be
/// refused and recorded instead, in audit mode, where policy would allow it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_made_straight_to_the_listener_is_refused_not_dialed_by_the_host() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let image_context = tempfile::tempdir().expect("image context");
    write_curl_image_context(image_context.path());
    let image = ensure_curl_image(image_context.path()).await;

    let workspace = tempfile::tempdir().expect("workspace");
    let session = tempfile::tempdir().expect("session");
    let log_dir = session.path().join("logs");

    let container = start_bootstrapped_container(&image, workspace.path()).await;

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("start network interceptor");
    let port = listener_port(container_root_pid(&container));

    // The host's own service on that port, in the host's namespace. The port
    // was chosen by the kernel in the container's, so nothing made it free
    // here; a host that happens to use it cannot run this.
    let host_service = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .unwrap_or_else(|e| panic!("the host already has something on 127.0.0.1:{port}: {e}"));
    host_service
        .set_nonblocking(true)
        .expect("nonblocking host service");

    // Its outcome is the interceptor's to settle: the connection is closed,
    // and curl says so.
    let _ = try_capture(&mut curl_cmd(
        &container,
        &[],
        &format!("http://127.0.0.1:{port}/"),
    ));

    // Before the records: a connection that was carried instead is held open
    // by the service that never answers it, so no record of it is written
    // until teardown, and waiting for one would hide this.
    match host_service.accept() {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        other => panic!("the host was made to dial its own 127.0.0.1:{port}: {other:?}"),
    }

    let to_port =
        |record: &&Value| record.get("id.resp_p").and_then(Value::as_u64) == Some(port as u64);
    let records = read_audit_records_until(&log_dir, |records| {
        records.iter().filter(to_port).count() > 0
    })
    .await;
    let to_listener: Vec<&Value> = records.iter().filter(to_port).collect();
    assert_eq!(to_listener.len(), 1, "{records:#?}");
    let record = to_listener[0];
    assert_eq!(
        record.get("outrig.action").and_then(Value::as_str),
        Some("deny"),
        "{record:#?}"
    );
    assert_eq!(
        record.get("outrig.rule").and_then(Value::as_str),
        Some("not-redirected"),
        "{record:#?}"
    );
    assert_eq!(
        record.get("id.resp_h").and_then(Value::as_str),
        Some("127.0.0.1")
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container.stop(Duration::from_secs(2)).await.expect("stop");
}

/// A container started with `cap-add = ["NET_ADMIN"]` is refused by `attach`
/// before it is touched (#363). `NET_ADMIN` in its network namespace is
/// control of the nftables table the interception is, so a root process in it
/// could delete the redirect and leave no record; the refusal leaves no table
/// and the resolver as it was. Every other spelling that grants it is in
/// `grants_net_admin`'s unit test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_holding_net_admin_is_refused_and_left_untouched() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let log_dir = dir.path().join("logs");

    let mut launch = ContainerLaunchSpec::workspace(&workspace, PathBuf::from("/workspace"));
    launch.capabilities.cap_add = vec!["NET_ADMIN".to_string()];
    let container = Container::start(&image, launch)
        .await
        .expect("start container");
    let pid = container_root_pid(&container);
    let before = read_resolv_conf(&container);

    let refused = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect_err("a container holding NET_ADMIN is not attached");
    let message = refused.to_string();
    assert!(
        message.contains("CAP_NET_ADMIN") && message.contains("`cap-add`"),
        "the refusal names the capability and the key: {message}"
    );
    assert!(
        !netns_has_outrig_table(pid),
        "a refused attach installs no table"
    );
    assert_eq!(
        read_resolv_conf(&container),
        before,
        "a refused attach leaves the resolver alone"
    );

    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// `SYS_ADMIN` is not `NET_ADMIN`: netlink checks `CAP_NET_ADMIN` in the
/// namespace's owning user namespace and nothing else, so a nested container
/// runtime's `cap-add = ["SYS_ADMIN"]` still runs under interception (#363).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_holding_sys_admin_is_still_attached() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let log_dir = dir.path().join("logs");

    let mut launch = ContainerLaunchSpec::workspace(&workspace, PathBuf::from("/workspace"));
    launch.capabilities.cap_add = vec!["SYS_ADMIN".to_string()];
    let container = Container::start(&image, launch)
        .await
        .expect("start container");
    let pid = container_root_pid(&container);

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("a container holding SYS_ADMIN attaches");

    // The point of refusing NET_ADMIN, from the other side: root with
    // SYS_ADMIN cannot configure the namespace's netfilter.
    let tried = try_capture(
        common::root_cmd(container.name()).args(["ip", "link", "add", "outrig0", "type", "dummy"]),
    );
    let stderr = String::from_utf8_lossy(&tried.stderr);
    assert!(
        !tried.status.success() && stderr.contains("Operation not permitted"),
        "SYS_ADMIN alone must not configure the network namespace: {stderr}"
    );
    assert!(
        netns_has_complete_redirect(pid),
        "a container holding SYS_ADMIN should still get a whole redirect table"
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
    container
        .stop(Duration::from_secs(2))
        .await
        .expect("stop container");
}

/// A container started directly through `podman run` rather than through
/// `Container::start` -- the shape [`Container::attach`] borrows, so this
/// crate's own `--cap-add`/`--cap-drop` lowering has no say in what it holds.
/// Removed on drop, including past a panicking assertion: nothing else would
/// clean it up, since a borrowed container is never removed by `Drop for
/// Container` (#549).
struct RawContainer {
    name: String,
}

static RAW_CONTAINER_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl RawContainer {
    /// `podman run -d --name <generated> <extra_args> <image> sleep 600`.
    fn start(image: &ImageTag, extra_args: &[&str]) -> Self {
        let name = format!(
            "outrig-probe-borrowed-{}-{}",
            std::process::id(),
            RAW_CONTAINER_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let mut cmd = Command::new("podman");
        cmd.args(["run", "-d", "--name", &name, "--pull=never"]);
        cmd.args(extra_args);
        cmd.arg(image.as_str()).args(["sleep", "600"]);
        run_capture(&mut cmd);
        Self { name }
    }
}

impl Drop for RawContainer {
    fn drop(&mut self) {
        let _ = Command::new("podman")
            .args(["rm", "-f", &self.name])
            .output();
    }
}

/// A borrowed container (`Container::attach`) holding `CAP_NET_ADMIN` through
/// a `--cap-add` outrig never issued is refused exactly as one outrig itself
/// launched with the same flag is: `attached_holds_net_admin` asks the engine
/// directly, since there is no launch here for `holds_net_admin` to read
/// (#549).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_borrowed_container_holding_net_admin_through_cap_add_is_refused() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let log_dir = dir.path().join("logs");

    let raw = RawContainer::start(&image, &["--cap-add=NET_ADMIN"]);
    let container = Container::attach(raw.name.clone(), image.clone(), None, None);
    let pid = container_root_pid(&container);

    let refused = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect_err("a borrowed container holding NET_ADMIN is not attached");
    let message = refused.to_string();
    assert!(
        message.contains("CAP_NET_ADMIN") && message.contains("podman"),
        "the refusal names the capability and how it was found: {message}"
    );
    assert!(
        !netns_has_outrig_table(pid),
        "a refused attach installs no table"
    );
}

/// `--privileged` grants `CAP_NET_ADMIN` among everything else, with no
/// `--cap-add` for a launch-derived check to have read even if this
/// container had one. Only the engine's own report of its effective
/// capabilities catches this (#549).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_borrowed_privileged_container_is_refused() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let log_dir = dir.path().join("logs");

    let raw = RawContainer::start(&image, &["--privileged"]);
    let container = Container::attach(raw.name.clone(), image.clone(), None, None);
    let pid = container_root_pid(&container);

    let refused = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect_err("a borrowed, privileged container is not attached");
    assert!(
        refused.to_string().contains("CAP_NET_ADMIN"),
        "the refusal names the capability: {refused}"
    );
    assert!(
        !netns_has_outrig_table(pid),
        "a refused attach installs no table"
    );
}

/// A privileged non-root container can have an empty effective set while
/// retaining NET_ADMIN in its bounding set. A setuid-root helper could regain
/// it, so interception must refuse before changing the netns or resolver (#887).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_borrowed_privileged_non_root_container_is_refused() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let log_dir = dir.path().join("logs");

    let raw = RawContainer::start(&image, &["--privileged", "--user=1000"]);
    let caps = Command::new("podman")
        .args([
            "inspect",
            "--format",
            "{{.EffectiveCaps}}\n{{.BoundingCaps}}",
            &raw.name,
        ])
        .output()
        .expect("inspect capability sets");
    assert!(caps.status.success(), "inspect failed: {caps:?}");
    let caps = String::from_utf8(caps.stdout).expect("capabilities are UTF-8");
    let (effective, bounding) = caps.trim().split_once('\n').expect("two capability sets");
    assert!(
        !effective.contains("CAP_NET_ADMIN") && bounding.contains("CAP_NET_ADMIN"),
        "regression requires bounding-only NET_ADMIN: {caps}"
    );

    let container = Container::attach(raw.name.clone(), image.clone(), None, None);
    let pid = container_root_pid(&container);
    let before = read_resolv_conf(&container);
    let refused = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect_err("a borrowed container with bounding-only NET_ADMIN is not attached");
    let message = refused.to_string();
    assert!(
        message.contains("CAP_NET_ADMIN") && message.contains("podman"),
        "the refusal names the capability and how it was found: {message}"
    );
    assert!(
        !netns_has_outrig_table(pid),
        "a refused attach installs no table"
    );
    assert_eq!(
        read_resolv_conf(&container),
        before,
        "a refused attach leaves the resolver alone"
    );
}

/// `SYS_ADMIN` is not `NET_ADMIN` for a borrowed container either, so the
/// nested-runtime recipe keeps working when the container holding it is one
/// outrig only attached to (#549; see `a_container_holding_sys_admin_is_still_attached`
/// for the owned case).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_borrowed_container_holding_sys_admin_still_attaches() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let log_dir = dir.path().join("logs");

    let raw = RawContainer::start(&image, &["--cap-add=SYS_ADMIN"]);
    let container = Container::attach(raw.name.clone(), image.clone(), None, None);
    let pid = container_root_pid(&container);

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("a borrowed container holding SYS_ADMIN attaches");
    assert!(
        netns_has_complete_redirect(pid),
        "a borrowed container holding SYS_ADMIN should still get a whole redirect table"
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
}

/// A borrowed container with no extra capabilities attaches as it always
/// could -- the baseline the three refusals above are measured against
/// (#549).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_borrowed_container_with_no_extra_capabilities_attaches() {
    let _guard = E2E_LOCK.lock().await;
    common::init_tracing();

    let dir = tempfile::tempdir().expect("tempdir");
    let context = dir.path().join("image");
    std::fs::create_dir_all(&context).expect("image context dir");
    write_curl_image_context(&context);
    let image = ensure_curl_image(&context).await;
    let log_dir = dir.path().join("logs");

    let raw = RawContainer::start(&image, &[]);
    let container = Container::attach(raw.name.clone(), image.clone(), None, None);
    let pid = container_root_pid(&container);

    let interceptor = NetworkInterceptor::start(&container, &log_dir, container.session_suffix())
        .await
        .expect("a borrowed container with no extra capabilities attaches");
    assert!(
        netns_has_complete_redirect(pid),
        "a borrowed container with no extra capabilities should get a whole redirect table"
    );

    interceptor
        .shutdown()
        .await
        .expect("shutdown the interceptor");
}
