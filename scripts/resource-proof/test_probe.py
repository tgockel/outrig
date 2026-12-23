"""Pure tests: no Podman, mount, daemon or image is started."""
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import probe


class ProtocolTests(unittest.TestCase):
    def test_handshake_checks_every_field(self):
        message = {"version": 1, "nonce": "test", "op": "ready"}
        with patch.object(probe, "read_line", return_value=message):
            self.assertEqual(probe.expect(None, "test", "ready"), message)
            for nonce, op in [("wrong", "ready"), ("test", "wrong")]:
                with self.assertRaises(RuntimeError):
                    probe.expect(None, nonce, op)
            message["version"] = 2
            with self.assertRaises(RuntimeError):
                probe.expect(None, "test", "ready")

    def test_frame_contains_version_and_session_nonce(self):
        class Child:
            stdin = io.BytesIO()
        child = Child()
        probe.frame(child, "nonce", "hello")
        self.assertEqual(json.loads(child.stdin.getvalue()),
                         {"version": 1, "nonce": "nonce", "op": "hello"})

    def test_reply_bound_and_eof(self):
        from types import SimpleNamespace
        def read(payload):
            read_fd, write_fd = os.pipe()
            try:
                os.write(write_fd, payload)
            finally:
                os.close(write_fd)
            with os.fdopen(read_fd, "rb", buffering=0) as output:
                return probe.read_line(SimpleNamespace(stdout=output, args=["fixture"]))
        self.assertEqual(read(b'{"op":"hello"}\n'), {"op": "hello"})
        with self.assertRaises(probe.ChildEOF):
            read(b"")
        # A frame's newline counts toward its byte bound, on both ends.
        with self.assertRaisesRegex(RuntimeError, "oversized"):
            read(b'"' + b"x" * 4094 + b'"\n')

    def test_mount_identity_refuses_other_and_stacked_mounts(self):
        good = "1 2 0:1 / /proof/mount ro - fuse outrig-resource-proof-nonce ro"
        self.assertEqual(probe.mount_row(good, "/proof/mount", "nonce"), good)
        self.assertIsNone(probe.mount_row(good, "/elsewhere", "nonce"))
        for info in [good.replace("fuse", "tmpfs"), good.replace("nonce", "other"), good + "\n" + good]:
            with self.assertRaises(RuntimeError):
                probe.mount_row(info, "/proof/mount", "nonce")

    def test_recycled_pid_is_not_signalled(self):
        with patch.object(probe.os, "pidfd_open", return_value=42), \
             patch.object(probe.os, "close"), \
             patch.object(probe, "same_process", return_value=False), \
             patch.object(probe.signal, "pidfd_send_signal") as send:
            probe.signal_record({"pid": 123}, 9)
            send.assert_not_called()

    def test_exited_process_is_not_signalled(self):
        with patch.object(probe.os, "pidfd_open", side_effect=ProcessLookupError), \
             patch.object(probe.signal, "pidfd_send_signal") as send:
            probe.signal_record({"pid": 123}, 9)
            self.assertTrue(probe.wait_record({"pid": 123}, 0))
            send.assert_not_called()

    def test_default_invocation_is_gated_before_creating_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "not-created"
            result = subprocess.run([sys.executable, probe.__file__, "--outrig", "/absent",
                                     "--output", str(output)], capture_output=True)
            self.assertEqual(result.returncode, 2)
            self.assertFalse(output.exists())

    def test_recovery_refuses_a_live_supervisor(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "state.json").write_text(json.dumps({"version": probe.JOURNAL_VERSION,
                "owner": os.getuid(), "supervisor": probe.identity(os.getpid()), "cases": []}))
            with self.assertRaisesRegex(RuntimeError, "still alive"):
                probe.recover(root)

    def test_recovery_refuses_pre_authorization_journals(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "state.json").write_text(json.dumps({"version": 1,
                "owner": os.getuid(), "supervisor": probe.identity(os.getpid()), "cases": []}))
            with self.assertRaisesRegex(RuntimeError, "durable start authorization"):
                probe.recover(root)

    def test_timed_out_helper_terminates_its_child_too(self):
        with tempfile.TemporaryDirectory() as tmp:
            record = Path(tmp) / "child.json"
            code = ("import os,time,sys,json; "
                    "pid=os.fork(); "
                    "open(sys.argv[1], 'w').write(json.dumps({'pid':os.getpid(), "
                    "'start':open('/proc/self/stat').read().rsplit(')',1)[1].split()[19], "
                    "'boot':open('/proc/sys/kernel/random/boot_id').read().strip()})) "
                    "if pid==0 else None; time.sleep(60)")
            with self.assertRaises(subprocess.TimeoutExpired):
                probe.run([sys.executable, "-c", code, str(record)], timeout=1)
            self.assertTrue(probe.wait_record(json.loads(record.read_text()), 2))

    def test_stalled_creator_prevents_container_removal_and_unmount(self):
        runner = probe.Probe.__new__(probe.Probe)
        runner.children = []
        case = {"clean": False, "processes": [{"pid": 123}]}
        with patch.object(probe, "wait_record", return_value=False), \
             patch.object(probe, "run") as run:
            with self.assertRaisesRegex(RuntimeError, "creator did not finish"):
                runner.cleanup_case(case)
            run.assert_not_called()
        self.assertFalse(case["clean"])

    def test_cleanup_never_unmounts_in_a_different_namespace(self):
        case = {"clean": False, "session_id": "resource-proof-nonce", "processes": [],
                "mount": "/proof/mount", "nonce": "nonce"}
        runner = probe.Probe.__new__(probe.Probe)
        runner.children = []
        runner.report = {"namespace": "expected"}
        calls = []
        def run(argv, **_kwargs):
            calls.append(argv)
            if argv[1:3] == ["container", "exists"]:
                return subprocess.CompletedProcess(argv, 1, "", "")
            return subprocess.CompletedProcess(argv, 0, "different\n", "")
        with patch.object(probe, "run", side_effect=run):
            with self.assertRaisesRegex(RuntimeError, "namespace changed"):
                runner.cleanup_case(case)
        self.assertFalse(case["clean"])
        self.assertFalse(any("umount" in argv for argv in calls))


if __name__ == "__main__":
    unittest.main()
