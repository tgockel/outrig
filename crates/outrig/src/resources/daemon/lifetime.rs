//! Bootstrap and serving share a process lifetime and a bounded active-operation lease.
use super::super::protocol::Channel;
use nix::libc;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

pub(super) struct Lifetime {
    channel: Arc<Channel>,
    supervisor: File,
    clock: Instant,
    deadline: AtomicU64,
}
impl Lifetime {
    pub(super) fn new(channel: Arc<Channel>, supervisor: File, budget: Duration) -> Arc<Self> {
        let lifetime = Arc::new(Self {
            channel,
            supervisor,
            clock: Instant::now(),
            deadline: AtomicU64::new(0),
        });
        lifetime.arm(budget);
        lifetime
    }

    pub(super) fn start_monitor(self: &Arc<Self>) -> io::Result<()> {
        let lifetime = self.clone();
        std::thread::Builder::new()
            .name("resource-lifetime".into())
            .spawn(move || {
                // This thread starts BEFORE mounting, while the mount thread still needs caps.
                // Linux credentials are per-thread: drop this monitor's authority immediately.
                // The mount thread drops its own before it starts any serving workers.
                if super::drop_authority().is_err() {
                    std::process::exit(1);
                }
                loop {
                    if let Err(error) = lifetime.check(100)
                        && error.kind() != io::ErrorKind::Interrupted
                    {
                        std::process::exit(1);
                    }
                }
            })?;
        Ok(())
    }

    pub(super) fn arm(&self, budget: Duration) {
        let deadline = self
            .clock
            .elapsed()
            .as_millis()
            .saturating_add(budget.as_millis())
            .saturating_add(1);
        self.deadline
            .store(deadline.min(u64::MAX as u128) as u64, Ordering::Release);
    }
    pub(super) fn idle(&self) {
        self.deadline.store(0, Ordering::Release);
    }

    /// Check immediately before each mount, including after any potentially blocking setup.
    /// The monitor independently exits a stalled process without acquiring a filesystem lock.
    pub(super) fn before_mount(&self) -> io::Result<()> {
        self.check(0)
    }

    fn check(&self, milliseconds: i32) -> io::Result<()> {
        let mut descriptors = [
            libc::pollfd {
                fd: self.channel.raw_fd(),
                events: libc::POLLRDHUP,
                revents: 0,
            },
            libc::pollfd {
                fd: self.supervisor.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: both descriptors are retained by self and the array has the declared length.
        let n = unsafe {
            libc::poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as _,
                milliseconds,
            )
        };
        let poll_error = (n < 0).then(io::Error::last_os_error);
        if descriptors.iter().any(|fd| fd.revents != 0) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "resource supervisor disconnected or exited",
            ));
        }
        let deadline = self.deadline.load(Ordering::Acquire);
        if deadline != 0 && self.clock.elapsed().as_millis() >= deadline as u128 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "resource active-operation deadline",
            ));
        }
        if let Some(error) = poll_error {
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;
    fn lifetime(budget: Duration) -> (Arc<Lifetime>, std::os::fd::OwnedFd) {
        let (channel, peer) = Channel::pair("0123456789abcdef0123456789abcdef").unwrap();
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id(), 0) };
        assert!(fd >= 0);
        (
            Lifetime::new(
                Arc::new(channel),
                unsafe { File::from_raw_fd(fd as i32) },
                budget,
            ),
            peer,
        )
    }
    #[test]
    fn bootstrap_deadline_is_armed_without_a_monitor_or_serving_threads() {
        let (mut lifetime, _peer) = lifetime(Duration::from_secs(30));
        assert!(lifetime.before_mount().is_ok());
        Arc::get_mut(&mut lifetime).unwrap().clock = Instant::now() - Duration::from_secs(31);
        assert_eq!(
            lifetime.before_mount().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        lifetime.idle();
        assert!(lifetime.before_mount().is_ok());
    }
    #[test]
    fn a_closed_channel_prevents_a_later_mount_even_without_monitor_scheduling() {
        let (lifetime, peer) = lifetime(Duration::from_secs(30));
        drop(peer);
        assert_eq!(
            lifetime.before_mount().unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
    }
    #[test]
    fn write_half_eof_also_withdraws_bootstrap_authorization() {
        let (lifetime, peer) = lifetime(Duration::from_secs(30));
        assert_eq!(
            unsafe { libc::shutdown(peer.as_raw_fd(), libc::SHUT_WR) },
            0
        );
        assert_eq!(
            lifetime.before_mount().unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
    }
}
