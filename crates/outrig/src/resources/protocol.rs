//! Private inherited SOCK_SEQPACKET capability. No pathname socket, discovery or retries.
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use nix::libc;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(super) const VERSION: u32 = 1;
pub(super) const MAX_FRAME: usize = 16 * 1024;
pub(super) const BUDGET: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    version: u32,
    session: String,
    sequence: u64,
    body: T,
}

/// A packet has at most one pinned source descriptor. Fixed buffers bound allocation even
/// for a malicious peer. MSG_CMSG_CLOEXEC closes the exec race when receiving authority.
pub(super) struct Channel {
    fd: OwnedFd,
    session: String,
}

#[repr(C, align(8))]
struct Control([u8; 64]);

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Channel {
    pub(super) fn pair(session: &str) -> io::Result<(Self, OwnedFd)> {
        let mut fds = [-1; 2];
        // SAFETY: fds has room for the two owned descriptors returned on success.
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful socketpair transferred ownership of both descriptors.
        let (left, right) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        Ok((Self::new(left, session)?, right))
    }

    pub(super) fn new(fd: OwnedFd, session: &str) -> io::Result<Self> {
        if session.len() != 32 || !session.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("invalid resource session nonce"));
        }
        Ok(Self {
            fd,
            session: session.into(),
        })
    }

    pub(super) fn close(&self) {
        // SAFETY: shutdown borrows this socket; it never closes or recycles its descriptor.
        unsafe {
            libc::shutdown(self.fd.as_raw_fd(), libc::SHUT_RDWR);
        }
    }

    pub(super) fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub(super) fn send<T: Serialize>(
        &self,
        sequence: u64,
        body: &T,
        file: Option<&File>,
        deadline: Instant,
    ) -> io::Result<()> {
        let bytes = serde_json::to_vec(&Envelope {
            version: VERSION,
            session: self.session.clone(),
            sequence,
            body,
        })?;
        if bytes.len() > MAX_FRAME {
            return Err(invalid("resource frame exceeds 16384 bytes"));
        }
        let mut control = Control([0; 64]);
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        };
        // SAFETY: zero is valid for all unused msghdr fields.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if let Some(file) = file {
            msg.msg_control = control.0.as_mut_ptr().cast();
            msg.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as _) } as _;
            // SAFETY: the aligned control buffer has room for one cmsghdr and descriptor.
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as _) as _;
                std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), file.as_raw_fd());
            }
        }
        loop {
            wait(self.raw_fd(), libc::POLLOUT, deadline)?;
            // SAFETY: payload and optional ancillary buffer remain live until sendmsg returns.
            let n = unsafe {
                libc::sendmsg(self.raw_fd(), &msg, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)
            };
            if n == bytes.len() as isize {
                return Ok(());
            }
            if n >= 0 {
                return Err(invalid("partial resource packet"));
            }
            let e = io::Error::last_os_error();
            if !matches!(
                e.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) {
                return Err(e);
            }
        }
    }

    pub(super) fn receive<T: DeserializeOwned>(
        &self,
        sequence: u64,
        deadline: Instant,
    ) -> io::Result<(T, Option<File>)> {
        let mut bytes = [0; MAX_FRAME];
        let mut control = Control([0; 64]);
        loop {
            wait(self.raw_fd(), libc::POLLIN, deadline)?;
            let mut iov = libc::iovec {
                iov_base: bytes.as_mut_ptr().cast(),
                iov_len: bytes.len(),
            };
            // SAFETY: zero is valid for the unused msghdr fields.
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.0.as_mut_ptr().cast();
            msg.msg_controllen = control.0.len() as _;
            // SAFETY: both buffers are writable and sized by msg; recvmsg initializes them.
            let n = unsafe {
                libc::recvmsg(
                    self.raw_fd(),
                    &mut msg,
                    libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) {
                    continue;
                }
                return Err(e);
            }
            // Adopt ALL delivered descriptors before checking the envelope or truncation so a
            // malformed packet cannot leak authority. Linux closes truncated-away SCM_RIGHTS.
            let mut files = Vec::new();
            let mut bad_control = false;
            unsafe {
                let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
                while !cmsg.is_null() {
                    if (*cmsg).cmsg_level == libc::SOL_SOCKET
                        && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                    {
                        let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                        for offset in (0..len).step_by(size_of::<RawFd>()) {
                            let fd = std::ptr::read_unaligned(
                                libc::CMSG_DATA(cmsg).add(offset).cast::<RawFd>(),
                            );
                            files.push(File::from_raw_fd(fd));
                        }
                    } else {
                        bad_control = true;
                    }
                    cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
                }
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "resource supervisor disconnected",
                ));
            }
            if msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0
                || files.len() > 1
                || bad_control
            {
                return Err(invalid("oversized resource packet or descriptor list"));
            }
            let envelope: Envelope<T> = serde_json::from_slice(&bytes[..n as usize])?;
            if envelope.version != VERSION
                || envelope.session != self.session
                || envelope.sequence != sequence
            {
                return Err(invalid(
                    "resource protocol version, session or sequence mismatch",
                ));
            }
            return Ok((envelope.body, files.pop()));
        }
    }
}

