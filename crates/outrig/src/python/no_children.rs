//! Test-host isolation: an inherited seccomp filter prevents process creation, not threads.
use std::io;

pub(super) struct Filter {
    rules: Box<[nix::libc::sock_filter]>,
}

impl Filter {
    pub(super) fn new() -> io::Result<Self> {
        use nix::libc;
        #[cfg(target_arch = "x86_64")]
        let arch = 0xc000003e;
        #[cfg(target_arch = "aarch64")]
        let arch = 0xc00000b7;
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return Err(io::Error::other(
            "test process containment is unavailable on this architecture",
        ));
        const LD: u16 = 0x20;
        const JEQ: u16 = 0x15;
        const JSET: u16 = 0x45;
        const RET: u16 = 0x06;
        const ALLOW: u32 = 0x7fff0000;
        const ERRNO: u32 = 0x00050000;
        fn statement(code: u16, k: u32) -> libc::sock_filter {
            libc::sock_filter {
                code,
                jt: 0,
                jf: 0,
                k,
            }
        }
        fn jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
            libc::sock_filter { code, jt, jf, k }
        }
        // seccomp_data: nr at 0, arch at 4, args[0] at 16. Reject alternate ABIs and clone3,
        // whose pointer-valued flags cannot be inspected by classic BPF. libc thread creation
        // falls back from ENOSYS to clone(CLONE_THREAD), which remains allowed.
        let mut rules = vec![
            statement(LD, 4),
            jump(JEQ, arch, 1, 0),
            statement(RET, ERRNO | libc::EPERM as u32),
            statement(LD, 0),
            jump(JSET, 0x40000000, 0, 1),
            statement(RET, ERRNO | libc::EPERM as u32),
        ];
        #[cfg(target_arch = "x86_64")]
        for call in [libc::SYS_fork, libc::SYS_vfork] {
            rules.extend([
                jump(JEQ, call as u32, 0, 1),
                statement(RET, ERRNO | libc::EPERM as u32),
            ]);
        }
        rules.extend([
            jump(JEQ, libc::SYS_clone3 as u32, 0, 1),
            statement(RET, ERRNO | libc::ENOSYS as u32),
            jump(JEQ, libc::SYS_clone as u32, 0, 4),
            statement(LD, 16),
            jump(JSET, libc::CLONE_THREAD as u32, 1, 0),
            statement(RET, ERRNO | libc::EPERM as u32),
            statement(RET, ALLOW),
            statement(RET, ALLOW),
        ]);
        Ok(Self {
            rules: rules.into_boxed_slice(),
        })
    }

    pub(super) fn install(&self) -> io::Result<()> {
        use nix::libc;
        let program = libc::sock_fprog {
            len: self.rules.len() as u16,
            filter: self.rules.as_ptr().cast_mut(),
        };
        // SAFETY: only async-signal-safe prctl syscalls execute after fork; storage was allocated
        // in the parent, and the kernel copies it before exec. No Rust allocation happens here.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the immutable parent-allocated array remains valid during the syscall.
        if unsafe { libc::prctl(libc::PR_SET_SECCOMP, 2, &program as *const libc::sock_fprog) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
