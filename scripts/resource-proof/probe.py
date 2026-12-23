#!/usr/bin/env python3
"""Opt-in #1172 proof. See README.md; --run is required, and started tests never skip."""
import argparse
import errno
import json
import os
from pathlib import Path
import select
import shutil
import signal
import subprocess
import sys
import time
import uuid

HERE = Path(__file__).resolve().parent
TIMEOUT = 30
VERSION = 1
# Version 1 journals predate the start-authorization barrier and cannot prove this invariant.
JOURNAL_VERSION = 2
STAGES = (
    "prepared", "hello", "mounted", "session-spawned", "session-starting", "session",
    "mapped", "added", "revoked", "dead", "owner-refused",
)


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def run(argv, *, check=True, timeout=TIMEOUT, **kwargs):
    command = [str(a) for a in argv]
    # Podman may reexec a child even for an inspection. Killing just subprocess.run's
    # wrapper on timeout would leave that child behind, possibly holding a storage lock.
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, start_new_session=True, **kwargs) as child:
        try:
            stdout, stderr = child.communicate(timeout=timeout)
        except BaseException:
            if child.returncode is None:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            child.communicate(timeout=5)
            raise
        result = subprocess.CompletedProcess(command, child.returncode, stdout, stderr)
    if check and result.returncode:
        raise RuntimeError(f"{argv}: exit {result.returncode}\n{result.stderr}")
    return result


def text(path):
    try:
        return Path(path).read_text().strip()
    except OSError as error:
        return f"unavailable: {error}"


def identity(pid):
    # comm can contain spaces and ')'; starttime is field 22, after the final ')'.
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return {"pid": pid, "start": fields[19],
            "boot": text("/proc/sys/kernel/random/boot_id")}


def same_process(record):
    try:
        return identity(record["pid"]) == record
    except FileNotFoundError:
        return False


def signal_record(record, sig):
    # Pin first, then recheck identity: never signal a recycled PID.
    try:
        fd = os.pidfd_open(record["pid"])
    except ProcessLookupError:
        return
    try:
        if same_process(record):
            try:
                signal.pidfd_send_signal(fd, sig)
            except ProcessLookupError:
                pass
    finally:
        os.close(fd)


def wait_record(record, timeout):
    try:
        fd = os.pidfd_open(record["pid"])
    except ProcessLookupError:
        return True
    try:
        return not same_process(record) or bool(select.select([fd], [], [], timeout)[0])
    finally:
        os.close(fd)


def frame(child, nonce, op):
    child.stdin.write((json.dumps({"version": VERSION, "nonce": nonce, "op": op}) + "\n").encode())
    child.stdin.flush()


class ChildEOF(RuntimeError):
    pass


def read_line(child, timeout=TIMEOUT):
    deadline = time.monotonic() + timeout
    data = bytearray()
    while len(data) < 4096:
        left = deadline - time.monotonic()
        require(left > 0 and select.select([child.stdout], [], [], left)[0],
                f"timed out reading {child.args}")
        byte = os.read(child.stdout.fileno(), 1)
        if not byte:
            raise ChildEOF(f"EOF from {child.args}; see child stderr log")
        data.extend(byte)
        if byte == b"\n":
            return json.loads(data)
    raise RuntimeError("oversized child frame")


def expect(child, nonce, op, timeout=TIMEOUT):
    message = read_line(child, timeout)
    require(message.get("version") == VERSION and message.get("nonce") == nonce
            and message.get("op") == op, f"bad handshake/reply: {message}")
    return message


def namespace_action(args):
    # Fresh, single-threaded child. Enter user first, establish mapped root, then mount.
    # Both descriptors were pinned while the actual daemon was alive; neither is a PID lookup.
    os.setns(int(args[0]), os.CLONE_NEWUSER)
    os.setgid(0)
    os.setuid(0)
    os.setns(int(args[1]), os.CLONE_NEWNS)
    action, mount = args[2:4]
    if action == "read":
        try:
            data = (Path(mount) / "health").read_bytes()
            print(json.dumps({"data": data.decode()}))
        except OSError as error:
            print(json.dumps({"errno": error.errno}))
    elif action == "mountinfo":
        print(Path("/proc/self/mountinfo").read_text(), end="")
    elif action == "unmount":
        run(["umount", "--", mount])
    else:
        raise RuntimeError(action)