pub(super) fn wait(fd: RawFd, events: i16, deadline: Instant) -> io::Result<()> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "resource operation deadline",
            ));
        }
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let ms = left.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
        // SAFETY: pfd points to one initialized pollfd.
        match unsafe { libc::poll(&mut pfd, 1, ms) } {
            0 => continue,
            n if n > 0 => return Ok(()), // HUP/ERR are consumed by the following syscall.
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    #[test]
    fn transfers_pinned_authority_and_checks_identity() {
        let (a, fd) = Channel::pair(NONCE).unwrap();
        let b = Channel::new(fd, NONCE).unwrap();
        let file = tempfile::tempfile().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        a.send(7, &"add", Some(&file), deadline).unwrap();
        let (op, received) = b.receive::<String>(7, deadline).unwrap();
        assert_eq!(op, "add");
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            file.metadata().unwrap().ino(),
            received.unwrap().metadata().unwrap().ino()
        );
        a.send(8, &"add", None, deadline).unwrap();
        assert!(b.receive::<String>(9, deadline).is_err());
    }
    #[test]
    fn stalled_or_disconnected_peer_is_bounded() {
        let (a, fd) = Channel::pair(NONCE).unwrap();
        assert_eq!(
            a.receive::<String>(0, Instant::now() + Duration::from_millis(5))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        drop(fd);
        assert_eq!(
            a.receive::<String>(0, Instant::now() + Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
    #[test]
    fn rejects_oversized_packets_before_decoding() {
        let (a, fd) = Channel::pair(NONCE).unwrap();
        let bytes = vec![b' '; MAX_FRAME + 1];
        assert_eq!(
            unsafe {
                libc::send(
                    fd.as_raw_fd(),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                    libc::MSG_NOSIGNAL,
                )
            },
            bytes.len() as isize
        );
        assert!(
            a.receive::<String>(0, Instant::now() + Duration::from_secs(1))
                .is_err()
        );
    }
    #[test]
    fn rejects_bad_version_nonce_sequence_shape_and_empty_packets() {
        for bytes in [
            format!(r#"{{"version":2,"session":"{NONCE}","sequence":0,"body":"ping"}}"#),
            r#"{"version":1,"session":"other","sequence":0,"body":"ping"}"#.into(),
            format!(r#"{{"version":1,"session":"{NONCE}","sequence":4,"body":"ping"}}"#),
            format!(
                r#"{{"version":1,"session":"{NONCE}","sequence":0,"body":"ping","extra":true}}"#
            ),
            "not json".into(),
            String::new(),
        ] {
            let (a, fd) = Channel::pair(NONCE).unwrap();
            assert_eq!(
                unsafe {
                    libc::send(
                        fd.as_raw_fd(),
                        bytes.as_ptr().cast(),
                        bytes.len(),
                        libc::MSG_NOSIGNAL,
                    )
                },
                bytes.len() as isize
            );
            assert!(
                a.receive::<String>(0, Instant::now() + Duration::from_secs(1))
                    .is_err()
            );
        }
    }
}
