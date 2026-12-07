"""Offline host-exec contract tests, no container required."""
import contextlib
from concurrent.futures import ThreadPoolExecutor
import os
import shutil
import signal
import subprocess
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

from outrig.plugins.host_exec import HostExec, OUTPUT_LIMIT, make


class HostExecTests(unittest.TestCase):
    def setUp(self):
        self.workspace = tempfile.TemporaryDirectory()
        self.addCleanup(self.workspace.cleanup)
        self.root = Path(self.workspace.name)

    def test_workspace_and_allowlist(self):
        subprocess.run(["git", "init", "-q", str(self.root)], check=True)
        host = HostExec(self.root, ["git"])
        result = host.run(["git", "rev-parse", "--show-prefix"])
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout.strip(), "")
        self.assertEqual(result.argv, ["git", "rev-parse", "--show-prefix"])
        with self.assertRaisesRegex(PermissionError, "ls.*git"):
            host.run(["ls"])
        with self.assertRaisesRegex(ValueError, "path separators"):
            host.run(["/usr/bin/git"])
        with self.assertRaisesRegex(TypeError, "argv"):
            host.run("git")
        with self.assertRaisesRegex(PermissionError, "outside the workspace"):
            host.run(["git", "status"], cwd="..")
        (self.root / "exit").symlink_to(self.root.parent, target_is_directory=True)
        with self.assertRaisesRegex(PermissionError, "outside the workspace"):
            host.run(["git", "status"], cwd="exit")
        with self.assertRaisesRegex(ValueError, "timeout"):
            host.run(["git"], timeout=121)

    def test_resolution_is_pinned_at_factory_and_missing_fails(self):
        with self.assertRaisesRegex(FileNotFoundError, "does not resolve"):
            HostExec(self.root, ["not-a-real-host-exec-command-957"])
        host = HostExec(self.root, ["git"])
        with patch.dict(os.environ, {"PATH": str(self.root)}):
            self.assertEqual(host.run(["git", "--version"]).returncode, 0)

    def test_factory_defaults_to_its_host_cwd_and_keeps_path_symlinks(self):
        subprocess.run(["git", "init", "-q", str(self.root)], check=True)
        with contextlib.chdir(self.root):
            host = make(allow=["git"])
        self.assertEqual(host.run(["git", "rev-parse", "--show-toplevel"]).stdout.strip(),
                         str(self.root))
        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        chosen = bin_dir / "python3"
        chosen.symlink_to(shutil.which("python3"))
        with patch.dict(os.environ, {"PATH": str(bin_dir)}):
            host = HostExec(self.root, ["python3"])
        self.assertEqual(host._programs["python3"], str(chosen))
        self.assertEqual(host.run(["python3", "-c", "print('works')"]).stdout, "works\n")

    def test_input_output_and_truncation(self):
        host = HostExec(self.root, ["cat", "python3"])
        self.assertEqual(host.run(["cat"], input="héllo").stdout, "héllo")
        result = host.run([
            "python3", "-c", "import sys; sys.stdout.write('x'*70000); "
            "sys.stderr.write('y'*70000)"
        ])
        self.assertEqual(len(result.stdout), OUTPUT_LIMIT)
        self.assertEqual(len(result.stderr), OUTPUT_LIMIT)
        self.assertTrue(result.stdout_truncated)
        self.assertTrue(result.stderr_truncated)

    @unittest.skipUnless(shutil.which("gpg") and shutil.which("git"), "requires git and gpg")
    def test_host_gpg_signs_a_commit_without_passing_a_key_to_the_call(self):
        subprocess.run(["git", "init", "-q", str(self.root)], check=True)
        home = self.root / "gnupg"
        home.mkdir(mode=0o700)
        with patch.dict(os.environ, {"GNUPGHOME": str(home)}):
            subprocess.run([
                "gpg", "--batch", "--pinentry-mode", "loopback", "--passphrase", "",
                "--quick-generate-key", "Signer <signer@example.org>", "default", "default", "0",
            ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30)
            host = HostExec(self.root, ["git"])
            for key, value in [("user.name", "Signer"), ("user.email", "signer@example.org"),
                               ("commit.gpgsign", "true")]:
                self.assertEqual(host.run(["git", "config", key, value]).returncode, 0)
            (self.root / "file").write_text("tracked")
            self.assertEqual(host.run(["git", "add", "file"]).returncode, 0)
            result = host.run(["git", "-c", "gpg.program=gpg", "commit", "-m", "signed"])
            self.assertEqual(result.returncode, 0, result.stderr)
            verified = host.run(["git", "verify-commit", "HEAD"])
            self.assertEqual(verified.returncode, 0, verified.stderr)

    def test_native_child_gets_default_sigpipe_disposition(self):
        host = HostExec(self.root, ["sh"])
        result = host.run(["sh", "-c", "kill -PIPE $$; printf survived"])
        self.assertEqual(result.returncode, -signal.SIGPIPE)
        self.assertEqual(result.stdout, "")

    def test_failed_group_publication_never_starts_allowed_program(self):
        marker = self.root / "should-not-run"
        host = HostExec(self.root, ["python3"])
        with patch("outrig.plugins.host_exec._publish_groups", side_effect=OSError("journal failed")):
            with self.assertRaisesRegex(OSError, "journal failed"):
                host.run(["python3", "-c", f"from pathlib import Path; Path({str(marker)!r}).touch()"])
        self.assertFalse(marker.exists())
        # A later healthy publication releases any pinned leader from the error path.
        host.run(["python3", "-c", "pass"])

    def test_failed_identity_and_publication_do_not_break_another_call(self):
        from outrig.plugins import host_exec

        journal = self.root / "groups"
        journal.write_text("")
        active = self.root / "active"
        release = self.root / "release"
        forbidden = self.root / "never-started"
        host = HostExec(self.root, ["python3"])
        script = (
            "import time\nfrom pathlib import Path\n"
            f"Path({str(active)!r}).touch()\n"
            f"while not Path({str(release)!r}).exists(): time.sleep(0.01)\n"
        )
        with patch.dict(os.environ, {"OUTRIG_HOST_EXEC_GROUPS": str(journal)}):
            with ThreadPoolExecutor(max_workers=1) as pool:
                first = pool.submit(host.run, ["python3", "-c", script])
                try:
                    until = time.monotonic() + 5
                    while not active.exists() and not first.done() and time.monotonic() < until:
                        time.sleep(0.01)
                    self.assertTrue(active.exists(), first.exception() if first.done() else "no start")
                    # The second gated child exists but was never registered. Even if the
                    # fallback journal write also fails, it must not contaminate _groups.
                    with patch.object(host_exec, "_start_ticks",
                                      side_effect=OSError("identity failed")):
                        with patch.object(host_exec, "_publish_groups",
                                          side_effect=OSError("publication failed")):
                            with self.assertRaisesRegex(OSError, "identity failed"):
                                host.run(["python3", "-c", f"from pathlib import Path; "
                                          f"Path({str(forbidden)!r}).touch()"])
                finally:
                    release.touch()
                result = first.result(timeout=5)
            self.assertEqual(result.returncode, 0)
            self.assertFalse(forbidden.exists())
            self.assertEqual(journal.read_text(), "")
            self.assertFalse(host_exec._groups)

    def test_failed_journal_removal_keeps_pid_pinned_until_retry(self):
        from outrig.plugins import host_exec
        journal = self.root / "groups"
        journal.write_text("")
        host = HostExec(self.root, ["python3"])
        publish = host_exec._publish_groups
        attempts = 0

        def fail_removal():
            nonlocal attempts
            attempts += 1
            if attempts == 2:
                raise OSError("removal failed")
            publish()

        with patch.dict(os.environ, {"OUTRIG_HOST_EXEC_GROUPS": str(journal)}):
            with patch.object(host_exec, "_publish_groups", side_effect=fail_removal):
                with self.assertRaisesRegex(OSError, "removal failed"):
                    host.run(["python3", "-c", "pass"])
            recorded = int(journal.read_text().split()[0])
            self.assertIn(recorded, host_exec._unpublished)
            self.assertTrue(Path(f"/proc/{recorded}/stat").exists())
            self.assertEqual(host.run(["python3", "-c", "print('ok')"]).stdout, "ok\n")
            self.assertEqual(journal.read_text(), "")
            self.assertNotIn(recorded, host_exec._unpublished)
            self.assertNotIn(recorded, host_exec._starts)

    def test_owner_death_signal_during_factory_start_does_not_deadlock(self):
        # The binding's SIGHUP handler invokes _stop_all. Deliver it synchronously while
        # the factory resolves the executable, before any call has started.
        script = """
import os, signal
from outrig.plugins import host_exec
original = host_exec.shutil.which
def signal_during_resolution(name):
    os.kill(os.getpid(), signal.SIGHUP)
    return original(name)
signal.signal(signal.SIGHUP, lambda *_: host_exec._stop_all())
host_exec.shutil.which = signal_during_resolution
host_exec.make(allow=['python3'])
print('completed')
"""
        result = subprocess.run(
            ["python3", "-c", script], capture_output=True, text=True, timeout=3,
            env={**os.environ, "PYTHONPATH": str(Path(__file__).parent)},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "completed")

    def test_timeout_kills_process_group(self):
        host = HostExec(self.root, ["python3"])
        with self.assertRaisesRegex(TimeoutError, "timed out"):
            host.run([
                "python3", "-c", "import subprocess, time; "
                "subprocess.Popen(['sleep', '60']); time.sleep(60)"
            ], timeout=0.1)