def mount_row(mountinfo, mount, nonce):
    # Temporary paths are under a validated whitespace-free parent, so no mountinfo decoding
    # is needed. Check both mountpoint AND our nonce-derived source, never mountpoint alone.
    rows = [line for line in mountinfo.splitlines() if line.split()[4] == str(mount)]
    if not rows:
        return None
    require(len(rows) == 1, "stacked mount: refusing cleanup")
    fields = rows[0].split(" - ")[1].split()
    require(fields[:2] == ["fuse", f"outrig-resource-proof-{nonce}"],
            "mount identity mismatch: refusing cleanup")
    return rows[0]


class Probe:
    def __init__(self, args):
        self.args = args
        self.root = args.output.resolve()
        require(not self.root.exists(), "output directory must not already exist")
        require(not any(c.isspace() or c == "\\" for c in str(self.root)),
                "use a whitespace/backslash-free output path")
        self.root.mkdir(mode=0o700, parents=True)
        self.report = {"version": JOURNAL_VERSION, "owner": os.getuid(), "cases": [],
                       "supervisor": identity(os.getpid()), "selected_cases": args.case, "complete": False}
        self.children = []
        self.namespaces = {}
        self.pidfds = []
        self.writers = []
        self.current = None
        self.save()

    def save(self):
        temporary = self.root / "state.tmp"
        with temporary.open("w") as output:
            json.dump(self.report, output, indent=2)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        temporary.replace(self.root / "state.json")
        directory = os.open(self.root, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)

    def stage(self, stage):
        self.current["stage"] = stage
        self.save()
        print(f"{self.current['label']}: {stage}", flush=True)
        if self.args.fail_after == stage:
            raise RuntimeError(f"injected failure after {stage}")
        if self.args.pause_after == stage:
            signal.pause()  # fault driver sends SIGTERM at this exact boundary

    def child(self, name, argv, **kwargs):
        # Logs stay off the protocol pipe and cannot fill an unread stderr pipe.
        log = (self.root / f"{self.current['label']}-{name}.stderr").open("wb")
        try:
            child = subprocess.Popen([str(a) for a in argv], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=log, bufsize=0,
                                     start_new_session=True, **kwargs)
        finally:
            log.close()
        child.proof_nonce = self.current["nonce"]
        self.children.append(child)
        if name == "session":
            # This boundary deliberately has no creator identity in the journal. The fault
            # driver can hold the unrecorded child across recovery, then let it consume EOF.
            print(f"session-creator: {child.pid}", flush=True)
            self.stage("session-spawned")
        self.current.setdefault("processes", []).append(identity(child.pid))
        self.save()
        return child

    def ns(self, action):
        user, mount = self.namespaces[self.current["nonce"]]
        return run([sys.executable, __file__, "--namespace-action", user, mount,
                    action, self.current["mount"]], pass_fds=(user, mount)).stdout

    def host_view(self):
        mount = Path(self.current["mount"])
        # Both a metadata/statfs check and listing succeed on the empty underlying directory.
        os.statvfs(mount)
        entries = list(mount.iterdir())
        require(not entries, f"host unexpectedly sees the FUSE tree: {entries}")
        return {"statvfs": "success", "entries": []}

    def preflight(self):
        info = json.loads(run(["podman", "info", "--format", "json"]).stdout)
        require(info["host"]["security"]["rootless"] and not info["host"]["serviceIsRemote"],
                "requires local rootless Podman")
        require(os.getuid() != 0, "run as the rootless Podman user")
        require(hasattr(os, "setns") and hasattr(os, "pidfd_open"), "requires Linux Python >=3.12 with setns and pidfd_open")
        require(self.args.outrig.is_absolute() and os.access(self.args.outrig, os.X_OK),
                "--outrig must name an absolute executable")
        self.report["host"] = {"podman": info, "kernel": os.uname().release,
            "os": text("/etc/os-release"), "fuse_conf": text("/etc/fuse.conf"),
            "fusermount3": shutil.which("fusermount3"),
            "apparmor_restrict_userns": text("/proc/sys/kernel/apparmor_restrict_unprivileged_userns"),
            "apparmor_profile": text("/proc/self/attr/current"),
            "selinux_enforce": text("/sys/fs/selinux/enforce")}
        # Establish and record Podman's existing namespace BEFORE making any FUSE mount.
        self.report["namespace"] = run(["podman", "unshare", "readlink", "/proc/self/ns/mnt"]).stdout.strip()
        self.save()
        # No implicit pull. The caller chooses an existing Python image (commands in README).
        run(["podman", "image", "exists", self.args.image])
        run(["podman", "image", "exists", self.args.sidecar_image])
        self.report["images"] = json.loads(run(["podman", "image", "inspect",
            self.args.image, self.args.sidecar_image]).stdout)
        require(self.report["images"][1]["Config"]["User"] == "1234:1234",
                "sidecar fixture must declare USER 1234:1234")
        self.save()

    def case(self, label):
        mode = "owner" if label == "owner" else "other"
        nonce = uuid.uuid4().hex
        root = self.root / label
        root.mkdir()
        mount = root / "mount"
        source = root / "source"
        mount.mkdir()
        source.mkdir()
        for name, byte in [("file", b"x"), ("added", b"a"), ("denied", b"d")]:
            (source / name).write_bytes(byte * 4096)
        # Keep a writer admitted before the fixture is made read-only and differently owned.
        # A live host edit must be visible through an existing direct-I/O descriptor.
        writer = (source / "file").open("r+b", buffering=0)
        self.writers.append(writer)
        (source / "file").chmod(0o444)
        (source / "denied").chmod(0)
        # Different source ownership must not leak into policy-pinned FUSE attributes.
        run(["podman", "unshare", "chown", "1:1", source / "file"])
        case = {"mode": mode, "label": label, "nonce": nonce, "mount": str(mount),
                "session_id": f"resource-proof-{nonce}", "clean": False}
        self.current = case
        self.report["cases"].append(case)
        self.stage("prepared")
        # No fusermount in the daemon's PATH. We do not rename helpers or edit fuse.conf.
        daemon = self.child("daemon", ["podman", "unshare", "/usr/bin/env", "PATH=/nonexistent",
            self.args.outrig, "__resource-proof-daemon", nonce, mount, source, mode, "v1"])
        frame(daemon, nonce, "hello")
        hello = expect(daemon, nonce, "hello")
        pid = hello["pid"]
        require(type(pid) is int and pid > 1 and pid != os.getpid(), "invalid daemon PID")
        case["daemon"] = identity(pid)
        pidfd = os.pidfd_open(pid)
        self.pidfds.append(pidfd)
        require(identity(pid) == case["daemon"], "daemon changed during pinning")
        userfd = os.open(f"/proc/{pid}/ns/user", os.O_RDONLY)
        mountfd = os.open(f"/proc/{pid}/ns/mnt", os.O_RDONLY)
        self.namespaces[nonce] = (userfd, mountfd)
        require(os.readlink(f"/proc/{pid}/ns/mnt") == self.report["namespace"], "daemon not in existing Podman namespace")
        self.stage("hello")
        frame(daemon, nonce, "mount")
        expect(daemon, nonce, "ready")
        case["daemon_status"] = text(f"/proc/{pid}/status")
        fields = dict(line.split(":", 1) for line in case["daemon_status"].splitlines())
        for key in ("CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"):
            require(int(fields[key], 16) == 0, f"daemon retains {key}")
        require(int(fields["NoNewPrivs"]) == 1, "daemon lacks no-new-privileges")
        case["uid_map"] = text(f"/proc/{pid}/uid_map")
        case["gid_map"] = text(f"/proc/{pid}/gid_map")
        case["mountinfo"] = mount_row(self.ns("mountinfo"), mount, nonce)
        require(case["mountinfo"], "resource mount missing")
        for option in ("ro", "nosuid", "nodev", "noexec"):
            require(option in case["mountinfo"].split()[5].split(","), f"missing mount option {option}")
        require(("allow_other" in case["mountinfo"]) == (mode == "other"), "allow_other mismatch")
        case["host_live"] = self.host_view()
        case["namespace_live"] = json.loads(self.ns("read"))
        require(case["namespace_live"] == {"data": "ok"}, "namespace health check failed")
        self.stage("mounted")
        session = self.child("session", [self.args.outrig, "__resource-proof-session", nonce,
            mount, root / "logs", self.report["images"][0]["Id"], self.report["images"][1]["Id"], "await-start"])
        # child() must finish its durable save before this child may call SessionBuilder::start.
        frame(session, nonce, "start")
        self.stage("session-starting")
        try:
            expect(session, nonce, "session-ready", timeout=180)
        except ChildEOF:
            # Some OCI runtimes stat the bind after switching credentials. Even a keep-id
            # consumer then cannot START without allow_other. This is a measured denial, not
            # a skipped positive test or permission to weaken the sandbox.
            error = (self.root / f"{label}-session.stderr").read_text()
            require(mode == "owner" and session.wait(timeout=TIMEOUT) != 0
                    and "Permission denied" in error and "crun" in error,
                    f"unexpected session startup failure: {error}")
            case["consumer_start"] = {"outcome": "refused", "diagnostic": error}
            signal.pidfd_send_signal(pidfd, signal.SIGKILL)
            require(select.select([pidfd], [], [], TIMEOUT)[0], "daemon did not die")
            daemon.wait(timeout=TIMEOUT)
            case["host_dead"] = self.host_view()
            case["namespace_dead"] = json.loads(self.ns("read"))
            require(case["namespace_dead"] == {"errno": errno.ENOTCONN}, "dead mount not observable")
            require(mount_row(self.ns("mountinfo"), mount, nonce), "daemon automatically unmounted")
            self.stage("owner-refused")
            self.cleanup_case(case)
            return
        case["consumer_start"] = {"outcome": "started"}
        name = f"outrig-{case['session_id']}"
        sidecar = name + "-mcp-reader"
        case["containers"] = json.loads(run(["podman", "inspect", name, sidecar]).stdout)
        for container in case["containers"]:
            require(not container["HostConfig"].get("Devices"), "consumer gained a device")
            require(not container["HostConfig"].get("CapAdd"), "consumer gained a capability")
        self.stage("session")
        consumer_code = (HERE / "consumer.py").read_text()
        case["sidecar"] = json.loads(run(["podman", "exec", sidecar, "python3", "-c", consumer_code, "sidecar", mode]).stdout)
        consumer = self.child("consumer", ["podman", "exec", "-i", name, "python3", "-u", "-c", consumer_code, "primary"])
        case["mapped"] = read_line(consumer)
        require(case["mapped"]["op"] == "mapped", "mapping not populated")
        self.stage("mapped")
        writer.write(b"y")
        writer.close()
        consumer.stdin.write(b"changed\n")
        require(read_line(consumer)["op"] == "direct-read-live", "read used stale page cache")
        frame(daemon, nonce, "add")
        expect(daemon, nonce, "add")
        consumer.stdin.write(b"added\n")
        require(read_line(consumer)["op"] == "added-visible", "addition not visible")
        self.stage("added")
        frame(daemon, nonce, "revoke")
        expect(daemon, nonce, "revoke")
        consumer.stdin.write(b"revoked\n")
        case["revoked"] = read_line(consumer)
        require(case["revoked"]["op"] == "revoked", "revocation failed")
        require(consumer.wait(timeout=TIMEOUT) == 0, "consumer failed")
        self.stage("revoked")
        # Each case proves a different lifetime boundary. Neither relies on wrapper termination.
        if label == "other-kill":
            signal.pidfd_send_signal(pidfd, signal.SIGKILL)
            case["termination"] = "SIGKILL actual daemon via pidfd"
        else:
            daemon.stdin.close()
            case["termination"] = "supervisor-lifetime channel EOF"
        require(select.select([pidfd], [], [], TIMEOUT)[0], "actual daemon did not exit")
        daemon.wait(timeout=TIMEOUT)
        case["host_dead"] = self.host_view()
        case["namespace_dead"] = json.loads(self.ns("read"))
        require(case["namespace_dead"] == {"errno": errno.ENOTCONN}, "dead mount not observable")
        require(mount_row(self.ns("mountinfo"), mount, nonce), "daemon automatically unmounted")
        require(run(["podman", "inspect", "--format", "{{.State.Running}}", name]).stdout.strip() == "true", "consumer no longer running")
        self.stage("dead")
        frame(session, nonce, "stop")
        require(session.wait(timeout=TIMEOUT) == 0, "session did not stop cleanly")
        self.cleanup_case(case)

    def cleanup_case(self, case):
        if case["clean"]:
            return
        self.current = case
        # EOF asks the real session owner to shut down, including a start still in flight.
        own_pids = {child.pid for child in self.children if child.proof_nonce == case["nonce"]}
        for child in self.children:
            if child.pid in own_pids and child.stdin and not child.stdin.closed:
                child.stdin.close()
        for child in self.children:
            if child.pid in own_pids and child.poll() is None:
                try:
                    child.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    pass  # Identity-checked termination below; the journal remains on failure.
        if "daemon" in case:
            signal_record(case["daemon"], signal.SIGKILL)
            require(wait_record(case["daemon"], 30), "daemon did not exit; mount retained")
        # A wrapper's death cannot prove its in-flight podman command stopped. If an owner
        # cannot unwind, retain the journal/mount instead of racing a late container creation.
        for record in case.get("processes", []):
            require(wait_record(record, 180),
                    "creator did not finish after lifetime EOF; mount and journal retained")
        for child in self.children:
            if child.pid in own_pids and child.poll() is None:
                child.wait(timeout=TIMEOUT)
        sid = case["session_id"]
        for name in [f"outrig-{sid}-mcp-reader", f"outrig-{sid}"]:
            result = run(["podman", "container", "exists", name], check=False)
            require(result.returncode in (0, 1), result.stderr)
            if result.returncode == 0:
                inspected = json.loads(run(["podman", "inspect", name]).stdout)[0]
                require(inspected["Config"]["Labels"].get("org.outrig.session") == sid,
                        f"refusing unrelated container {name}")
                run(["podman", "rm", "-f", name])
        # Recovery uses the long-lived Podman namespace only if it is still the recorded one.
        namespace = run(["podman", "unshare", "readlink", "/proc/self/ns/mnt"]).stdout.strip()
        require(namespace == self.report["namespace"], "Podman namespace changed; manual recovery required")
        mountinfo = run(["podman", "unshare", "cat", "/proc/self/mountinfo"]).stdout
        if mount_row(mountinfo, case["mount"], case["nonce"]):
            run(["podman", "unshare", "umount", "--", case["mount"]])
        after = run(["podman", "unshare", "cat", "/proc/self/mountinfo"]).stdout
        require(mount_row(after, case["mount"], case["nonce"]) is None, "mount survived cleanup")
        case["clean"] = True
        self.save()

    def cleanup(self):
        errors = []
        for case in self.report["cases"]:
            try:
                self.cleanup_case(case)
            except Exception as error:
                errors.append(str(error))
        for fds in self.namespaces.values():
            for fd in fds:
                os.close(fd)
        for fd in self.pidfds:
            os.close(fd)
        for writer in self.writers:
            writer.close()
        self.report["cleanup_errors"] = errors
        self.save()
        require(not errors, "cleanup incomplete; retained state.json: " + "; ".join(errors))


