"""Offline tests for the GitHub plugin's credential and object boundary."""
import os
import subprocess
import sys
import types
import unittest
from unittest.mock import patch

from outrig.plugins import _description
from outrig.plugins import github as plugin

TOKEN = "test-host-credential-936"


def operation(name="list_for_repo", result=None, error=None):
    class Operation:
        group = "issues"
        __doc__ = "An operation.\nCall options: raw_"
        defaults = {}
        sparams = {}
        route_params = ("owner", "repo", "path")

        def _bind(self, args, kwargs):
            fields = [name for name in self.route_params if name not in self.defaults]
            kwargs.update(zip(fields, args))
            return kwargs

        def __call__(self, *args, **kwargs):
            if error:
                raise error
            return result

    op = Operation()
    op.name = name
    return op


class GitHubTests(unittest.TestCase):
    def test_token_precedence(self):
        with patch.dict(os.environ, {"GH_TOKEN": " first ", "GITHUB_TOKEN": "second"}, clear=True):
            with patch.object(subprocess, "run") as run:
                self.assertEqual(plugin._token(), "first")
                run.assert_not_called()
        with patch.dict(os.environ, {"GH_TOKEN": "", "GITHUB_TOKEN": "second"}, clear=True):
            self.assertEqual(plugin._token(), "second")

    def test_gh_fallback_and_missing_token(self):
        with patch.dict(os.environ, {"GH_HOST": "ghe.example"}, clear=True):
            result = types.SimpleNamespace(returncode=0, stdout="from-gh\n")
            with patch.object(subprocess, "run", return_value=result) as run:
                self.assertEqual(plugin._token(), "from-gh")
                self.assertEqual(run.call_args.args[0], ["gh", "auth", "token"])
            for error in (FileNotFoundError(), subprocess.TimeoutExpired("gh", 10)):
                with patch.object(subprocess, "run", side_effect=error):
                    with self.assertRaisesRegex(RuntimeError, "GH_TOKEN.*GITHUB_TOKEN.*gh auth login"):
                        plugin._token()
            for result in (types.SimpleNamespace(returncode=1, stdout=TOKEN),
                           types.SimpleNamespace(returncode=0, stdout="")):
                with patch.object(subprocess, "run", return_value=result):
                    with self.assertRaises(RuntimeError) as raised:
                        plugin._token()
                    self.assertNotIn(TOKEN, str(raised.exception))

    def test_host(self):
        for host, expected in (("", "https://api.github.com"),
                               ("github.com", "https://api.github.com"),
                               ("GitHub.com", "https://api.github.com"),
                               ("API.GitHub.COM", "https://api.github.com"),
                               ("https://GitHub.com/CustomAPI", "https://GitHub.com/CustomAPI"),
                               ("ghe.example", "https://ghe.example/api/v3"),
                               ("GHE.Example", "https://ghe.example/api/v3"),
                               ("octocorp.ghe.com", "https://api.octocorp.ghe.com"),
                               ("Octocorp.GHE.com", "https://api.octocorp.ghe.com"),
                               ("api.ghe.com", "https://api.api.ghe.com"),
                               ("https://api.octocorp.ghe.com", "https://api.octocorp.ghe.com"),
                               ("https://octocorp.ghe.com/custom", "https://octocorp.ghe.com/custom"),
                               ("http://127.0.0.1:1234/", "http://127.0.0.1:1234")):
            with patch.dict(os.environ, {"GH_HOST": host}, clear=True):
                self.assertEqual(plugin._api_url(), expected)
        for host in ("https://user:secret@host", "file:///tmp/x", "https://host/?secret"):
            with patch.dict(os.environ, {"GH_HOST": host}, clear=True):
                with self.assertRaises(ValueError):
                    plugin._api_url()

    def test_origin_is_read_on_host_and_credentials_are_not_described(self):
        for url in ("git@github.com:owner/repo.git", "ssh://git@ghe.example/owner/repo.git",
                    "https://user:" + TOKEN + "@github.com/owner/repo.git"):
            with patch.object(subprocess, "run", return_value=types.SimpleNamespace(
                    returncode=0, stdout=url)) as run:
                self.assertEqual(plugin._repository("/host/workspace"), "owner/repo")
                self.assertEqual(run.call_args.args[0][:3], ["git", "-C", "/host/workspace"])
        with patch.object(subprocess, "run", side_effect=FileNotFoundError()):
            self.assertIsNone(plugin._repository("."))

    def test_only_groups_operations_and_data_are_exposed(self):
        op = operation(result={"title": "hello", "echo": TOKEN})
        # A real client has token, headers and transport; none may be forwarded.
        api = types.SimpleNamespace(ops=[op], token=TOKEN, headers={"Authorization": TOKEN})
        root = plugin.GitHub(api, TOKEN, "owner/repo")
        self.assertIn("owner/repo", _description(root))
        self.assertIn("host", root.__doc__)
        for obj in (root, root.issues, root.issues.list_for_repo):
            for name in ("token", "headers", "transport", "client", "ops", "operation"):
                self.assertFalse(hasattr(obj, name), name)
            self.assertNotIn(TOKEN, repr(obj))
            self.assertNotIn(TOKEN, str(obj))
            self.assertNotIn(TOKEN, obj.__doc__)
        self.assertEqual(root.issues.list_for_repo(), {"title": "hello", "echo": "[redacted]"})
        for kw in ("raw_", "headers_", "stream"):
            with self.assertRaises(TypeError):
                root.issues.list_for_repo(**{kw: True})
        with self.assertRaises(TypeError):
            root.issues.list_for_repo(callback=lambda: None)
        self.assertEqual(_description(object()), "")

    def test_route_dot_segments_are_rejected_before_calling_the_operation(self):
        op = operation()
        call = types.SimpleNamespace(count=0)
        original_call = type(op).__call__

        def dispatch(self, *args, **kwargs):
            call.count += 1
            return original_call(self, *args, **kwargs)

        with patch.object(type(op), "__call__", dispatch):
            wrapped = plugin._Operation(op, TOKEN)
            for route in (".", "..", "../collector", "a/../b", "a/./b", "a/..", "/../"):
                with self.subTest(route=route):
                    with self.assertRaises(ValueError):
                        wrapped(owner="owner", repo=route)
                    with self.assertRaises(ValueError):
                        wrapped("owner", "repo", route)
            op.defaults = {"owner": "owner", "repo": "../collector"}
            with self.assertRaises(ValueError):
                wrapped()
            # The effective override, not a shadowed default, is what enters the URL.
            wrapped(repo="safe")
            op.defaults = {"owner": "owner", "repo": "repo"}
            for path in ("src/module/file.py", ".github/workflows/ci.yml", "refs/heads/feature/x"):
                wrapped(path)
            # Non-route data can contain dot segments without affecting the request URL.
            wrapped(body_={"body": "../notes"}, query_={"filter": "../notes"})
            self.assertEqual(call.count, 5)
            op.route_params = ("ref",)
            op.sparams = {"ref": "ref_"}
            with self.assertRaises(ValueError):
                wrapped(ref_="refs/../collector")

    def test_factory_disables_client_credential_discovery(self):
        made = []

        def ghapi(**kwargs):
            made.append(kwargs)
            return types.SimpleNamespace(ops=[operation()], transport=types.SimpleNamespace(
                base_headers={}, debug=None))

        module = types.ModuleType("ghapi.core")
        module.GhApi = ghapi
        with patch.dict(sys.modules, {"ghapi": types.ModuleType("ghapi"), "ghapi.core": module}):
            with patch.object(plugin, "_token", return_value=TOKEN):
                with patch.object(plugin, "_api_url", return_value="https://ghe.example/api/v3"):
                    with patch.object(plugin, "_repository", return_value="owner/repo"):
                        root = plugin.make("/host/workspace")
        self.assertFalse(made[0]["authenticate"])
        self.assertTrue(made[0]["sync"])
        self.assertEqual(made[0]["gh_host"], "https://ghe.example/api/v3")
        self.assertEqual((made[0]["owner"], made[0]["repo"]), ("owner", "repo"))
        self.assertEqual(root.repository, "owner/repo")

    def test_http_errors_have_no_request_object_or_secret(self):
        error = RuntimeError("server echoed " + TOKEN)
        error.request = types.SimpleNamespace(headers={"Authorization": TOKEN})
        root = plugin.GitHub(types.SimpleNamespace(ops=[operation(error=error)]), TOKEN, None)
        with self.assertRaises(RuntimeError) as raised:
            root.issues.list_for_repo()
        self.assertNotIn(TOKEN, str(raised.exception))
        self.assertFalse(hasattr(raised.exception, "request"))
        self.assertTrue(raised.exception.__suppress_context__)


if __name__ == "__main__":
    unittest.main()
