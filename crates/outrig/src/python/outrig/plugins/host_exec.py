"""A deliberately small, allowlisted subprocess interface on the host.

The grant is to the program, not its subcommands: git hooks, aliases, filter drivers and
core.sshCommand can execute arbitrary host code. Do not treat an allowed program as a sandbox.
"""

import os
from pathlib import Path
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

OUTPUT_LIMIT = 64 * 1024  # bytes, independently for stdout and stderr
DEFAULT_TIMEOUT = 30
MAX_TIMEOUT = 120

# An internal fixed trampoline, not a shell: the chosen executable still receives its
# original absolute PATH entry as argv[0]. The pipe holds it before exec until the parent
# has published its process group. EOF (parent death or failed publication) runs nothing.
_GATED_EXEC = """import os, signal, sys
fd = int(sys.argv[1])
try:
    ready = os.read(fd, 1)
finally:
    os.close(fd)
if ready != b'1':
    sys.exit(125)
# Python startup ignores these; Popen normally restores them before exec.
for name in ('SIGPIPE', 'SIGXFZ', 'SIGXFSZ'):
    signum = getattr(signal, name, None)
    if signum is not None:
        signal.signal(signum, signal.SIG_DFL)
os.execv(sys.argv[2], sys.argv[2:])
"""

# The binding's process group does not contain the isolated command groups. Its shutdown
# hook calls _stop_all before the binding group is signaled, including on owner death.
_groups = set()  # direct Popen leaders, each also the group id of its command
_starts = {}  # Linux start ticks of those leaders; detects recycled PGIDs after binding death
_unpublished = {}  # leaders retained unreaped until a failed journal removal succeeds
_groups_lock = threading.Lock()
_closing = False


def _start_ticks(pid):
    # Field 22 of /proc/<pid>/stat, after "pid (comm) state ...". A still-unreaped
    # leader (including a zombie) has this identity even if its group has no members.
    stat = Path(f"/proc/{pid}/stat").read_text()
    return int(stat.rsplit(")", 1)[1].split()[19])


def _publish_groups():
    """Atomically give Rust's hard stop a snapshot, without a pipe the owner must drain.

    The binding is not a subreaper: adopted children with new groups cannot be selectively
    reaped without stealing other hosted libraries' exit statuses. The journal preserves the
    per-call groups when SIGKILL prevents Python's normal cleanup from running.
    """
    path = os.environ.get("OUTRIG_HOST_EXEC_GROUPS")
    if path is None:
        return  # A programmatic use of this factory outside the supervised bindings process.
    fd, temporary = tempfile.mkstemp(prefix=".host-exec-", dir=os.path.dirname(path))
    try:
        with os.fdopen(fd, "w") as output:
            output.write("".join(f"{pgid} {_starts[pgid]}\n" for pgid in sorted(_groups)))
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def _forget_group(process):
    """Unpublish before reaping: a failed write must not free a recorded PGID for reuse."""
    with _groups_lock:
        _groups.discard(process.pid)
        try:
            _publish_groups()
        except BaseException:
            _groups.add(process.pid)
            _unpublished[process.pid] = process  # keep the exited leader's PID allocated
            raise
        _starts.pop(process.pid, None)  # the unreaped leader still pins this PID
    process.wait()


def _retry_unpublished():
    """Release retained leaders on the next call once the journal works again."""
    with _groups_lock:
        retained = tuple(_unpublished.items())
    for pid, process in retained:
        with _groups_lock:
            if pid not in _unpublished:
                continue
            _groups.discard(pid)
            try:
                _publish_groups()
            except BaseException:
                _groups.add(pid)
                raise
            del _unpublished[pid]
            _starts.pop(pid, None)  # remove before wait can make this PID reusable
        process.wait()


def _kill_group(pgid):
    try:
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def _stop_all():
    """Called by binding.py on SIGTERM, parent death, and protocol EOF."""
    global _closing
    with _groups_lock:
        _closing = True
        for pgid in _groups:
            _kill_group(pgid)


class Completed:
    """A process result. stdout and stderr are UTF-8 with replacement."""

    def __init__(self, argv, returncode, stdout, stderr, stdout_truncated, stderr_truncated):
        self.argv = argv
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr
        self.stdout_truncated = stdout_truncated
        self.stderr_truncated = stderr_truncated


def _capture(process, data, timeout):
    """Drain both pipes and feed stdin without ever accumulating unbounded output."""
    outputs = {process.stdout: bytearray(), process.stderr: bytearray()}
    lengths = {pipe: 0 for pipe in outputs}
    deadline = time.monotonic() + timeout
    with selectors.DefaultSelector() as selector:
        for pipe in outputs:
            os.set_blocking(pipe.fileno(), False)
            selector.register(pipe, selectors.EVENT_READ)
        if data is not None:
            os.set_blocking(process.stdin.fileno(), False)
            selector.register(process.stdin, selectors.EVENT_WRITE)
        offset = 0
        while selector.get_map():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"host-exec timed out after {timeout} seconds")
            for key, _ in selector.select(remaining):
                pipe = key.fileobj
                if pipe is process.stdin:
                    try:
                        written = (
                            os.write(pipe.fileno(), data[offset:offset + 65536])
                            if offset < len(data) else 0
                        )
                    except BrokenPipeError:
                        written = 0
                    offset += written
                    if not written or offset == len(data):
                        selector.unregister(pipe)
                        pipe.close()
                else:
                    chunk = os.read(pipe.fileno(), 65536)
                    if not chunk:
                        selector.unregister(pipe)
                        pipe.close()
                    else:
                        lengths[pipe] += len(chunk)
                        room = OUTPUT_LIMIT - len(outputs[pipe])
                        outputs[pipe].extend(chunk[:room])
    # Observe exit without reaping. The leader pins its PGID until _forget_group has
    # successfully removed its journal entry, even when an I/O error interrupts cleanup.
    while (remaining := deadline - time.monotonic()) > 0:
        if os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None:
            break
        time.sleep(min(remaining, 0.01))
    else:
        raise TimeoutError(f"host-exec timed out after {timeout} seconds")
    return [(bytes(outputs[pipe]).decode("utf-8", "replace"), lengths[pipe] > OUTPUT_LIMIT)
            for pipe in (process.stdout, process.stderr)]