def recover(root):
    root = root.resolve()
    metadata = root.stat()
    require(metadata.st_uid == os.getuid() and metadata.st_mode & 0o077 == 0,
            "recovery directory must be private and owned by this user")
    state_path = root / "state.json"
    require(not state_path.is_symlink() and state_path.stat().st_uid == os.getuid(),
            "unsafe recovery journal")
    report = json.loads(state_path.read_text())
    require(report["owner"] == os.getuid(), "recovery journal owner mismatch")
    require(report["version"] == JOURNAL_VERSION,
            "recovery requires a version-2 journal with durable start authorization; "
            "do not change an old journal's version to bypass this check")
    require(not same_process(report["supervisor"]), "proof supervisor is still alive")
    for case in report["cases"]:
        nonce, label = case["nonce"], case["label"]
        require(len(nonce) == 32 and all(c in "0123456789abcdef" for c in nonce), "invalid nonce")
        require(label in ("owner", "other-kill", "other-eof"), "invalid case")
        require(case["session_id"] == f"resource-proof-{nonce}"
                and case["mount"] == str(root / label / "mount"), "invalid recovery paths")
    probe = Probe.__new__(Probe)
    probe.root, probe.report = root, report
    probe.children, probe.namespaces, probe.pidfds, probe.writers = [], {}, [], []
    probe.cleanup()
    print(f"Recovered proof resources; retained evidence: {state_path}")


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "--namespace-action":
        namespace_action(sys.argv[2:])
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", action="store_true")
    parser.add_argument("--recover", type=Path)
    parser.add_argument("--outrig", type=Path)
    parser.add_argument("--sidecar-image", default="localhost/outrig-resource-proof-reader:1")
    parser.add_argument("--case", choices=("all", "owner", "other-kill", "other-eof"), default="all")
    parser.add_argument("--image", default="docker.io/library/python:3.13-alpine")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--fail-after", choices=STAGES)
    parser.add_argument("--pause-after", choices=STAGES)
    args = parser.parse_args()
    if args.recover:
        require(not args.run, "choose --run or --recover")
        recover(args.recover)
        return
    if not args.run or not args.outrig or not args.output:
        parser.error("explicit --run, --outrig, and --output are required")
    probe = Probe(args)
    def interrupted(sig, _frame):
        raise KeyboardInterrupt(f"signal {sig}")
    signal.signal(signal.SIGTERM, interrupted)
    try:
        probe.preflight()
        for label in (("owner", "other-kill", "other-eof") if args.case == "all" else (args.case,)):
            probe.case(label)
        probe.report["complete"] = True
    except BaseException as error:
        probe.report["failure"] = str(error)
        raise
    finally:
        # A second Ctrl-C must not skip cleanup; SIGKILL still leaves the journal for recovery.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        probe.cleanup()
    print(f"Selected local cases completed ({args.case}); evidence: {probe.root / 'state.json'}")


if __name__ == "__main__":
    main()
