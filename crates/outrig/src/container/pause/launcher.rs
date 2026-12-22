//! Static keepalive for images with no ENTRYPOINT. Podman's init remains
//! PID 1 and reaps orphaned exec workloads. Handle SIGTERM explicitly so this
//! program also exits promptly if it is run as PID 1 directly.

use std::ffi::c_int;

unsafe extern "C" {
    fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn pause() -> c_int;
    fn _exit(status: c_int) -> !;
}

extern "C" fn terminate(_: c_int) {
    // Async-signal-safe; no cleanup is needed and there is no check/wait race.
    unsafe { _exit(0) }
}

fn main() {
    const SIGTERM: c_int = 15;
    const SIGINT: c_int = 2;
    const SIG_ERR: usize = usize::MAX;
    unsafe {
        if signal(SIGTERM, terminate) == SIG_ERR || signal(SIGINT, terminate) == SIG_ERR {
            _exit(1);
        }
        loop {
            pause();
        }
    }
}
