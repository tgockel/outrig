"""The host-only GitHub plugin. Only endpoint wrappers and decoded data leave this module.

GhApi itself is not safe to serve: token, headers, transport, and each generated operation's
client are public. Raw HTTP responses and HTTP exceptions also lead back to request headers.
Do not forward arbitrary attributes or return library objects from this boundary.
"""

import json
import os
import re
import subprocess
from urllib.parse import urlsplit


def _token():
    for name in ("GH_TOKEN", "GITHUB_TOKEN"):
        token = os.environ.get(name, "").strip()
        if token:
            return token
    try:
        result = subprocess.run(
            ["gh", "auth", "token"], capture_output=True, text=True, timeout=10, check=False
        )
        if result.returncode == 0 and result.stdout.strip():
            return result.stdout.strip()
    except (OSError, subprocess.TimeoutExpired):
        pass
    raise RuntimeError(
        "GitHub plugin found no token: set GH_TOKEN or GITHUB_TOKEN on the host, "
        "or run gh auth login."
    )


def _api_url():
    host = os.environ.get("GH_HOST", "").strip()
    if "://" not in host:
        host = host.lower()
    if not host or host in ("github.com", "api.github.com"):
        return "https://api.github.com"
    # gh accepts a hostname. An explicit URL is an API base, useful for proxies and tests.
    if "://" in host:
        url = host
    elif host.endswith(".ghe.com"):
        # Enterprise Cloud with data residency has a distinct API host, not GHES's path.
        url = "https://api." + host
    else:
        url = "https://" + host + "/api/v3"
    parts = urlsplit(url)
    if (
        parts.scheme not in ("http", "https") or not parts.hostname or parts.username
        or parts.password or parts.query or parts.fragment
    ):
        raise ValueError(
            "GH_HOST must be a hostname or an HTTP(S) API base URL without credentials"
        )
    return url.rstrip("/")


def _repository(workspace):
    """Read origin on the host; never describe the raw URL, which may contain credentials."""
    try:
        result = subprocess.run(
            ["git", "-C", workspace, "remote", "get-url", "origin"],
            capture_output=True, text=True, timeout=10, check=False,
        )
        if result.returncode:
            return None
        origin = result.stdout.strip()
        path = urlsplit(origin).path if "://" in origin else origin.split(":", 1)[-1]
        path = path.strip("/")
        if path.endswith(".git"):
            path = path[:-4]
        if re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", path):
            return path
    except (OSError, ValueError, subprocess.TimeoutExpired):
        pass
    return None


def _data(value, token):
    """Copy decoded data, never an AttrDict, response, request, callback or transport.

    Redact even an API that echoes authorization in a response or an error body.
    """
    def clean(item):
        if isinstance(item, str):
            return item.replace(token, "[redacted]")
        if isinstance(item, list):
            return [clean(v) for v in item]
        if isinstance(item, dict):
            return {clean(k): clean(v) for k, v in item.items()}
        return item

    def library_list(item):
        # ghapi decodes JSON arrays as fastcore.L, which is not a builtin list.
        from fastcore.foundation import L

        if isinstance(item, L):
            return list(item)
        raise TypeError("GitHub result is not JSON data")

    return clean(json.loads(json.dumps(value, default=library_list)))


def _check_routes(operation, args, kwargs):
    """Check what fastspec will substitute, before its URL join can normalize dot segments.

    Use the pinned client's positional binding and sanitized-name mapping so defaults and
    positional arguments have exactly the same meaning here as they do at dispatch. Slashes
    remain valid in content paths and Git refs; only entire dot segments are refused.
    """
    bound = operation._bind(args, kwargs.copy())
    original_names = {value: key for key, value in operation.sparams.items()}
    effective = dict(operation.defaults.items())
    effective.update((original_names.get(key, key), value) for key, value in bound.items())
    for name in operation.route_params:
        if name in effective and any(part in (".", "..") for part in str(effective[name]).split("/")):
            raise ValueError("GitHub route parameters must not contain '.' or '..' path segments")


class _Operation:
    def __init__(self, operation, token):
        self._operation, self._token = operation, token
        self.__doc__ = (
            operation.__doc__.split("Call options", 1)[0]
            + "\nReturns plain JSON data. raw_, stream, and headers_ are not supported."
        )

    def __call__(self, *args, **kwargs):
        # raw_ returns a response with request.headers; headers_ can override credentials.
        # Neither is a part of the API schema. Do not admit callback objects, either.
        if {"raw_", "stream", "headers_"}.intersection(kwargs):
            raise TypeError("GitHub plugin does not expose raw_, stream, or headers_")
        args, kwargs = json.loads(json.dumps([args, kwargs]))
        _check_routes(self._operation, args, kwargs)
        try:
            return _data(self._operation(*args, **kwargs), self._token)
        except Exception as error:
            # Library exceptions may hold a response/request and its Authorization header.
            # A fresh builtin exception has no such public attributes. Suppress its chain too.
            message = str(error).replace(self._token, "[redacted]")
            raise RuntimeError("GitHub API call failed: " + message) from None


class _Group:
    def __init__(self, name):
        self.__doc__ = "GitHub API endpoint group " + name


class GitHub:
    """GitHub API endpoint groups, served on the host with the user's credentials."""

    def __init__(self, api, token, repository):
        self.repository = repository
        names = []
        for operation in api.ops:
            group = operation.group
            # The pinned GitHub spec has one group per operation.
            if not isinstance(group, str) or group.startswith("_"):
                raise RuntimeError("unsupported GitHub endpoint group")
            if group not in names:
                names.append(group)
                setattr(self, group, _Group(group))
            if operation.name.startswith("_"):
                raise RuntimeError("unsupported GitHub operation name")
            setattr(getattr(self, group), operation.name, _Operation(operation, token))
        origin = repository or "not identified (origin is absent or is not an owner/repo URL)"
        self._description = (
            "GitHub API calls run on the host with the user's token. Workspace origin repository: "
            + origin + "."
        )
        self.__doc__ = self._description + "\nEndpoint groups: " + ", ".join(sorted(names))


def make(workspace="."):
    """Build once at session start. No credentials are passed through the binding recipe."""
    token = _token()
    url = _api_url()
    repository = _repository(workspace)
    from ghapi.core import GhApi

    owner, repo = repository.split("/") if repository else (None, None)
    # Disable ghapi's own credential discovery (including GITHUB_JWT_TOKEN). Only our chosen
    # credential is used. Keep debug callbacks and arbitrary-URL convenience methods private.
    api = GhApi(owner=owner, repo=repo, gh_host=url, authenticate=False, sync=True)
    api.transport.base_headers["Authorization"] = "token " + token
    api.transport.debug = lambda *args: None
    return GitHub(api, token, repository)
