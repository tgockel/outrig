"""Run in the real session, not on the host. Uses only the image's Python and kernel APIs."""
import errno
import json
import mmap
import os
import resource
import signal
import sys

ROOT = "/resources/context"
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))

def expect_errno(expected, operation):
    try:
        operation()
    except OSError as error:
        assert error.errno == expected, (error, expected)
    else:
        raise AssertionError(f"expected errno {expected}")

if sys.argv[1] == "sidecar":
    assert os.getuid() == os.getgid() == 1234
    if sys.argv[2] == "owner":
        expect_errno(errno.EACCES, lambda: open(ROOT + "/file", "rb"))
    else:
        assert open(ROOT + "/file", "rb").read(1) == b"x"
    print(json.dumps({"sidecar_uid": os.getuid(), "admitted": sys.argv[2] == "other"}))
    sys.exit(0)

assert not os.path.exists("/dev/fuse"), "sandbox gained /dev/fuse"
status = dict(line.split(":", 1) for line in open("/proc/self/status") if ":" in line)
assert int(status["CapEff"], 16) == 0
assert int(status["NoNewPrivs"]) == 1
stat = os.stat(ROOT + "/file")
assert (stat.st_uid, stat.st_gid) == (os.getuid(), os.getgid())
assert stat.st_mode & 0o7777 == 0o444
expect_errno(errno.EROFS, lambda: open(ROOT + "/new", "wb"))
expect_errno(errno.EACCES, lambda: open(ROOT + "/denied", "rb").read())
expect_errno(errno.ENOENT, lambda: os.stat(ROOT + "/added"))
assert sorted(os.listdir(ROOT)) == ["denied", "file", "health"]
f = open(ROOT + "/file", "rb", buffering=0)
assert os.pread(f.fileno(), 1, 0) == b"x"
expect_errno(errno.ENODEV, lambda: mmap.mmap(f.fileno(), 4096, flags=mmap.MAP_SHARED, prot=mmap.PROT_READ))
# A fork lets us observe SIGBUS directly, rather than infer it from podman's exit-code mapping.
ready_r, ready_w = os.pipe()
go_r, go_w = os.pipe()
pid = os.fork()
if pid == 0:
    os.close(ready_r)
    os.close(go_w)
    mapping = mmap.mmap(f.fileno(), 4096, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
    assert mapping[0] == ord("x")  # fault the page BEFORE revocation
    os.write(ready_w, b"1")
    if os.read(go_r, 1) != b"p":
        os._exit(2)
    # Re-fault after the direct-I/O/live-edit checks. No other FUSE operation may intervene
    # between this confirmation and revocation, or it could explain a cache eviction.
    assert mapping[0] in (ord("x"), ord("y"))
    os.write(ready_w, b"2")
    os.close(ready_w)
    if os.read(go_r, 1) != b"r":
        os._exit(2)
    value = mapping[0]
    os._exit(3)  # a surviving old page is a failed contract, whatever its byte
os.close(ready_w)
os.close(go_r)
try:
    assert os.read(ready_r, 1) == b"1"
    print(json.dumps({"op": "mapped", "uid": os.getuid(), "gid": os.getgid(),
                      "owner": [stat.st_uid, stat.st_gid]}), flush=True)
    assert sys.stdin.readline().strip() == "changed"
    assert os.pread(f.fileno(), 1, 0) == b"y"
    print(json.dumps({"op": "direct-read-live"}), flush=True)
    assert sys.stdin.readline().strip() == "added"
    assert open(ROOT + "/added", "rb").read(1) == b"a"
    assert sorted(os.listdir(ROOT)) == ["added", "denied", "file", "health"]
    os.write(go_w, b"p")
    assert os.read(ready_r, 1) == b"2"
    print(json.dumps({"op": "added-visible"}), flush=True)
    assert sys.stdin.readline().strip() == "revoked"
    # The very first filesystem access after the acknowledgement is through the old mapping.
    os.write(go_w, b"r")
    _, status = os.waitpid(pid, 0)
    pid = None
    assert os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGBUS, status
    expect_errno(errno.ESTALE, lambda: os.pread(f.fileno(), 1, 0))
    expect_errno(errno.ENOENT, lambda: os.stat(ROOT + "/file"))
    assert os.listdir(ROOT) == ["health"]
    print(json.dumps({"op": "revoked", "old_fd_errno": errno.ESTALE, "private_mapping_signal": "SIGBUS"}), flush=True)
finally:
    os.close(go_w)
    os.close(ready_r)
    if pid is not None:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