class HostExec:
    """Run only the named programs on the host as the user, within the workspace."""

    def __init__(self, workspace, allow):
        self._workspace = Path(workspace).resolve(strict=True)
        self._allow = tuple(allow)
        self._programs = {}
        for name in self._allow:
            if not isinstance(name, str) or not name or "/" in name or "\\" in name or "\0" in name:
                raise ValueError(f"host-exec invalid program name: {name!r}")
            resolved = shutil.which(name)
            if resolved is None:
                raise FileNotFoundError(
                    f"host-exec allowed program {name!r} does not resolve on the host PATH"
                )
            # Keep the PATH entry's symlink and basename: rustup and virtualenv dispatch
            # according to how their executable was invoked.
            self._programs[name] = os.path.abspath(resolved)
        if not self._programs:
            raise ValueError("host-exec requires a nonempty allow list")

    def run(self, argv, *, input=None, cwd=None, timeout=None):
        """Run argv without a shell. input is optional text; output is bounded text."""
        if type(argv) is not list or not argv or any(type(arg) is not str for arg in argv):
            raise TypeError("host-exec argv must be a nonempty list of strings, not a string")
        if any("\0" in arg for arg in argv):
            raise ValueError("host-exec argv contains a NUL byte")
        name = argv[0]
        if "/" in name or "\\" in name or "\0" in name:
            raise ValueError(
                f"host-exec argv[0] must be a program name without path separators: {name!r}"
            )
        if name not in self._programs:
            raise PermissionError(
                f"host-exec program {name!r} is not allowed; allow = {list(self._allow)!r}"
            )
        if cwd is None:
            directory = self._workspace
        elif type(cwd) is not str:
            raise TypeError("host-exec cwd must be a path string")
        else:
            path = Path(cwd)
            directory = (self._workspace / path).resolve(strict=True)
        if not directory.is_relative_to(self._workspace) or not directory.is_dir():
            raise PermissionError(
                f"host-exec cwd {str(directory)!r} is outside the workspace or not a directory"
            )
        if input is not None and type(input) is not str:
            raise TypeError("host-exec input must be text or None")
        if timeout is None:
            timeout = DEFAULT_TIMEOUT
        if type(timeout) not in (int, float) or not 0 < timeout <= MAX_TIMEOUT:
            raise ValueError(f"host-exec timeout must be between 0 and {MAX_TIMEOUT} seconds")
        data = input.encode("utf-8") if input is not None else None
        _retry_unpublished()
        # Hold the registry lock across spawn and registration: shutdown cannot miss a
        # command whose group exists but has not yet been recorded. Worker threads run calls;
        # binding.py's shutdown handler runs on the main thread.
        read_fd, write_fd = os.pipe()
        process = None
        registered = False
        try:
            with _groups_lock:
                if _closing:
                    raise RuntimeError("host-exec binding is shutting down")
                process = subprocess.Popen(
                    [sys.executable, "-I", "-c", _GATED_EXEC, str(read_fd),
                     self._programs[name], *argv[1:]], cwd=directory,
                    stdin=subprocess.PIPE if data is not None else subprocess.DEVNULL,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
                    pass_fds=(read_fd,),
                )
                os.close(read_fd)
                read_fd = None
                _starts[process.pid] = _start_ticks(process.pid)
                _groups.add(process.pid)
                registered = True
                _publish_groups()
                os.write(write_fd, b"1")
        except BaseException:
            # The gated child cannot exec the allowed program before the journal exists.
            if process is not None:
                _kill_group(process.pid)
                try:
                    if registered:
                        # It may already be in the journal. Keep its PID pinned if
                        # removing that entry fails, just like normal call cleanup.
                        _forget_group(process)
                    else:
                        # No journal entry can name this gated child. In particular, an
                        # identity-read failure must not add a PID with no start ticks to
                        # _groups: that would break other concurrent calls' publications.
                        with _groups_lock:
                            _starts.pop(process.pid, None)
                        process.wait()
                finally:
                    for pipe in (process.stdin, process.stdout, process.stderr):
                        if pipe is not None:
                            pipe.close()
            raise
        finally:
            if read_fd is not None:
                os.close(read_fd)
            os.close(write_fd)
        try:
            (stdout, out_cut), (stderr, err_cut) = _capture(process, data, timeout)
        finally:
            # Kill descendants even when the leader exited: they may have closed the pipes.
            with _groups_lock:
                _kill_group(process.pid)
            try:
                _forget_group(process)
            finally:
                for pipe in (process.stdin, process.stdout, process.stderr):
                    if pipe is not None:
                        pipe.close()
        return Completed(argv, process.returncode, stdout, stderr, out_cut, err_cut)


def make(workspace=".", allow=()):
    """Resolve the host workspace and program paths once, before serving any calls."""
    return HostExec(workspace, allow)
