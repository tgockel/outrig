//! Observes packets the redirects do not carry. NFLOG copies packets, never
//! decides them: nftables remains the authority on their disposition.
//!
//! The socket is configured by a short-lived namespace helper, with no heap
//! allocation after fork. Closing it releases its group in that netns. There
//! is no global protocol-family bind/unbind to steal another logger's traffic.

use super::*;
use rand::RngExt;
use std::collections::BTreeSet;
use std::os::fd::FromRawFd;
use tokio::io::unix::AsyncFd;

const NFULNL_PACKET: u16 = 4 << 8;
const NFULNL_CONFIG: u16 = NFULNL_PACKET | 1;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const PAYLOAD: u16 = 9;
pub(super) const COPY_RANGE: u32 = 512;
const FLOW_IDLE: Duration = Duration::from_secs(5);
const MAX_FLOWS: usize = 4096;

#[derive(Debug)]
pub(super) struct Socket {
    pub(super) group: u16,
    fd: AsyncFd<OwnedFd>,
}

pub(super) fn bind(pin: &ProcPin) -> io::Result<Socket> {
    let user = pin.open_file("ns/user")?;
    let net = pin.open_file("ns/net")?;
    // Groups are per-netns, not per-process. Never unbind an existing owner.
    let group = rand::rng().random_range(1..=u16::MAX);
    let (status, mut fds) = nsfork::fork_collect(|reply| {
        let result = (|| {
            nsfork::setns_raw(user.as_raw_fd(), libc::CLONE_NEWUSER)?;
            unsafe {
                let _ = libc::setgid(0);
                let _ = libc::setuid(0);
            }
            nsfork::setns_raw(net.as_raw_fd(), libc::CLONE_NEWNET)?;
            open(group)
        })();
        match result {
            Ok(fd) => {
                let _ = nsfork::send_status(reply, nsfork::Status::OK, &[fd.as_raw_fd()]);
            }
            Err(error) => nsfork::send_failure(reply, 1, error.raw_os_error().unwrap_or(0)),
        }
    })?;
    if status != nsfork::Status::OK {
        return Err(io::Error::from_raw_os_error(status.errno));
    }
    let fd = fds
        .pop()
        .ok_or_else(|| io::Error::other("NFLOG helper returned no socket"))?;
    Ok(Socket {
        group,
        // SAFETY: OwnedFd keeps the same descriptor open until AsyncFd drops it.
        fd: unsafe { AsyncFd::register(fd) }?,
    })
}

/// Only stack buffers and syscalls: this runs after fork in a multithreaded
/// process. Every configuration message is acknowledged before reporting a
/// usable socket, so a missing kernel module takes the explicit fallback.
fn open(group: u16) -> io::Result<OwnedFd> {
    let raw = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_NETFILTER,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    if unsafe {
        libc::bind(
            raw,
            (&addr as *const libc::sockaddr_nl).cast(),
            size_of::<libc::sockaddr_nl>() as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let timeout = libc::timeval {
        tv_sec: 1,
        tv_usec: 0,
    };
    if unsafe {
        libc::setsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&timeout as *const libc::timeval).cast(),
            size_of::<libc::timeval>() as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    configure(raw, group, 1, &[1])?; // NFULA_CFG_CMD: BIND
    let mut mode = [0u8; 6];
    mode[..4].copy_from_slice(&COPY_RANGE.to_be_bytes());
    mode[4] = 2; // NFULNL_COPY_PACKET
    configure(raw, group, 2, &mode)?;
    configure(raw, group, 5, &1u32.to_be_bytes())?; // queue threshold
    if unsafe { libc::fcntl(raw, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn configure(fd: RawFd, group: u16, kind: u16, value: &[u8]) -> io::Result<()> {
    let mut message = [0u8; 32];
    let length = 20 + aligned(4 + value.len());
    message[..4].copy_from_slice(&(length as u32).to_ne_bytes());
    message[4..6].copy_from_slice(&NFULNL_CONFIG.to_ne_bytes());
    message[6..8].copy_from_slice(&5u16.to_ne_bytes()); // REQUEST | ACK
    message[8..12].copy_from_slice(&1u32.to_ne_bytes());
    // nfgenmsg: AF_UNSPEC, version 0, resource id in network byte order.
    message[18..20].copy_from_slice(&group.to_be_bytes());
    message[20..22].copy_from_slice(&((4 + value.len()) as u16).to_ne_bytes());
    message[22..24].copy_from_slice(&kind.to_ne_bytes());
    message[24..24 + value.len()].copy_from_slice(value);
    let mut kernel: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    kernel.nl_family = libc::AF_NETLINK as u16;
    if unsafe {
        libc::sendto(
            fd,
            message.as_ptr().cast(),
            length,
            0,
            (&kernel as *const libc::sockaddr_nl).cast(),
            size_of::<libc::sockaddr_nl>() as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut answer = [0u8; 4096];
    let n = receive(fd, &mut answer)?;
    if n < 20
        || u16::from_ne_bytes([answer[4], answer[5]]) != NLMSG_ERROR
        || answer[8..12] != 1u32.to_ne_bytes()
    {
        return Err(io::Error::from_raw_os_error(libc::EPROTO));
    }
    let error = i32::from_ne_bytes(answer[16..20].try_into().unwrap());
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error.saturating_neg()))
    }
}

/// Reject userspace senders and detect truncation instead of parsing partial
/// netlink messages. Do not suppress ENOBUFS: it means audit evidence was lost.
fn receive(fd: RawFd, buffer: &mut [u8]) -> io::Result<usize> {
    let mut source: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    let mut length = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
    let n = unsafe {
        libc::recvfrom(
            fd,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            libc::MSG_TRUNC,
            (&mut source as *mut libc::sockaddr_nl).cast(),
            &mut length,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize > buffer.len() {
        return Err(io::Error::from_raw_os_error(libc::EMSGSIZE));
    }
    if length as usize != size_of::<libc::sockaddr_nl>() || source.nl_pid != 0 {
        return Err(io::Error::from_raw_os_error(libc::EPROTO));
    }
    Ok(n as usize)
}

pub(super) async fn audit_loop(
    socket: Socket,
    audit: AuditSink,
    bindings: Bindings,
    action: NetworkAction,
    cancel: CancellationToken,
) -> Result<()> {
    observe_packets(
        Reader {
            socket,
            buffer: vec![0u8; 128 * 1024],
        },
        audit,
        bindings,
        action,
        cancel,
    )
    .await
}

/// Packet arrival is independent of the audit writer. The seam lets tests
/// deliver a timed schedule while holding the writer's bounded queue full.
trait PacketSource {
    fn receive(&mut self) -> impl Future<Output = io::Result<Vec<Flow>>> + Send;
}

struct Reader {
    socket: Socket,
    buffer: Vec<u8>,
}

impl PacketSource for Reader {
    async fn receive(&mut self) -> io::Result<Vec<Flow>> {
        let n = self
            .socket
            .fd
            .async_io(Interest::READABLE, |fd| {
                receive(fd.as_raw_fd(), &mut self.buffer)
            })
            .await?;
        packets(&self.buffer[..n], self.socket.group)
    }
}

async fn observe_packets(
    mut source: impl PacketSource,
    audit: AuditSink,
    bindings: Bindings,
    action: NetworkAction,
    cancel: CancellationToken,
) -> Result<()> {
    let mut flows = Flows::default();
    loop {
        let received = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            received = source.receive() => received,
        };
        if received
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
        {
            continue;
        }
        let packets = received.map_err(|source| OutrigError::NetworkListenerFailed {
            listener: "nflog",
            source,
        })?;
        for flow in packets {
            if !flows.observe(flow, tokio::time::Instant::now().into_std()) {
                continue;
            }
            let event = flow.event(action, resolved_names(&bindings, flow.dst.ip()));
            let record = AuditRecord::new(&audit.session_id, &audit.container, event);
            // Never let disk backpressure turn packet-idle windows into
            // processing-time bursts. Failed handoffs are counted, not waited on.
            audit.try_queue(&record)?;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Flow {
    orig: SocketAddr,
    dst: SocketAddr,
    protocol: u8,
}

impl Flow {
    fn event(self, action: NetworkAction, resolved: ResolvedNames) -> AuditEvent {
        AuditEvent {
            proto: match self.protocol {
                1 | 58 => "icmp",
                6 => "tcp",
                17 => "udp",
                47 => "gre",
                50 => "esp",
                51 => "ah",
                132 => "sctp",
                _ => "unknown",
            },
            opened: SystemTime::now(),
            duration: Duration::ZERO,
            orig: self.orig,
            dst: self.dst,
            resolved,
            assertion: ClientAssertion::default(),
            service: "-",
            // This is an observation of the first packet, not a byte counter
            // or a claim that an allowed packet reached its destination.
            bytes_tx: 0,
            bytes_rx: 0,
            decision: PolicyDecision {
                action,
                rule: "default".to_string(),
            },
            error: None,
        }
    }
}

/// Bounded LRU, with a sliding idle window. A live burst is one observation;
/// an idle flow is recorded anew. Eviction can produce an extra record, never
/// suppress a new flow. Both indices are bounded and updates are O(log n).
#[derive(Default)]
struct Flows {
    seen: BTreeMap<Flow, Instant>,
    expiry: BTreeSet<(Instant, Flow)>,
}

impl Flows {
    fn observe(&mut self, flow: Flow, now: Instant) -> bool {
        while let Some(&(last, key)) = self.expiry.first() {
            if now.duration_since(last) < FLOW_IDLE {
                break;
            }
            self.expiry.pop_first();
            self.seen.remove(&key);
        }
        let previous = self.seen.insert(flow, now);
        if let Some(last) = previous {
            self.expiry.remove(&(last, flow));
        }
        self.expiry.insert((now, flow));
        if self.seen.len() > MAX_FLOWS {
            let (_, key) = self.expiry.pop_first().unwrap();
            self.seen.remove(&key);
        }
        previous.is_none()
    }
}

fn aligned(n: usize) -> usize {
    (n + 3) & !3
}

/// Walk every aligned message and attribute in a datagram, not just the first
/// packet of an NFLOG batch. Malformed framing is an observable loop failure.
fn packets(mut bytes: &[u8], group: u16) -> io::Result<Vec<Flow>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed NFLOG message");
    let mut flows = Vec::new();
    while !bytes.is_empty() {
        if bytes.len() < 16 {
            return Err(invalid());
        }
        let length = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as usize;
        if length < 16 || aligned(length) > bytes.len() {
            return Err(invalid());
        }
        let message = &bytes[16..length];
        let kind = u16::from_ne_bytes(bytes[4..6].try_into().unwrap());
        bytes = &bytes[aligned(length)..];
        if kind == NLMSG_DONE {
            continue;
        }
        if kind != NFULNL_PACKET || message.len() < 4 {
            return Err(invalid());
        }
        if message[1] != 0 || u16::from_be_bytes([message[2], message[3]]) != group {
            return Err(invalid());
        }
        let mut attrs = &message[4..];
        while !attrs.is_empty() {
            if attrs.len() < 4 {
                return Err(invalid());
            }
            let size = u16::from_ne_bytes([attrs[0], attrs[1]]) as usize;
            let kind = u16::from_ne_bytes([attrs[2], attrs[3]]) & 0x3fff;
            if size < 4 || aligned(size) > attrs.len() {
                return Err(invalid());
            }
            if kind == PAYLOAD
                && let Some(flow) = parse_ip(&attrs[4..size])
            {
                flows.push(flow);
            }
            attrs = &attrs[aligned(size)..];
        }
    }
    Ok(flows)
}

/// Only headers, never application bytes. Later fragments have no ports and
/// are skipped rather than invented as separate port-zero UDP flows. IPv6
/// extension lengths are checked against the copied prefix at every step.
fn parse_ip(bytes: &[u8]) -> Option<Flow> {
    let (orig, dst, mut protocol, mut offset, end) = match bytes.first()? >> 4 {
        4 => {
            if bytes.len() < 20 {
                return None;
            }
            let offset = (bytes[0] & 15) as usize * 4;
            let total = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
            if offset < 20 || total < offset || bytes[6] & 0x1f != 0 || bytes[7] != 0 {
                return None;
            }
            (
                IpAddr::from(<[u8; 4]>::try_from(&bytes[12..16]).ok()?),
                IpAddr::from(<[u8; 4]>::try_from(&bytes[16..20]).ok()?),
                bytes[9],
                offset,
                total.min(bytes.len()),
            )
        }
        6 => {
            if bytes.len() < 40 {
                return None;
            }
            let total = 40 + u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
            (
                IpAddr::from(<[u8; 16]>::try_from(&bytes[8..24]).ok()?),
                IpAddr::from(<[u8; 16]>::try_from(&bytes[24..40]).ok()?),
                bytes[6],
                40,
                total.min(bytes.len()),
            )
        }
        _ => return None,
    };
    let bytes = bytes.get(..end)?;
    if orig.is_ipv6() {
        // The 512-byte copy bounds this walk even for a malicious chain.
        while matches!(protocol, 0 | 43 | 44 | 51 | 60) {
            let head = bytes.get(offset..offset + 2)?;
            let length = match protocol {
                44 => {
                    let fragment = bytes.get(offset..offset + 8)?;
                    if fragment[2] != 0 || fragment[3] & 0xf8 != 0 {
                        return None;
                    }
                    8
                }
                51 => (head[1] as usize + 2) * 4,
                _ => (head[1] as usize + 1) * 8,
            };
            bytes.get(offset..offset + length)?;
            protocol = head[0];
            offset += length;
        }
    }
    let rest = bytes.get(offset..)?;
    let (src_port, dst_port) = if matches!(protocol, 6 | 17 | 33 | 132 | 136) {
        let ports = rest.get(..4)?;
        (
            u16::from_be_bytes([ports[0], ports[1]]),
            u16::from_be_bytes([ports[2], ports[3]]),
        )
    } else {
        (0, 0)
    };
    Some(Flow {
        orig: SocketAddr::new(orig, src_port),
        dst: SocketAddr::new(dst, dst_port),
        protocol,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ipv4(protocol: u8) -> Vec<u8> {
        let mut ip = vec![0; 28];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&28u16.to_be_bytes());
        ip[9] = protocol;
        ip[12..16].copy_from_slice(&[10, 0, 0, 2]);
        ip[16..20].copy_from_slice(&[192, 0, 2, 1]);
        ip[20..24].copy_from_slice(&[0xc0, 0x01, 0x01, 0xbb]);
        ip
    }

    fn ipv6(protocol: u8, extension: &[u8]) -> Vec<u8> {
        let mut ip = vec![0; 40];
        ip[0] = 0x60;
        ip[4..6].copy_from_slice(&((extension.len() + 8) as u16).to_be_bytes());
        ip[6] = protocol;
        ip[8..24].copy_from_slice(&"2001:db8::1".parse::<Ipv6Addr>().unwrap().octets());
        ip[24..40].copy_from_slice(&"2001:db8::2".parse::<Ipv6Addr>().unwrap().octets());
        ip.extend_from_slice(extension);
        ip.extend_from_slice(&[0xc0, 0x01, 0x01, 0xbb, 0, 8, 0, 0]);
        ip
    }

    fn message(payload: &[u8], group: u16) -> Vec<u8> {
        let mut msg = vec![0u8; 24 + aligned(payload.len())];
        let length = msg.len() as u32;
        msg[..4].copy_from_slice(&length.to_ne_bytes());
        msg[4..6].copy_from_slice(&NFULNL_PACKET.to_ne_bytes());
        msg[16] = if payload[0] >> 4 == 4 {
            libc::AF_INET as u8
        } else {
            libc::AF_INET6 as u8
        };
        msg[18..20].copy_from_slice(&group.to_be_bytes());
        msg[20..22].copy_from_slice(&((payload.len() + 4) as u16).to_ne_bytes());
        msg[22..24].copy_from_slice(&PAYLOAD.to_ne_bytes());
        msg[24..24 + payload.len()].copy_from_slice(payload);
        msg
    }

    #[test]
    fn ipv4_options_and_first_fragments_keep_the_ports() {
        let mut ip = ipv4(17);
        let flow = parse_ip(&ip).unwrap();
        assert_eq!(flow.orig, "10.0.0.2:49153".parse().unwrap());
        assert_eq!(flow.dst, "192.0.2.1:443".parse().unwrap());
        assert_eq!(flow.protocol, 17);
        ip.splice(20..20, [0, 0, 0, 0]);
        ip[0] = 0x46;
        ip[2..4].copy_from_slice(&32u16.to_be_bytes());
        ip[6] = 0x20; // more fragments, offset zero
        assert_eq!(parse_ip(&ip), Some(flow));
        ip[7] = 1;
        assert!(parse_ip(&ip).is_none());
        ip[7] = 0;
        ip[6] = 1; // high bits of fragment offset
        assert!(parse_ip(&ip).is_none());
    }

    #[test]
    fn ipv6_walks_extensions_and_skips_noninitial_fragments() {
        let plain = parse_ip(&ipv6(17, &[])).unwrap();
        assert_eq!(plain.dst, "[2001:db8::2]:443".parse().unwrap());
        // hop-by-hop, routing, destination options, AH, fragment, UDP
        let extension = [
            43, 0, 0, 0, 0, 0, 0, 0, 60, 0, 0, 0, 0, 0, 0, 0, 51, 0, 0, 0, 0, 0, 0, 0, 44, 1, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 17, 0, 0, 1, 0, 0, 0, 0,
        ];
        let mut ip = ipv6(0, &extension);
        assert_eq!(parse_ip(&ip), Some(plain));
        ip[40 + extension.len() - 5] = 8;
        assert!(parse_ip(&ip).is_none());
        assert!(parse_ip(&ipv6(0, &[17, 255, 0, 0, 0, 0, 0, 0])).is_none());
    }

    #[test]
    fn icmp_and_other_transports_do_not_invent_ports() {
        for protocol in [1, 47, 50, 99] {
            let flow = parse_ip(&ipv4(protocol)).unwrap();
            assert_eq!((flow.orig.port(), flow.dst.port()), (0, 0));
            assert_eq!(flow.protocol, protocol);
        }
        let icmp = parse_ip(&ipv6(58, &[])).unwrap();
        assert_eq!(
            icmp.event(NetworkAction::Allow, ResolvedNames::default())
                .proto,
            "icmp"
        );
        assert_eq!(parse_ip(&ipv4(132)).unwrap().dst.port(), 443);
    }

    #[test]
    fn dccp_and_udplite_ports_are_part_of_the_flow_key() {
        for protocol in [33, 136] {
            for mut ip in [ipv4(protocol), ipv6(protocol, &[])] {
                let first = parse_ip(&ip).unwrap();
                let offset = if ip[0] >> 4 == 4 { 20 } else { 40 };
                assert_eq!(first.orig.port(), 49153);
                assert_eq!(first.dst.port(), 443);
                ip[offset + 1] += 1;
                let other_source = parse_ip(&ip).unwrap();
                ip[offset + 3] += 1;
                let other_destination = parse_ip(&ip).unwrap();
                let mut flows = Flows::default();
                let now = Instant::now();
                for flow in [first, other_source, other_destination] {
                    assert!(flows.observe(flow, now));
                    assert!(!flows.observe(flow, now));
                }
                assert!(parse_ip(&ip[..offset + 3]).is_none());
            }
        }
    }

    struct ScheduledPackets(mpsc::Receiver<(Flow, tokio::sync::oneshot::Sender<()>)>);

    impl PacketSource for ScheduledPackets {
        async fn receive(&mut self) -> io::Result<Vec<Flow>> {
            let (flow, received) = self.0.recv().await.expect("packet source stays open");
            let _ = received.send(());
            Ok(vec![flow])
        }
    }

    /// A stalled shared writer used to park the observer on an unrelated
    /// record. Packets six seconds apart then accumulated in its socket and
    /// were silently deduplicated into one when the writer recovered.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_writer_cannot_merge_packet_idle_windows() {
        let (records, mut writer) = mpsc::channel(1);
        let audit = AuditSink {
            sink: LineSink::queuing_to(records, None, &AUDIT_LABELS),
            session_id: "session".into(),
            container: "container".into(),
            generation: 1,
        };
        let flow = parse_ip(&ipv4(17)).unwrap();
        let unrelated = Flow {
            dst: "192.0.2.1:444".parse().unwrap(),
            ..flow
        };
        let seed = AuditRecord::new(
            "session",
            "another-container",
            unrelated.event(NetworkAction::Allow, ResolvedNames::default()),
        );
        audit
            .for_attachment("another-container", 2)
            .try_queue(&seed)
            .unwrap();
        let (sent, arrivals) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let observer = tokio::spawn(observe_packets(
            ScheduledPackets(arrivals),
            audit.clone(),
            Arc::new(Mutex::new(NameBindings::default())),
            NetworkAction::Allow,
            cancel.clone(),
        ));
        let deliver = |flow| {
            let sent = &sent;
            async move {
                let (seen, received) = tokio::sync::oneshot::channel();
                sent.send((flow, seen)).await.unwrap();
                tokio::time::timeout(Duration::from_secs(1), received)
                    .await
                    .expect("receiving must not wait for the writer")
                    .unwrap();
            }
        };
        deliver(unrelated).await; // Would block the old observer on the full sink.
        deliver(flow).await;
        tokio::time::advance(Duration::from_secs(6)).await;
        deliver(flow).await;
        // Even with every observation lost, both idle windows are accounted
        // for, and only this attachment owns those losses.
        let losses = audit.take_unwritten();
        assert_eq!(losses.len(), 1, "{losses:?}");
        assert!(matches!(&losses[0], OutrigError::NetworkAuditUnwritten {
            container, records: 3, ..
        } if container == "container"));
        assert!(
            audit
                .for_attachment("another-container", 2)
                .take_unwritten()
                .is_empty()
        );
        let Some(crate::line_sink::Job::Record { who, .. }) = writer.recv().await else {
            panic!("the seed record is still queued");
        };
        assert_eq!(who, (2, "another-container".to_string()));
        // Once the writer has room, the next idle window is recorded normally.
        tokio::time::advance(Duration::from_secs(6)).await;
        deliver(flow).await;
        let crate::line_sink::Job::Record { line, .. } = writer.try_recv().unwrap() else {
            panic!("an observation after recovery");
        };
        let record: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(record["id.resp_p"], 443);
        assert_eq!(record["outrig.container"], "container");
        assert!(audit.take_unwritten().is_empty());
        cancel.cancel();
        observer.await.unwrap().unwrap();
    }

    #[test]
    fn truncated_ip_headers_and_impossible_lengths_are_not_flows() {
        for ip in [ipv4(17), ipv6(17, &[]), ipv6(0, &[17, 0, 0, 0, 0, 0, 0, 0])] {
            for n in 0..ip.len() - 4 {
                assert!(parse_ip(&ip[..n]).is_none(), "prefix {n} of {ip:?}");
            }
        }
        let mut ip = ipv4(17);
        ip[0] = 0x44;
        assert!(parse_ip(&ip).is_none());
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&19u16.to_be_bytes());
        assert!(parse_ip(&ip).is_none());
        // A copied prefix need not contain the whole packet, only its headers.
        ip[2..4].copy_from_slice(&1500u16.to_be_bytes());
        assert!(parse_ip(&ip).is_some());
    }

    #[test]
    fn netlink_batches_padding_and_unknown_attributes_are_walked() {
        let mut ip = ipv4(17);
        ip.push(0); // payload attribute requires padding
        let mut batch = message(&ip, 10);
        // Add an unknown five-byte attribute with three padding bytes.
        batch.extend_from_slice(&[5, 0, 123, 0, 42, 0, 0, 0]);
        let length = batch.len() as u32;
        batch[..4].copy_from_slice(&length.to_ne_bytes());
        batch.extend_from_slice(&message(&ipv6(58, &[]), 10));
        let mut done = [0u8; 16];
        done[..4].copy_from_slice(&16u32.to_ne_bytes());
        done[4..6].copy_from_slice(&NLMSG_DONE.to_ne_bytes());
        batch.extend_from_slice(&done);
        let parsed = packets(&batch, 10).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].protocol, 17);
        assert_eq!(parsed[1].protocol, 58);
    }

    #[test]
    fn malformed_netlink_is_reported_not_silently_discarded() {
        let good = message(&ipv4(17), 10);
        for n in 1..good.len() {
            assert!(packets(&good[..n], 10).is_err());
        }
        assert!(packets(&good, 11).is_err());
        for length in [0u32, 15, u32::MAX] {
            let mut bad = good.clone();
            bad[..4].copy_from_slice(&length.to_ne_bytes());
            assert!(packets(&bad, 10).is_err());
        }
        for length in [0u16, 3, u16::MAX] {
            let mut bad = good.clone();
            bad[20..22].copy_from_slice(&length.to_ne_bytes());
            assert!(packets(&bad, 10).is_err());
        }
    }

    #[test]
    fn flow_dedup_uses_all_five_fields_and_a_sliding_idle_window() {
        let flow = parse_ip(&ipv4(17)).unwrap();
        let mut flows = Flows::default();
        let now = Instant::now();
        assert!(flows.observe(flow, now));
        assert!(!flows.observe(flow, now + Duration::from_secs(4)));
        assert!(!flows.observe(flow, now + Duration::from_secs(8)));
        assert!(flows.observe(flow, now + Duration::from_secs(13)));
        let now = now + Duration::from_secs(13);
        for changed in [
            Flow {
                orig: "10.0.0.3:49153".parse().unwrap(),
                ..flow
            },
            Flow {
                orig: "10.0.0.2:49154".parse().unwrap(),
                ..flow
            },
            Flow {
                dst: "192.0.2.2:443".parse().unwrap(),
                ..flow
            },
            Flow {
                dst: "192.0.2.1:444".parse().unwrap(),
                ..flow
            },
            Flow {
                protocol: 132,
                ..flow
            },
        ] {
            assert!(flows.observe(changed, now));
        }
        // The cache belongs to an attachment, never shared across containers.
        assert!(Flows::default().observe(flow, now));
    }

    #[test]
    fn flow_cache_and_its_expiry_index_are_bounded_and_expire_together() {
        let flow = parse_ip(&ipv4(17)).unwrap();
        let mut flows = Flows::default();
        let now = Instant::now();
        for port in 0..MAX_FLOWS + 10 {
            let flow = Flow {
                orig: SocketAddr::new(flow.orig.ip(), port as u16),
                ..flow
            };
            assert!(flows.observe(flow, now));
            assert!(flows.seen.len() <= MAX_FLOWS);
            assert_eq!(flows.seen.len(), flows.expiry.len());
        }
        assert!(flows.observe(flow, now + FLOW_IDLE));
        assert_eq!(flows.seen.len(), 1);
        assert_eq!(flows.expiry.len(), 1);
    }

    #[tokio::test]
    async fn first_observations_write_default_decisions_and_attachment_dns_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("network.jsonl");
        let audit = AuditSink::open(path.clone(), "session".into())
            .await
            .unwrap();
        let binding: Bindings = Arc::new(Mutex::new(NameBindings::default()));
        let flow = parse_ip(&ipv4(17)).unwrap();
        // Use the same name-binding lookup and AuditRecord construction as the loop.
        binding.lock().unwrap().bind(
            flow.dst.ip(),
            "quic.example",
            Duration::from_secs(60),
            Instant::now(),
        );
        let resolved = resolved_names(&binding, flow.dst.ip());
        let other: Bindings = Arc::new(Mutex::new(NameBindings::default()));
        for (container, action, names) in [
            ("one", NetworkAction::Deny, resolved),
            (
                "two",
                NetworkAction::Allow,
                resolved_names(&other, flow.dst.ip()),
            ),
        ] {
            let owner = audit.for_container(container);
            let event = flow.event(action, names);
            owner
                .write(&AuditRecord::new(
                    &owner.session_id,
                    &owner.container,
                    event,
                ))
                .await
                .unwrap();
        }
        let text = std::fs::read_to_string(path).unwrap();
        let records: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        for (record, action) in records.iter().zip(["deny", "allow"]) {
            assert_eq!(record["proto"], "udp");
            assert_eq!(record["id.resp_p"], 443);
            assert_eq!(record["conn_state"], "S0");
            assert_eq!(record["outrig.action"], action);
            assert_eq!(record["outrig.rule"], "default");
            assert_eq!(record["outrig.session_id"], "session");
            assert_eq!(record["orig_bytes"], 0);
        }
        assert_eq!(records[0]["outrig.container"], "one");
        assert_eq!(records[0]["outrig.host"], "quic.example");
        assert_eq!(records[0]["outrig.host_source"], "resolved");
        assert_eq!(records[1]["outrig.container"], "two");
        assert!(records[1].get("outrig.host").is_none());
    }

    /// Run only in a fresh disposable user/net namespace, for example:
    /// `unshare -Urn env OUTRIG_TEST_NFLOG_NETNS=1 <test-binary>
    /// --ignored --exact network::nflog::tests::kernel_nflog_round_trip`.
    /// Requires nft and CONFIG_NETFILTER_NETLINK_LOG, but not podman or a route
    /// to the internet. Tests real config ACKs, packet messages, writes, and
    /// cancellation. Ordinary unit tests never modify the caller's ruleset.
    #[tokio::test]
    #[ignore = "requires a disposable user/net namespace and nft"]
    async fn kernel_nflog_round_trip() {
        assert_eq!(std::env::var("OUTRIG_TEST_NFLOG_NETNS").as_deref(), Ok("1"));
        let control = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        request.ifr_name[0] = b'l' as _;
        request.ifr_name[1] = b'o' as _;
        request.ifr_ifru.ifru_flags = libc::IFF_UP as _;
        assert_eq!(
            unsafe { libc::ioctl(control.as_raw_fd(), libc::SIOCSIFFLAGS, &request) },
            0
        );
        // A local address outside 127/8 exercises the production rules without
        // requiring an external interface, a default route, or the internet.
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        request.ifr_ifru.ifru_addr = unsafe { std::mem::zeroed() };
        unsafe {
            request.ifr_ifru.ifru_addr.sa_family = libc::AF_INET as _;
            request.ifr_ifru.ifru_addr.sa_data[2..6].copy_from_slice(&ip.octets().map(|b| b as _));
        }
        assert_eq!(
            unsafe { libc::ioctl(control.as_raw_fd(), libc::SIOCSIFADDR, &request) },
            0
        );
        control
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let destination = SocketAddr::from((ip, control.local_addr().unwrap().port()));
        let group = 123;
        for action in [NetworkAction::Deny, NetworkAction::Allow] {
            // Already in the disposable namespace. Run the same guarded shell
            // command without nsenter, which cannot re-enter its own userns.
            let run = |cmd: Cmd| {
                let args = cmd.exec_args();
                let shell = args.iter().position(|arg| arg == "-c").unwrap();
                run_step(Cmd::new("sh").args(&args[shell..]), None)
            };
            let target = Target {
                pid: std::process::id(),
                table: "outrig_nflog_test".into(),
                marker: "unused".into(),
            };
            let NamespaceAnswer::Is((_, netns)) = namespace_id(target.pid) else {
                panic!("current namespace");
            };
            assert_eq!(
                checked_nflog_group(&run, &target, netns, Some(group)).await,
                Some(group)
            );
            let listed = std::process::Command::new("nft")
                .args(["list", "table", "inet", &target.table])
                .output()
                .unwrap();
            assert!(
                !listed.status.success(),
                "a successful probe must not publish a table"
            );
            let fd = open(group).expect("configure NFLOG in fresh namespace");
            // SAFETY: OwnedFd owns this fixed, nonblocking descriptor.
            let socket = Socket {
                group,
                fd: unsafe { AsyncFd::register(fd) }.unwrap(),
            };
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("network.jsonl");
            let audit = AuditSink::open(path.clone(), "session".into())
                .await
                .unwrap();
            let bindings: Bindings = Arc::new(Mutex::new(NameBindings::default()));
            bindings.lock().unwrap().bind(
                ip.into(),
                "local.example",
                Duration::from_secs(60),
                Instant::now(),
            );
            let cancel = CancellationToken::new();
            let task = tokio::spawn(audit_loop(
                socket,
                audit.for_container("container"),
                bindings,
                action,
                cancel.clone(),
            ));
            let script = dir.path().join("rules.nft");
            std::fs::write(
                &script,
                nft_rules("outrig_nflog_test", 4001, 53, 53, action, Some(group)),
            )
            .unwrap();
            let applied = std::process::Command::new("nft")
                .arg("-f")
                .arg(script)
                .output()
                .unwrap();
            assert!(
                applied.status.success(),
                "{}",
                String::from_utf8_lossy(&applied.stderr)
            );
            let sender = std::net::UdpSocket::bind((ip, 0)).unwrap();
            sender
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let send = || {
                let result = sender.send_to(b"probe", destination);
                if action == NetworkAction::Deny {
                    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPERM));
                } else {
                    result.unwrap();
                    let mut buf = [0u8; 64];
                    let (len, peer) = control.recv_from(&mut buf).unwrap();
                    control.send_to(&buf[..len], peer).unwrap();
                    sender.recv(&mut buf).unwrap();
                }
            };
            for _ in 0..3 {
                send();
            }
            let wait_for = |count| {
                let (path, task) = (&path, &task);
                async move {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            if std::fs::read_to_string(path)
                                .unwrap_or_default()
                                .lines()
                                .count()
                                >= count
                            {
                                break;
                            }
                            assert!(!task.is_finished(), "observer stopped before writing");
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("audit record");
                }
            };
            wait_for(1).await;
            let count = if action == NetworkAction::Allow {
                tokio::time::sleep(FLOW_IDLE + Duration::from_millis(50)).await;
                send(); // Already established, but idle: must be recorded again.
                wait_for(2).await;
                2
            } else {
                1
            };
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = std::fs::read_to_string(path).unwrap();
            assert_eq!(
                text.lines().count(),
                count,
                "burst and replies are not extra flows: {text}"
            );
            for line in text.lines() {
                let record: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(record["proto"], "udp");
                assert_eq!(record["outrig.action"], action.as_str());
                assert_eq!(record["outrig.rule"], "default");
                assert_eq!(record["outrig.host"], "local.example");
                assert_eq!(record["id.resp_p"], destination.port());
            }
            let removed = std::process::Command::new("nft")
                .args(["delete", "table", "inet", "outrig_nflog_test"])
                .status()
                .unwrap();
            assert!(removed.success());
            // Closing the socket releases its group; no PF_UNBIND or group steal.
            open(group).expect("group released after loop cancellation");
        }
    }
}
