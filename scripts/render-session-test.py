#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""Tests for `render-session.py`, through the command a person runs.

    uv run --script scripts/render-session-test.py

Each case writes a made-up session directory, runs `uv run --script scripts/render-session.py`
over it, and reads the page back. Going through `uv` rather than importing the script is the
point: the PEP 723 block, the dependency it provisions, and the Jinja environment as the script
configures it are what the escaping assertions are about.

`--host` is exercised the same way: the script is started serving, the page is fetched over
HTTP, and Ctrl-C stops it, so what is asserted is what a browser would be handed.

The page is the one output of the event log that a browser executes. So escaping is asserted per
field -- submitted source, a traceback, captured output, and a message body each reach the page by
a different path -- and then swept: every field of every event type carries a payload that must
not survive as markup, and every field the page shows must show up escaped, so a field silently
dropped from the page cannot pass by being absent. The sweep's fixture is checked against the
event names the catalog in `crates/outrig/src/harness/event.rs` defines and
`doc/reference/events.md` documents, so an event added to either fails here until the renderer
has been looked at.

Standard library only. `uv` is the one thing it needs, and without it the run fails rather than
skipping.
"""

from __future__ import annotations

import contextlib
import functools
import html
import json
import os
import re
import shutil
import signal
import socket
import stat
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from collections.abc import Iterator
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
RENDERER = SCRIPTS / "render-session.py"
CATALOG_RS = SCRIPTS.parent / "crates" / "outrig" / "src" / "harness" / "event.rs"
EVENTS_MD = SCRIPTS.parent / "doc" / "reference" / "events.md"
UV = os.environ.get("UV") or shutil.which("uv")
EVENTS = Path("logs") / "events.jsonl"
NETWORK = Path("logs") / "network.jsonl"
REPORT = "report.html"


def free_port() -> int:
    """A port nothing was listening on a moment ago. Nothing holds it between here and the bind
    under test, so this is for the cases where the number itself is what is asserted."""
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def has_ipv6_loopback() -> bool:
    """Whether `::1` can be bound here: a container or a runner can be built without it."""
    if not socket.has_ipv6:
        return False
    try:
        with socket.socket(socket.AF_INET6) as s:
            s.bind(("::1", 0))
    except OSError:
        return False
    return True


def fetch(url: str, method: str = "GET") -> tuple[int, dict[str, str], str]:
    """A request to the served page, as a browser makes it: status, headers, and body."""
    request = urllib.request.Request(url, method=method)  # noqa: S310 - http, built by the test
    try:
        with urllib.request.urlopen(request, timeout=30) as answer:  # noqa: S310
            return answer.status, dict(answer.headers), answer.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read().decode()


def refused(url: str, within: float = 10.0) -> bool:
    """Whether nothing answers at `url` within `within` seconds. Polled rather than asked once:
    the signal that stops the server reaches it a moment after the process that sent it
    returns."""
    deadline = time.monotonic() + within
    while True:
        try:
            fetch(url)
        except urllib.error.URLError:
            return True
        if time.monotonic() > deadline:
            return False
        time.sleep(0.1)


@functools.cache
def uv_keeps() -> dict[str, str]:
    """Where `uv` keeps its cache and its Pythons, so that a run given a home of its own does not
    look for them there and provision both again."""

    def ask(*words: str) -> str:
        done = subprocess.run([UV, *words], capture_output=True, text=True, check=True)
        return done.stdout.strip()

    return {"UV_CACHE_DIR": ask("cache", "dir"), "UV_PYTHON_INSTALL_DIR": ask("python", "dir")}


def payload(marker: str) -> str:
    return f"\"><script>{marker}</script><img src=x onerror=1>'"


def escaped(marker: str) -> str:
    """How `payload(marker)` reads once escaped -- and so how it reads on a page that shows it."""
    return f"&lt;script&gt;{marker}&lt;/script&gt;"


def envelope(n: int, kind: str, data: dict, subject: str | None = "agent/primary") -> dict:
    record = {
        "specversion": "1.0",
        "id": str(n),
        "source": "/outrig/session/20261001T120000-abcd",
        "type": f"org.outrig.{kind}",
        "subject": subject,
        "time": f"2026-10-01T12:{n // 60:02d}:{n % 60:02d}.000Z",
        "datacontenttype": "application/json",
        "data": data,
    }
    if subject is None:
        del record["subject"]
    return record


def ordinary(
    source: str = "print('hi')",
    output: str = "hi\n",
    error: str | None = None,
    body: str = "hello",
) -> list[tuple[str, dict]]:
    """A whole session: one round in which the model submits code that reads a message."""
    call = {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110}
    return [
        (
            "agent.started",
            {
                "model": "sonnet",
                "python": "3.13.15",
                "container": "outrig-x",
                "tool_call_max": 50,
                "tool_result_max": 262144,
            },
        ),
        (
            "model.instructions",
            {
                "model": "sonnet",
                "preamble": "You act by writing Python.",
                "tools": [],
                "max_tokens": 4096,
            },
        ),
        (
            "message.sent",
            {"message": 2, "channel": "user", "from": "user", "to": "agent/primary", "body": body},
        ),
        ("round.started", {"round": 1}),
        ("model.call", model_call(0, 1)),
        ("exec.submitted", {"execid": 4, "source": source}),
        (
            "message.received",
            {"message": 2, "channel": "user", "from": "user", "to": "agent/primary"},
        ),
        (
            "exec.completed",
            {
                "execid": 4,
                "status": "error" if error else "ok",
                "duration": 0.25,
                "output": output,
                "dropped": 0,
                "error": error,
                "background": [],
            },
        ),
        (
            "turn.committed",
            {
                "turn": 0,
                "round": 1,
                "incomplete": False,
                "messages": [
                    {"role": "user", "parts": [{"type": "text", "text": "[outrig] 1 message"}]},
                    {
                        "role": "assistant",
                        "parts": [
                            {
                                "type": "text",
                                "text": "Running it.",
                                "item": {"type": "text", "text": "Running it."},
                            },
                            {
                                "type": "tool_call",
                                "id": "toolu_1",
                                "name": "submit_python",
                                "arguments": {"source": source},
                            },
                        ],
                        "origin": {
                            "provider": "messages",
                            "identifier": "m",
                            "model": "sonnet",
                            "provider_row": "claude",
                            "call_id": 1,
                            "session": "s",
                            "api": "anthropic.messages",
                            "vendor": "anthropic",
                            "response_model": "m",
                            "response_id": "msg_1",
                        },
                        "stop": "tool_use",
                    },
                    {
                        "role": "user",
                        "parts": [
                            {
                                "type": "tool_result",
                                "call": "toolu_1",
                                "name": "submit_python",
                                "content": [{"type": "text", "text": "the result"}],
                            }
                        ],
                    },
                ],
            },
        ),
        ("model.call", model_call(1, 1)),
        (
            "turn.committed",
            {
                "turn": 1,
                "round": 1,
                "incomplete": False,
                "messages": [
                    {"role": "assistant", "parts": [{"type": "text", "text": "Done."}]}
                ],
            },
        ),
        (
            "model.round.completed",
            {
                "round": 1,
                "stopped": None,
                "usage": call,
                "calls": [{"index": 0, "usage": call}],
                "input_tokens_max": 100,
            },
        ),
        ("agent.stopped", {}),
        (
            "session.report",
            {
                "closed_by": {"by": "owner"},
                "stopped": {"state": "proven"},
                "executions": [],
                "hosted": [],
                "bindings": None,
                "verdict": "clean",
            },
        ),
        ("session.state", {"state": "reported"}),
    ]


def no_primary_session() -> list[tuple[str, dict, str | None]]:
    """A session built with `SessionBuilder::no_primary`: the owner launches an agent-class
    instance directly, asks it a request, and releases it; `agent/primary` never names anything
    in the record."""
    c = "agent/c1"
    usage = {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}
    return [
        ("session.state", {"state": "starting"}, None),
        (
            "agent.instance.started",
            {
                "instance": 1,
                "parent": "owner",
                "module": "agents",
                "qualname": "Root",
                "digest": "abcd",
                "inputs": [],
                "channels": [],
            },
            c,
        ),
        ("agent.started", {"model": "m", "python": "3.13.15", "container": "x"}, c),
        (
            "agent.request.sent",
            {"request": 1, "channel": "ask", "sender": "owner", "body": "b", "attempts_max": 1},
            c,
        ),
        ("round.started", {"round": 1}, c),
        ("agent.request.received", {"request": 1, "round": 1}, c),
        ("agent.request.replied", {"request": 1, "attempt": 1, "value": "v"}, c),
        (
            "agent.request.ended",
            {"request": 1, "outcome": "accepted", "attempts": 1, "rounds": [1], "cause": None},
            c,
        ),
        (
            "model.round.completed",
            {"round": 1, "stopped": None, "usage": usage, "calls": [], "input_tokens_max": 10},
            c,
        ),
        ("agent.instance.ready", {"instance": 1, "error": None}, c),
        ("agent.released", {"released": ["c1"], "ended": ["c1"], "requests": [1]}, "owner"),
        ("session.state", {"state": "closing"}, None),
        (
            "session.report",
            {
                "closed_by": {"by": "owner"},
                "stopped": {"state": "proven"},
                "executions": [],
                "hosted": [],
                "bindings": None,
                "verdict": "clean",
            },
            None,
        ),
        ("session.state", {"state": "reported"}, None),
    ]


def token_rows(html: str) -> list[list[str]]:
    """The token table's numeric cells, a row per round and then the session's."""
    tokens = html[html.index('id="tokens"') : html.index('id="timeline"')]
    return [
        re.findall(r'<td class="n">([^<]*)</td>', row)
        for row in re.findall(r"<tr>(.*?)</tr>", tokens, re.DOTALL)[1:]
    ]


def model_call(call: int, round_: int, estimate: int = 1700, **over: object) -> dict:
    return {
        "call": call,
        "round": round_,
        "budget": {
            "model": "sonnet",
            "window": 128000,
            "window_source": "assumed",
            "reserve": 4096,
            "overhead": 1662,
            "estimate_scale": 1.0,
            "max_tokens": 4096,
            "role_alternation": "relaxed",
        },
        "estimate": estimate,
        "carried": [],
        "evicted": [],
        "withheld": [],
        "opening": None,
        "adjacent": [],
        "left_out": [],
        "refused": [],
        "cut": None,
    } | over


def connection(**over: object) -> dict:
    """A `network.jsonl` record, with every field `network.rs` writes."""
    return {
        "ts": 1790000000.5,
        "uid": "C1",
        "id.orig_h": "10.0.0.2",
        "id.orig_p": 40000,
        "id.resp_h": "93.184.215.14",
        "id.resp_p": 443,
        "proto": "tcp",
        "service": "ssl",
        "duration": 0.1,
        "orig_bytes": 1,
        "resp_bytes": 2,
        "conn_state": "SF",
        "local_orig": True,
        "local_resp": False,
        "missed_bytes": 0,
        "server_name": "example.com",
        "outrig.session_id": "20261001T120000-abcd",
        "outrig.container": "outrig-x",
        "outrig.host": "example.com",
        "outrig.host_source": "asserted",
        "outrig.action": "allow",
        "outrig.rule": "default",
    } | over


def every_event() -> list[tuple[str, dict, str | None]]:
    """Every event type, each field holding something of the type the schema gives it."""
    usage = {
        "input_tokens": 1,
        "output_tokens": 1,
        "total_tokens": 2,
        "cached_input_tokens": 0,
        "cache_creation_input_tokens": 0,
        "reasoning_tokens": 0,
    }
    calls = [{"index": 0, "model": "m", "call_id": 1, "attempt_id": 2, "usage": usage}]
    a = "agent/primary"
    c = "agent/c1"
    message = {"role": "user", "parts": [{"type": "text", "text": "opening"}]}
    events = [
        ("session.producer", {"name": "outrig", "version": "0.3.0", "schema": 1,
                              "task": "job-42"}, None),
        ("session.state", {"state": "starting"}, None),
        (
            "binding.refused",
            {"binding": "b", "declared_in": "/r/config.toml", "reason": "r"},
            None,
        ),
        (
            "application.provisioned",
            {
                "path": "/r/app",
                "digest": "0123456789abcdef",
                "label": "v1",
                "mount": "/outrig/app/0123456789abcdef",
                "requires": ["pure==1.0"],
                "packages": "/outrig/bindings/fedcba9876543210",
                "imports": ["review.agents"],
            },
            None,
        ),
        (
            "application.imported",
            {"module": "review.agents", "code": None, "reason": None},
            None,
        ),
        (
            "agent.construct.failed",
            {
                "class": "review.agents:Reviewer",
                "module": "review.agents",
                "qualname": "Reviewer",
                "code": "raised",
                "reason": "ValueError: no",
            },
            None,
        ),
        (
            "skill.discovered",
            {
                "skills": [
                    {
                        "name": "s",
                        "source": "project",
                        "description": "d",
                        "digest": "ab",
                        "executable": True,
                    }
                ],
                "diagnostics": [
                    {"skill": "t", "source": "user", "code": "shadowed", "message": "m"}
                ],
            },
            None,
        ),
        (
            "skill.imported",
            {
                "skill": "s",
                "source": "project",
                "agent": "primary",
                "digest": "ab",
                "reload": False,
                "code": None,
                "reason": None,
            },
            a,
        ),
        (
            "skill.directive.received",
            {"skill": "s", "source": "project", "message": 1, "channel": "user"},
            a,
        ),
        (
            "skill.invocation.started",
            {
                "invocation": 7,
                "skill": "s",
                "source": "project",
                "digest": "ab",
                "params": '{"paths": ["a.py"]}',
                "by": "parser",
                "call": 8,
                "bindings": ["repo"],
            },
            a,
        ),
        (
            "skill.invocation.finished",
            {
                "invocation": 7,
                "outcome": "returned",
                "duration": 1.5,
                "result": "builtins.dict",
                "exception": None,
                "usage": usage,
            },
            a,
        ),
        (
            "agent.started",
            {
                "model": "m",
                "python": "3.13",
                "container": "c",
                "tool_call_max": 1,
                "tool_result_max": 1,
            },
            a,
        ),
        (
            "model.instructions",
            {
                "model": "m",
                "preamble": "p",
                "max_tokens": 1,
                "tools": [
                    {
                        "name": "submit_python",
                        "description": "d",
                        "parameters": {"type": "object", "description": "schema text"},
                    }
                ],
            },
            a,
        ),
        (
            "message.sent",
            {"message": 1, "channel": "user", "from": "user", "to": a, "sender": "user", "body": "b"},
            a,
        ),
        ("round.started", {"round": 1, "requests": [7, 9]}, a),
        (
            "model.call",
            model_call(
                0,
                1,
                carried=[{"turn": 0, "why": "latest"}],
                evicted=[{"turn": 1, "why": "recent"}],
                opening=message,
                adjacent=[{"turn": None, "role": "user"}],
                refused=[{"turn": 0, "notice": "n"}],
            ),
            a,
        ),
        ("exec.submitted", {"execid": 2, "source": "s", "call": "call-2"}, a),
        ("exec.refused", {"execid": 3, "holder": 2, "reason": "held", "source": "s3", "call": "call-3"}, a),
        ("exec.refused", {"execid": 5, "holder": None, "reason": "closed", "source": "s5", "call": "call-5"}, a),
        ("message.received", {"message": 1, "channel": "user", "from": "user", "to": a,
                              "execid": 2}, a),
        (
            "message.sent",
            {"message": 4, "channel": "user", "from": a, "to": "user", "sender": None, "body": "b"},
            a,
        ),
        (
            "channel.attached",
            {
                "channel": "inbox",
                "kind": "plain",
                "receives": "str",
                "sends": "app.messages:Note",
                "bound": 256,
                "wake": "announce",
            },
            a,
        ),
        (
            "message.sent",
            {
                "message": 6,
                "channel": "inbox",
                "from": "backend",
                "to": a,
                "sender": "alice",
                "body": '"hi"',
            },
            a,
        ),
        ("message.received", {"message": 6, "channel": "inbox", "from": "backend", "to": a}, a),
        ("channel.consumed", {"channel": "inbox", "item": "m-1", "delivery": 6}, a),
        (
            "channel.item.outcome",
            {
                "channel": "inbox",
                "item": 7,
                "outcome": "not_accepted",
                "reason": "no room",
                "reference": None,
            },
            a,
        ),
        (
            "channel.item.resolved",
            {
                "channel": "inbox",
                "item": 9,
                "request": None,
                "operation": "send",
                "answer": "not_accepted",
                "reason": "no room",
                "reference": None,
            },
            a,
        ),
        (
            "channel.attached",
            {
                "channel": "asks",
                "kind": "request",
                "direction": "outbound",
                "receives": "str",
                "sends": "str",
                "bound": 8,
                "wake": "wake",
            },
            a,
        ),
        (
            "channel.request.sent",
            {"request": 5, "channel": "asks", "item": 8, "body": '"may I?"'},
            a,
        ),
        (
            "channel.request.ended",
            {"request": 5, "channel": "asks", "outcome": "failed", "reason": "no"},
            a,
        ),
        ("agent.question.asked", {"question": 17, "request": 17, "body": '{"text":"pick", "choices":[{"label":"A", "description":"first"}]}'}, a),
        ("agent.question.escalated", {"question": 17, "hop": 20, "hop_request": 20, "target": "user", "chain": ["c1", "primary"]}, a),
        ("agent.question.forwarded", {"question": 17, "hop": 21, "hop_request": 21, "target": "c2", "chain": ["c1", "primary"]}, a),
        ("agent.question.answered", {"question": 17, "answer": {"choices": ["A"], "text": None, "by": "user", "chain": []}}, a),
        ("agent.question.declined", {"question": 18, "reason": "not relevant"}, a),
        ("agent.question.cancelled", {"question": 19, "reason": "closed"}, a),
        ("agent.question.refused", {"question": 19, "reason": "late"}, a),
        ("channel.request.refused", {"request": 5, "channel": "asks", "ended": "failed"}, a),
        ("channel.settled", {"request": 5, "channel": "asks", "item": "q-1", "refused": False}, a),
        ("channel.closed", {"channel": "inbox", "reason": "peer gone"}, a),
        (
            "message.refused",
            {"message": 4, "channel": "user", "from": a, "to": "user", "reason": "r"},
            a,
        ),
        ("exec.cancel.sent", {"execid": 2}, a),
        ("exec.probe.failed", {"execid": 2, "verdict": "blocked"}, a),
        ("exec.interrupt.sent", {"execid": 2, "runaway": True}, a),
        (
            "plan.changed",
            {"list_id": "migration", "revision": 2, "plan_revision": 3,
             "list": {"id": "migration", "title": "Migration", "state": "active", "revision": 2,
                      "items": [{"id": "i1", "revision": 2, "text": "inspect", "status": "blocked",
                                 "description": "detail", "reason": "needs token", "criteria": ["clean"],
                                 "expected": [{"description": "report", "location": "report.md"}],
                                 "reported": [{"location": "draft.md", "note": "draft", "expected": 0}]}]}},
            a,
        ),
        (
            "inventory.observed",
            {"execid": 2, "names": [{"name": "n", "type": "t"}], "total": 1, "more": 0},
            a,
        ),
        ("exec.abandoned", {"execid": 2, "why": "user"}, a),
        (
            "exec.wait.started",
            {
                "execid": 2,
                "wait": 1,
                "on": [
                    {"kind": "task", "name": "n", "code": "to_thread", "call": "time.sleep(3)"},
                    {"kind": "call", "id": 7, "function": "f", "child": "c1", "name": "n"},
                    {"kind": "request", "id": 8, "channel": "ch", "child": None, "name": None},
                ],
                "more": 1,
                "return_when": "FIRST_COMPLETED",
                "timeout": 1.5,
                "elapsed": 1.0,
            },
            a,
        ),
        (
            "exec.wait.ended",
            {
                "execid": 2,
                "wait": 1,
                "how": "message",
                "done": [{"kind": "submission", "id": 7, "child": "c1", "name": "n"}],
                "channels": ["user"],
                "error": "e",
                "duration": 2.5,
            },
            a,
        ),
        (
            "exec.completed",
            {
                "execid": 2,
                "status": "error",
                "duration": 1.0,
                "output": "o",
                "dropped": 1,
                "error": "e",
                "background": [
                    {"id": 2, "output": "o", "dropped": 1},
                    {"id": None, "output": "c", "dropped": 0},
                ],
            },
            a,
        ),
        ("memory.exhausted", {"execid": 2}, a),
        ("tool.result.truncated", {"execid": 2, "size": 2, "max": 1, "kept": 1}, a),
        ("context.promoted", {"turns": [0]}, a),
        ("context.demoted", {"turns": [0]}, a),
        ("output.unattributed", {"text": "u"}, None),
        ("output.unattributed", {"text": "u"}, None),
        ("interpreter.diagnostic", {"text": "d"}, None),
        (
            "turn.committed",
            {
                "turn": 0,
                "round": 1,
                "incomplete": True,
                "messages": [
                    message,
                    {
                        "role": "assistant",
                        "parts": [
                            {"type": "text", "text": "t"},
                            {
                                "type": "tool_call",
                                "id": "c",
                                "name": "submit_python",
                                "arguments": {"source": "s"},
                            },
                            {
                                "type": "tool_call",
                                "id": "c2",
                                "issued": True,
                                "name": "submit_python",
                                "arguments": {"source": "refused"},
                            },
                            {
                                "type": "tool_call",
                                "id": "c3",
                                "name": "other",
                                "arguments": {"x": "a"},
                            },
                            {
                                "type": "opaque",
                                "provider": "messages",
                                "kind": "signed-reasoning",
                                "text": "r",
                                "data": {"type": "thinking", "signature": "sig"},
                                "provenance": {"identifier": "m", "model": "sonnet"},
                            },
                            {
                                "type": "opaque",
                                "provider": "messages",
                                "kind": "redacted-reasoning",
                                "data": {"type": "redacted_thinking", "data": "sealed"},
                                "provenance": {"identifier": "m"},
                            },
                            {
                                "type": "opaque",
                                "provider": "responses",
                                "kind": "provider-item",
                                "data": {"type": "web_search_call"},
                                "replay": True,
                                "provenance": {"identifier": "o"},
                            },
                            {"type": "unsupported", "what": "image"},
                        ],
                        "origin": {"provider": "messages", "identifier": "m"},
                        "stop": "tool_use",
                    },
                    {
                        "role": "user",
                        "parts": [
                            {
                                "type": "tool_result",
                                "call": "c",
                                "name": "submit_python",
                                "error": False,
                                "content": [
                                    {"type": "text", "text": "t"},
                                    {"type": "json", "value": {"k": "v"}},
                                ],
                            }
                        ],
                    },
                    {"role": "system", "parts": [{"type": "text", "text": "s"}]},
                ],
            },
            a,
        ),
        ("model.text", {"text": "t"}, a),
        (
            "model.attempt",
            {
                "call_id": 1,
                "attempt_id": 1,
                "model": "m",
                "identifier": "i",
                "max_tokens": 1,
                "error": "e",
                "usage": None,
                "finish_reason": "content_filter",
            },
            a,
        ),
        (
            "agent.round.retry",
            {"round": 1, "delay": 2.0, "error": "e", "attempt_id": 1, "after_work": False},
            c,
        ),
        (
            "model.retry",
            {
                "model": "m",
                "attempt": 1,
                "delay": 1.0,
                "error": "e",
                "call_id": 1,
                "attempt_id": 1,
            },
            a,
        ),
        (
            "model.failover",
            {
                "from": "m",
                "to": "n",
                "error": "e",
                "class": "outage",
                "call_id": 1,
                "attempt_id": None,
            },
            a,
        ),
        (
            "model.selection.moved",
            {"alias": "smart", "from": "m", "to": "n", "class": "outage", "call_id": 1},
            a,
        ),
        (
            "model.selection.restored",
            {
                "alias": "smart",
                "member": "n",
                "requested": "n",
                "order": ["m", "n"],
                "fallback": False,
                "policy": "sticky",
            },
            a,
        ),
        (
            "model.withheld",
            {"model": "m", "call_id": 1, "turn": 0, "finish_reason": "content_filter"},
            a,
        ),
        (
            "model.attempt",
            {
                "call_id": 1,
                "attempt_id": 2,
                "model": "n",
                "identifier": "i",
                "max_tokens": None,
                "error": None,
                "usage": usage,
                "finish_reason": "stop",
            },
            a,
        ),
        (
            "model.round.completed",
            {
                "round": 1,
                "stopped": {"kind": "model_request_limit", "spent": 3, "limit": 3},
                "usage": usage,
                "calls": calls,
                "attempts": [1, 2],
                "input_tokens_max": 1,
                "descendants": [5],
                "total": usage,
            },
            a,
        ),
        ("model.round.usage", {"round": 1, "attempts": [6], "usage": usage}, a),
        (
            "agent.spawned",
            {
                "name": "n",
                "parent": a,
                "kind": "request",
                "model": "m",
                "depth": 2,
                "inputs": [{"name": "xs", "type": "list[int]", "preview": "[1]"}],
                "channels": [{"name": "fizz", "request": "str", "reply": "Thing"}],
            },
            c,
        ),
        (
            "agent.started",
            {
                "model": "m",
                "python": "3.13",
                "container": "c",
                "tool_call_max": 1,
                "tool_result_max": 1,
            },
            c,
        ),
        (
            "model.instructions",
            {
                "model": "m",
                "preamble": "p",
                "max_tokens": 1,
                "tools": [{"name": "submit_python", "description": "d", "parameters": {}}],
            },
            c,
        ),
        (
            "agent.request.sent",
            {"request": 7, "channel": "fizz", "sender": a, "body": '"b"', "attempts_max": 3},
            c,
        ),
        ("agent.request.received", {"request": 7, "round": 1}, c),
        (
            "agent.request.replied",
            {"request": 7, "attempt": 1, "value": '{"n": "five"}'},
            c,
        ),
        (
            "agent.request.invalid",
            {"request": 7, "attempt": 1, "problems": ["$.n: expected an integer"]},
            c,
        ),
        ("agent.request.failed", {"request": 7, "message": "why"}, c),
        (
            "agent.request.ended",
            {"request": 7, "outcome": "failed", "attempts": 1, "rounds": [1], "cause": None},
            c,
        ),
        ("agent.request.refused", {"request": 7, "ended": "failed"}, c),
        (
            "agent.call.started",
            {
                "request": 8,
                "parent": a,
                "module": "review",
                "qualname": "analyze_code",
                "digest": "3b4c",
                "invocation": 7,
            },
            c,
        ),
        (
            "agent.request.sent",
            {"request": 8, "channel": None, "sender": a, "body": '{"xs": [1]}', "attempts_max": 3},
            c,
        ),
        ("agent.request.progress", {"request": 8, "body": "p"}, c),
        (
            "agent.request.cancelled",
            {"request": 8, "received": True, "by": "host", "reason": "r"},
            c,
        ),
        ("agent.released", {"released": ["c1"], "ended": ["c1", "c2"], "requests": [8]}, a),
        (
            "agent.call.ended",
            {
                "request": 8,
                "outcome": "cancelled",
                "usage": usage,
                "invocation": 7,
                "value": None,
            },
            c,
        ),
        (
            "agent.instance.started",
            {
                "instance": 4,
                "parent": a,
                "module": "agents",
                "qualname": "FooAgent",
                "digest": "3b4c",
                "inputs": [{"name": "seed", "type": "int", "preview": "5"}],
                "channels": [{"name": "fizz", "request": "str", "reply": "Thing"}],
            },
            c,
        ),
        ("agent.instance.ready", {"instance": 4, "error": "the budget is spent"}, c),
        ("agent.instance.handle.collected", {"instance": 4, "request": 7}, c),
        ("agent.instance.collected", {"instance": 4}, c),
        (
            "agent.instance.released",
            {"instance": 4, "how": "collected", "requests": [7], "usage": usage},
            c,
        ),
        ("agent.wedged", {}, "agent/c2"),
        (
            "model.limit.warned",
            {"threshold": 2, "remaining": 2, "spent": 1, "limit": 3},
            "agent/c2",
        ),
        (
            "model.limit.reached",
            {"spent": 3, "limit": 3, "round": 2, "requests": [7]},
            "agent/c2",
        ),
        (
            "model.limit.reset",
            {
                "by": "parent",
                "spent_before": 3,
                "limit_before": 3,
                "spent_after": 0,
                "limit_after": 5,
            },
            "agent/c2",
        ),
        ("history.exported", {"turns": 3, "sequence": 40}, "agent/c2"),
        ("continuation.assessed", {"sequence": 40, "consulted": True, "hook": False}, None),
        (
            "continuation.disposition",
            {"kind": payload("DISPOSITION_KIND"), "id": payload("DISPOSITION_ID"),
             "disposition": payload("DISPOSITION_VALUE")},
            "agent/c2",
        ),
        (
            "continuation.designated",
            {
                "operation": "save",
                "revision": 1,
                "paths": [],
                "data": [],
                "at": 1.0,
                "reviewed_at": 1.0,
                "refusals": [],
                "refusals_omitted": 0,
                "refreshed": True,
            },
            None,
        ),
        (
            "continuation.cut.staged",
            {"identity": "s1-1", "paths": [{"path": "/workspace/index.json",
              "host_path": "/repo/index.json", "agent": "primary"}],
             "data": [{"name": "ticket", "type": "str", "agent": "primary"}], "writers": []},
            None,
        ),
        ("continuation.cut.refused", {"blockers": ["round c1"]}, None),
        ("continuation.cut.degraded", {"writers": ["subprocess 123: descendants unproven"]}, None),
        ("continuation.storage", {"identity": "s1-1", "method": "stage", "outcome": "ok"}, None),
        (
            "continuation.published",
            {"checkpoint": {"session": "s1", "sequence": 1, "since": 5,
                            "digest": "checkpoint-digest-hostile-<tag>", "resumed_from": None},
             "acknowledged": True},
            None,
        ),
        (
            "continuation.resumed",
            {
                "outcome": {
                    "identity": "s1-1",
                    "checkpoint": {
                        "session": "s1",
                        "sequence": 1,
                        "since": 5,
                        "digest": "checkpoint-digest",
                        "resumed_from": None,
                    },
                    "restored": [payload("RESUME_RESTORED")],
                    "omitted": [payload("RESUME_OMITTED")],
                    "kept": [payload("RESUME_KEPT")],
                    "lost": [payload("RESUME_LOST")],
                    "changed": [payload("RESUME_CHANGED")],
                    "alias_fallback": payload("RESUME_ALIAS_FALLBACK"),
                    "notice": payload("RESUME_NOTICE"),
                    "notice_omitted": 2,
                },
            },
            None,
        ),
        (
            "history.imported",
            {
                "version": 1,
                "from": {"session": "s0", "agent": "c1"},
                "turns": 3,
                "promoted": [1],
                "omitted": [{"reason": "other-provider", "count": 2}],
            },
            "agent/c2",
        ),
        ("model.usage.replaced", {"call_id": 1, "attempt_id": 1, "usage": usage}, a),
        (
            "model.usage.refused",
            {"call_id": None, "attempt_id": 9, "usage": usage, "reason": "unknown"},
            a,
        ),
        ("round.started", {"round": 2}, a),
        (
            "model.round.failed",
            {
                "round": 2,
                "error": "e",
                "calls": calls,
                "usage": None,
                "attempts": [3],
                "descendants": [],
                "total": None,
            },
            a,
        ),
        ("round.started", {"round": 2}, a),
        (
            "model.round.dropped",
            {
                "round": 2,
                "calls": calls,
                "usage": usage,
                "attempts": [4],
                "descendants": [],
                "total": usage,
            },
            a,
        ),
        (
            "hosted.received",
            {
                "request": 1,
                "agent": "primary",
                "binding": "repo",
                "execid": 2,
                "invocation": 7,
                "operation": "callattr",
                "member": "push",
                "target": "git.remote.Remote",
                "arguments": ["'main'"],
                "keywords": {"force": "False"},
                "parent": None,
                "by": "binding",
            },
            a,
        ),
        ("hosted.dispatched", {"request": 1, "agent": "primary", "binding": "repo"}, a),
        ("hosted.callback", {"parent": 1, "agent": "primary", "binding": "repo"}, a),
        (
            "hosted.ended",
            {
                "request": 1,
                "agent": "primary",
                "binding": "repo",
                "outcome": "raised",
                "reason": None,
                "detail": None,
                "exception": "git.exc.GitCommandError",
                "traceback": "Traceback (most recent call last): ...",
                "interrupted": False,
                "duration": 0.5,
            },
            a,
        ),
        (
            "mcp.service.started",
            {
                "service": "my_fs",
                "server": "my-fs",
                "placement": "sidecar",
                "declared_in": "config",
                "tools": 3,
                "listing": 1,
                "undecoded": [{"name": "bad", "reason": "invalid type: sequence, expected a map"}],
                "attempts": 2,
                "duration": 1.5,
                "detail": None,
            },
            None,
        ),
        (
            "mcp.service.retry",
            {
                "service": "my_fs",
                "attempt": 1,
                "delay": 0.5,
                "cause": {"kind": "timeout", "message": "no initialize response"},
            },
            None,
        ),
        (
            "mcp.service.failed",
            {
                "service": "gh",
                "outcome": "misconfigured",
                "cause": {
                    "service": "gh",
                    "server": None,
                    "placement": "command",
                    "declared_in": "owner",
                    "command": "TOKEN=${GH_TOKEN} gh-mcp",
                    "exit": "code 127",
                    "stderr_tail": "sh: gh-mcp: not found",
                    "message": "its command was not found",
                    "kind": "transport",
                    "attempts": 1,
                },
                "attempts": 1,
                "duration": 0.2,
            },
            None,
        ),
        (
            "service.bound",
            {
                "service": "tracker",
                "kind": "rust",
                "methods": 3,
                "generation": 1,
                "unchecked": ["odd"],
            },
            None,
        ),
        (
            "service.described",
            {
                "service": "tracker",
                "generation": 2,
                "changes": {"added": ["new"], "removed": ["old"], "changed": ["same"]},
                "unchecked": [],
            },
            None,
        ),
        (
            "service.call.received",
            {
                "call": 1,
                "service": "tracker",
                "kind": "rust",
                "method": "file-issue",
                "generation": 1,
                "agent": "primary",
                "execid": 2,
                "invocation": None,
                "deadline": 600.0,
                "arguments": '{"title":"t"}',
            },
            a,
        ),
        (
            "service.call.dispatched",
            {"call": 1, "service": "tracker", "method": "file-issue", "agent": "primary"},
            a,
        ),
        (
            "service.call.cancel.sent",
            {"call": 1, "service": "tracker", "agent": "primary", "reason": "deadline"},
            a,
        ),
        (
            "service.call.ended",
            {
                "call": 1,
                "service": "tracker",
                "kind": "rust",
                "method": "file-issue",
                "agent": "primary",
                "execid": 2,
                "outcome": "unknown",
                "category": None,
                "reason": "deadline",
                "detail": None,
                "bytes": None,
                "duration": 605.0,
                "body": None,
            },
            a,
        ),
        (
            "mcp.service.paused",
            {"service": "my_fs", "how": "hold", "proven": False, "calls": [1]},
            None,
        ),
        ("mcp.service.resumed", {"service": "my_fs", "proven": True}, None),
        ("mcp.service.stopped", {"service": "my_fs", "how": "stopped", "proven": True}, None),
        (
            "service.call.received",
            {
                "call": 2,
                "service": "my_fs",
                "kind": "mcp",
                "method": "read-file",
                "generation": 2,
                "agent": "primary",
                "execid": 2,
                "invocation": None,
                "deadline": 600.0,
                "arguments": None,
                "tool": "read-file",
                "listing": 2,
            },
            a,
        ),
        (
            "service.call.ended",
            {
                "call": 2,
                "service": "my_fs",
                "kind": "mcp",
                "method": "read-file",
                "agent": "primary",
                "execid": 2,
                "outcome": "returned",
                "category": None,
                "reason": None,
                "detail": None,
                "bytes": 120,
                "duration": 0.2,
                "body": None,
                "tool": "read-file",
                "listing": 2,
                "state": "response_received",
                "failure": None,
                "is_error": True,
                "blocks": {"text": 1},
                "structured": False,
            },
            a,
        ),
        (
            "mcp.service.relisted",
            {"service": "my_fs", "agent": "primary", "listing": 2, "undecoded": []},
            None,
        ),
        ("mcp.service.list.changed", {"service": "my_fs"}, None),
        (
            "mcp.service.disconnected",
            {"service": "my_fs", "cause": {"kind": "transport", "message": "Transport closed"}},
            None,
        ),
        (
            "mcp.service.reconnected",
            {"service": "my_fs", "attempts": 1, "listing": 3, "undecoded": []},
            None,
        ),
        ("binding.injected", {"binding": "notes", "type": "__main__.Notes"}, None),
        ("binding.exited", {"bindings": ["repo"], "cause": "it was killed by SIGKILL"}, None),
        ("session.state", {"state": "closing"}, None),
        ("interpreter.exited", {"cause": "c", "expected": False}, None),
        ("agent.stopped", {}, a),
        (
            "session.report",
            {
                "plans": [{"agent": "c1", "lists": [{"id": "migration", "revision": 7,
                           "counts": {"pending": 2, "in_progress": 0, "blocked": 1,
                                      "completed": 3, "cancelled": 0}}]}],
                "closed_by": {"by": "interpreter_exited", "cause": "c"},
                "stopped": {"state": "not_proven", "reason": "r"},
                "executions": [{"execid": 2, "status": "unknown"}],
                "hosted": [
                    {
                        "request": 1,
                        "agent": "primary",
                        "binding": "repo",
                        "outcome": "unknown",
                        "reason": "killed",
                    }
                ],
                "services": [
                    {
                        "call": 1,
                        "service": "tracker",
                        "method": "file-issue",
                        "agent": "primary",
                        "outcome": "unknown",
                        "category": None,
                        "reason": "closed",
                    }
                ],
                "bindings": {
                    "names": ["repo"],
                    "group_empty": True,
                    "killed": False,
                    "survivors": [],
                    "exited": "it was killed by SIGKILL",
                },
                "requests": [
                    {"request": 9, "child": "c1", "channel": "fizz", "outcome": "closed"},
                    {"request": 10, "child": "c1", "channel": None, "outcome": "terminated"},
                ],
                "channels": [
                    {
                        "channel": "inbox",
                        "holder": "c2",
                        "unread": ["m-2"],
                        "sends": [
                            {"item": 9, "agent": "c2", "outcome": "uncertain", "reason": "r"},
                        ],
                        "uncertain": [
                            {
                                "item": 7,
                                "agent": "c2",
                                "outcome": "accepted",
                                "reason": "the ack was lost",
                                "reference": "found-late",
                            },
                        ],
                        "unacknowledged": ["m-1"],
                        "requests": [
                            {
                                "request": 11,
                                "direction": "inbound",
                                "item": "q-1",
                                "end": "closed",
                                "acknowledged": False,
                            },
                        ],
                    },
                ],
                "mcp_services": [
                    {
                        "service": "my_fs",
                        "placement": "sidecar",
                        "outcome": "ready",
                        "how": "stopped",
                        "proven": True,
                    },
                ],
                "mcp_uncertain": [
                    {
                        "call": 7,
                        "service": "my_fs",
                        "tool": "write-file",
                        "agent": "primary",
                        "failure": "transport",
                        "reason": None,
                    },
                ],
                "verdict": "not_proven_stopped",
            },
            None,
        ),
        ("session.state", {"state": "reported"}, None),
    ]
    return [(kind, data | {"redacted": ["traceback"]}, subject) for kind, data, subject in events]


# The tags rig's JSON tells a turn's items apart by. The string sweep leaves them as they are, so
# each item is read the way it would be; the sweep of every field plants them too.
TAGS = r"(turn\.committed\.data\.messages\.\d+|model\.call\.data\.opening)(\..+)?\.(role|type|kind)"

# Where a field is not on the page, and why. Everything else the sweep plants must be found.
NOT_SHOWN = [
    # A refusal names the execution that held the interpreter; its reason says only that one did.
    r"exec\.refused\.data\.reason",
    # The model that answered each call is named by the attempt that answered it.
    r"model\.round\.(completed|failed|dropped)\.data\.calls\.\d+\.model",
    # A message's channel and ends are shown from its sending, which a taking or a refusal repeats.
    r"message\.(received|refused)\.data\.(channel|from|to)",
    # The model is shown from agent.started, which names the same one.
    r"model\.instructions\.data\.model",
    # The provider's id for a tool call, and the call a result answers: rig's or the
    # provider's, either way an identifier and not a reading.
    r"turn\.committed\.data\.messages\.\d+\.content\.\d+\.(id|call)\.(provider|local)",
    # The tool a result came from is the call's, shown with the call.
    r"turn\.committed\.data\.messages\.\d+\.content\.\d+\.name",
    # The provider's own item behind a block, which the block's text already renders.
    r"turn\.committed\.data\.messages\.\d+\.content\.\d+\.native(\..+)?",
    # Which provider and model wrote a turn, and how it stopped, are the call's to show.
    r"turn\.committed\.data\.messages\.\d+\.(origin\..+|stop)",
    # In OutRig's own form: a call's id and the call a result answers, which are identifiers and
    # not readings; the tool a result came from, shown with its call; and which provider style
    # and model wrote a part, which the call shows.
    r"turn\.committed\.data\.messages\.\d+\.parts\.\d+\.(id|call|name)",
    r"turn\.committed\.data\.messages\.\d+\.parts\.\d+\.(provider|provenance\..+)",
    # A provider's own item behind a part, which the part's text already renders, and the data of
    # an opaque part: a signature or ciphertext only its provider reads.
    r"turn\.committed\.data\.messages\.\d+\.parts\.\d+\.(item|data)(\..+)?",
    # A connection's own id, the container end, its Zeek state, and the session and container it
    # belongs to, which the page already names.
    r"network\.(uid|id\.orig_h|conn_state|outrig\.session_id|outrig\.container)",
]


class Planter:
    """Replaces each string -- or, with `every_leaf`, each value that is not a list or an object
    -- with a payload, and keeps which field each payload's marker was planted in."""

    def __init__(self, every_leaf: bool) -> None:
        self.every_leaf = every_leaf
        self.where: dict[str, str] = {}

    def __call__(self, value: object, path: str) -> object:
        if isinstance(value, dict):
            return {k: self(v, f"{path}.{k}") for k, v in value.items()}
        if isinstance(value, list):
            return [self(v, f"{path}.{i}") for i, v in enumerate(value)]
        if self.every_leaf or (isinstance(value, str) and not re.fullmatch(TAGS, path)):
            marker = f"F{len(self.where)}"
            self.where[marker] = path
            return payload(marker)
        return value

    def events(self) -> list:
        return [
            (kind, self(data, f"{kind}.data"), self(subject, f"{kind}.subject"))
            for kind, data, subject in every_event()
        ]


class RenderSession(unittest.TestCase):
    def test_projection_evidence_and_redacted_fields_are_shown(self) -> None:
        self.write([("hosted.ended", {"request": 1, "outcome": "raised", "traceback": None,
                                      "redacted": ["traceback", "<host-field>"]})])
        page = self.page()
        self.assertIn("embedder (redacted fields recorded at id 1)", page)
        self.assertIn("redacted", page)
        self.assertIn("&lt;host-field&gt;", page)
        self.write([("hosted.ended", {"request": 1, "outcome": "raised", "traceback": "host"})])
        page = self.page()
        self.assertIn("operator / unspecified (no redacted fields recorded)", page)

    def setUp(self) -> None:
        self.assertIsNotNone(UV, "uv is not on PATH; these tests run the renderer through it")
        self.dir = Path(self.enterContext(tempfile.TemporaryDirectory())) / "session"
        (self.dir / "logs").mkdir(parents=True)
        # What a `serving` run printed, filled in as it ends, and what it printed before its URL.
        self.served = subprocess.CompletedProcess[str]([], 0, "", "")
        self.printed_first: list[str] = []

    def write(
        self,
        events: list,
        network: list[dict] | None = None,
        session: object = None,
        tail: bytes = b"",
        where: Path | None = None,
    ) -> None:
        where = where or self.dir
        lines = []
        for n, event in enumerate(events, 1):
            kind, data, *subject = event
            lines.append(json.dumps(envelope(n, kind, data, *subject)) + "\n")
        (where / EVENTS).write_bytes("".join(lines).encode() + tail)
        if network is not None:
            text = "".join(json.dumps(r) + "\n" for r in network)
            (where / NETWORK).write_text(text)
        if session is None:
            session = {
                "id": "20261001T120000-f00d",
                "started_at": "2026-10-01T12:00:00Z",
                "container_name": "outrig-x",
                "image_tag": "alpine",
                "working_dir": "/repo",
                "session_dir": str(where),
            }
        if session is not False:
            body = session if isinstance(session, str) else json.dumps(session)
            (where / "session.json").write_text(body)

    def record(self, where: Path) -> Path:
        """A session that recorded, at `where` rather than at `self.dir`."""
        (where / "logs").mkdir(parents=True)
        self.write(ordinary(), where=where)
        return where

    def elsewhere(self) -> tuple[Path, dict[str, str | None]]:
        """A home directory of this test's own, and the environment that puts the renderer in it,
        so that nothing of the developer's is read; `uv` keeps its own directories."""
        home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        env: dict[str, str | None] = {
            "HOME": str(home),
            "XDG_DATA_HOME": str(home / "data"),
            "XDG_CONFIG_HOME": str(home / "config"),
            **uv_keeps(),
        }
        return home, env

    def environment(self, env: dict[str, str | None] | None = None) -> dict[str, str]:
        """The environment a run gets: this one, laid over with `env`, a None in it taking a
        variable away."""
        environment = {k: v for k, v in os.environ.items() if k != "VIRTUAL_ENV"}
        for name, value in (env or {}).items():
            if value is None:
                environment.pop(name, None)
            else:
                environment[name] = value
        return environment

    def run_renderer(
        self,
        *args: str | Path,
        env: dict[str, str | None] | None = None,
        cwd: Path | None = None,
    ) -> subprocess.CompletedProcess[str]:
        """Run the renderer as a person does. `env` is laid over the environment, a None in it
        taking a variable away; `cwd` is where it runs, the repo being where a test runs."""
        return subprocess.run(
            [UV, "run", "--quiet", "--script", RENDERER, *args],
            capture_output=True,
            text=True,
            env=self.environment(env),
            cwd=cwd,
            timeout=300,
        )

    @contextlib.contextmanager
    def serving(self, *args: str | Path) -> Iterator[str]:
        """The renderer serving `self.dir`, as `--host` does. Yields the URL it printed, leaving
        in `self.printed_first` what it printed before that, and on the way out stops it with the
        Ctrl-C a terminal sends: SIGINT to the whole group, so that `uv` and the script it runs
        each get the one a person would send. The finished run is left in `self.served`."""
        process = subprocess.Popen(  # noqa: S603 - the renderer, through uv, as a person runs it
            [UV, "run", "--quiet", "--script", RENDERER, self.dir, *args],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=self.environment(),
            start_new_session=True,
        )
        try:
            url = ""
            assert process.stdout is not None
            for line in process.stdout:
                url = line.strip()
                if url.startswith("http://"):
                    break
                self.printed_first.append(url)
            else:
                self.fail(f"it stopped without a URL, having printed {self.printed_first}")
            yield url
        finally:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGINT)
            out, err = process.communicate(timeout=120)
            self.served = subprocess.CompletedProcess(process.args, process.returncode, out, err)
        self.assertNotIn("Traceback", self.served.stderr)
        # 0 when the script answered the signal, which is what it does; a status of
        # killed-by-SIGINT when `uv`, which gets the same signal, ends on it rather than on its
        # child's exit. Either way the serving stopped, which the case after this one asserts.
        self.assertIn(self.served.returncode, (0, -signal.SIGINT), self.served.stderr)

    def page(self, events: list | None = None, **kw: object) -> str:
        """Render `events`, which must succeed, and return the page."""
        if events is not None:
            self.write(events, **kw)
        result = self.run_renderer(self.dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        out = self.dir / REPORT
        self.assertEqual(result.stdout.strip(), str(out))
        return out.read_text()

    def assert_no_markup(self, html: str) -> None:
        """The page has no script and no image of its own, so any is one the record planted."""
        for tag in ("<script", "<img"):
            self.assertNotIn(tag, html.lower())

    def assert_escaped(self, html: str, marker: str) -> None:
        self.assert_no_markup(html)
        self.assertIn(escaped(marker), html, f"{marker} is not on the page at all")

    # -- hostile input, field by field: each reaches the page by its own path ----------------

    def test_submitted_source_is_escaped(self) -> None:
        self.assert_escaped(self.page(ordinary(source=payload("SOURCE"))), "SOURCE")

    def test_a_traceback_is_escaped(self) -> None:
        self.assert_escaped(self.page(ordinary(error=payload("TRACEBACK"))), "TRACEBACK")

    def test_captured_output_is_escaped(self) -> None:
        self.assert_escaped(self.page(ordinary(output=payload("OUTPUT"))), "OUTPUT")

    def test_a_message_body_is_escaped(self) -> None:
        self.assert_escaped(self.page(ordinary(body=payload("BODY"))), "BODY")

    # -- and then every field ----------------------------------------------------------------

    def test_every_string_field_is_escaped_and_shown(self) -> None:
        plant = Planter(every_leaf=False)
        html = self.page(plant.events(), network=[plant(connection(), "network")])
        self.assert_no_markup(html)
        missing = [
            f"{marker} ({path})"
            for marker, path in plant.where.items()
            if escaped(marker) not in html
            and not any(re.fullmatch(rule, path) for rule in NOT_SHOWN)
        ]
        self.maxDiff = None
        self.assertEqual(missing, [], "fields planted but not on the page")

    def test_a_payload_in_any_field_of_any_type_is_escaped(self) -> None:
        plant = Planter(every_leaf=True)
        self.assert_no_markup(self.page(plant.events(), network=[plant(connection(), "network")]))

    def test_no_agent_event_renders_as_an_unknown_type(self) -> None:
        """Every `agent.*` kind, and `model.round.usage`, has its own handler: none of them
        falls back to the raw-data row an unhandled type gets, which names its kind as recorded
        rather than as the handler renders it."""
        html = self.page(every_event())
        for kind, _, _ in every_event():
            if kind.startswith("agent.") or kind == "model.round.usage":
                self.assertNotIn(f"org.outrig.{kind}", html)

    def test_a_late_reply_does_not_undo_an_ended_requests_attempt_count(self) -> None:
        """Cancellation racing an answer being checked can end a request before a reply the
        interpreter already sent reaches the log: `ended(attempts=0)`, then `replied`, then
        `refused` once the late reply is read against the request's already-recorded end. The
        final count is authoritative and a later reply must not touch it."""
        c = "agent/c1"
        child = [
            ("agent.spawned", {"name": "n", "parent": "agent/primary", "kind": "request", "model": "m"}, c),
            ("agent.started", {"model": "m", "python": "3.13.15", "container": "x"}, c),
            ("agent.request.sent", {"request": 9, "channel": "ch", "sender": "agent/primary",
                                     "body": "b", "attempts_max": 3}, c),
            ("round.started", {"round": 1}, c),
            (
                "agent.request.ended",
                {"request": 9, "outcome": "cancelled", "attempts": 0, "rounds": [1], "cause": None},
                c,
            ),
            ("agent.request.replied", {"request": 9, "attempt": 1, "value": "late"}, c),
            ("agent.request.refused", {"request": 9, "ended": "cancelled"}, c),
        ]
        events = ordinary()
        html = self.page(events[:4] + child + events[4:])
        requests = html[html.index('id="requests"') :]
        self.assertIn('<td class="n">0</td>', requests)

    def test_a_cancel_says_whether_its_sender_or_the_host_made_it(self) -> None:
        """A cancel with no `reason` is its sender's. One with a `reason` is the host's, made when
        the child's rounds left the request unanswered, and the page says why."""
        c = "agent/c1"
        why = "request 10 was cancelled: the child ended its rounds without answering it"
        child = [
            ("agent.spawned", {"name": "n", "parent": "agent/primary", "kind": "request", "model": "m"}, c),
            ("agent.started", {"model": "m", "python": "3.13.15", "container": "x"}, c),
            *(
                ("agent.request.sent", {"request": n, "channel": "ch", "sender": "agent/primary",
                                         "body": "b", "attempts_max": 3}, c)
                for n in (9, 10)
            ),
            ("round.started", {"round": 1}, c),
            ("agent.request.cancelled", {"request": 9, "received": False, "reason": None}, c),
            ("agent.request.cancelled", {"request": 10, "received": True, "reason": why}, c),
        ]
        events = ordinary()
        html = self.page(events[:4] + child + events[4:])
        self.assertIn("request 9: cancelled by its sender (not yet taken)", html)
        self.assertIn(f"request 10: cancelled by the host (already taken): {why}", html)

    def test_an_external_request_is_its_holders_and_names_its_sender(self) -> None:
        """A request the owner pushed on an inbound channel names its sender as the backend gave
        it, which is no agent: no section is made for them. A cancel the channel's close made
        says so, as its `by` does, rather than calling it the host's."""
        c = "agent/c1"
        closed = "the channel's far end closed it: peer gone"
        attached = {"channel": "questions", "kind": "request", "direction": "inbound",
                    "receives": "str", "sends": "str", "bound": 8, "wake": "wake"}
        child = [
            ("agent.spawned", {"name": "n", "parent": "owner", "kind": "request", "model": "m"}, c),
            ("agent.started", {"model": "m", "python": "3.13.15", "container": "x"}, c),
            ("channel.attached", attached, c),
            ("agent.request.sent", {"request": 9, "channel": "questions", "sender": "bob",
                                     "body": "b", "attempts_max": 3}, c),
            ("round.started", {"round": 1}, c),
            ("agent.request.cancelled",
             {"request": 9, "received": True, "by": "peer", "reason": closed}, c),
        ]
        events = ordinary()
        html = self.page(events[:4] + child + events[4:])
        self.assertIn("request 9 sent by bob (on questions)", html)
        self.assertNotIn('id="agent-bob"', html)
        self.assertNotIn(">bob</h3>", html)
        said = f"request 9: cancelled by the channel's close (already taken): {closed}"
        self.assertIn(said.replace("'", "&#39;"), html)

    def test_a_refused_answers_notice_is_not_a_second_end(self) -> None:
        """An inbound request failed and then answered again: the backend acknowledges the end's
        notice and the refused answer's, and the page says which each was, so the request does
        not read as ending twice."""
        a = "agent/primary"
        attached = {"channel": "questions", "kind": "request", "direction": "inbound",
                    "receives": "str", "sends": "str", "bound": 8, "wake": "wake"}
        asked = [
            ("channel.attached", attached, a),
            ("agent.request.sent", {"request": 9, "channel": "questions", "sender": "bob",
                                     "body": "b", "attempts_max": 3}, a),
            ("agent.request.failed", {"request": 9, "message": "no"}, a),
            ("channel.settled",
             {"request": 9, "channel": "questions", "item": "q-1", "refused": False}, a),
            ("agent.request.refused", {"request": 9, "ended": "failed"}, a),
            ("channel.settled",
             {"request": 9, "channel": "questions", "item": "q-1", "refused": True}, a),
        ]
        events = ordinary()
        html = self.page(events[:4] + asked + events[4:])
        self.assertEqual(html.count("recorded its end"), 1)
        self.assertIn(
            "request 9: the backend of questions recorded a refused answer to it (item q-1)", html
        )

    def test_questions_are_rendered_where_asked_with_outcomes_and_open_time(self) -> None:
        a = "agent/primary"
        asked = []
        for qid in ("q-7k3f", "q-9h2m", "q-0azx", "q-v4jp"):
            asked.append(("agent.question.asked", {
                "question": qid,
                "body": json.dumps({"text": "<script>pick</script>", "choices": [
                    {"label": "A", "description": "first option"},
                    {"label": "B", "description": "second option"}],
                    "multiple": True, "other": True,
                    "context": {"description": "Longer <script>background</script>",
                                "references": [{"path": "src/parser.rs", "line": 12,
                                                "end_line": 18, "description": "current parser"}]}}),
            }, a))
        asked += [
            ("agent.question.answered", {"question": "q-7k3f", "answer": {
                "choices": ["A"], "text": "also", "by": "user", "chain": []}}, a),
            ("agent.question.declined", {"question": "q-9h2m", "reason": "not relevant"}, a),
            ("agent.question.cancelled", {"question": "q-0azx", "reason": "closed"}, a),
            ("agent.question.refused", {"question": "q-0azx", "reason": "late answer"}, a),
        ]
        events = ordinary()
        html = self.page(events[:4] + asked + events[4:])
        for phrase in ("question q-7k3f asked by", "first option", "second option", "answered",
                       "declined", "cancelled", "still open when the record ended",
                       "not relevant", "late answer", "open for", "also", "user",
                       "Longer &lt;script&gt;background&lt;/script&gt;", "src/parser.rs:12-18",
                       "current parser"):
            self.assertIn(phrase, html)
        self.assertIn('id="question-q-7k3f"', html)
        self.assertIn('href="#question-q-7k3f"', html)
        self.assertNotIn("Question #", html)
        self.assertNotIn("<script>pick</script>", html)
        self.assertIn("&lt;script&gt;pick&lt;/script&gt;", html)

    def test_named_questions_have_safe_unique_links(self) -> None:
        events = ordinary()
        names = ["target-branch", "Target branch / 🦀", '<script>name</script>', "17"]
        for name in names:
            events[1:1] = [
                ("agent.question.asked", {"question": name, "body": '{"text":"pick"}'}, "agent/primary"),
                ("agent.question.answered", {"question": name, "answer": {"text": "yes"}}, "agent/primary"),
            ]
        html = self.page(events)
        for name in names:
            anchor = "question-name-" + name.encode().hex()
            self.assertIn(f'id="{anchor}"', html)
            self.assertIn(f'href="#{anchor}"', html)
        self.assertIn("question Target branch / 🦀", html)
        self.assertNotIn("<script>name</script>", html)

    def test_legacy_numeric_question_ids_remain_linkable(self) -> None:
        events = ordinary()
        events[1:1] = [
            ("agent.question.asked", {"question": 17, "body": '{"text":"pick"}'}, "agent/primary"),
            ("agent.question.answered", {"question": 17, "answer": {"text": "yes"}}, "agent/primary"),
        ]
        html = self.page(events)
        self.assertIn('id="question-17"', html)
        self.assertIn('href="#question-17"', html)

    def test_an_outbound_requests_send_is_its_own(self) -> None:
        """What became of an outbound request's send is the request's: it is on the request's
        row, and no message is made for the item it was sent as."""
        a = "agent/primary"
        attached = {"channel": "asks", "kind": "request", "direction": "outbound",
                    "receives": "str", "sends": "str", "bound": 8, "wake": "wake"}
        asked = [
            ("channel.attached", attached, a),
            ("channel.request.sent",
             {"request": 5, "channel": "asks", "item": 31, "body": '"may I?"'}, a),
            ("channel.item.outcome",
             {"channel": "asks", "item": 31, "outcome": "accepted", "reason": None,
              "reference": "ref-9"}, a),
        ]
        events = ordinary()
        html = self.page(events[:4] + asked + events[4:])
        self.assertIn("request 5 on asks: its send accepted at the backend (ref-9)", html)
        self.assertIn('<span class="label">its send accepted at the backend (ref-9)</span>', html)
        self.assertNotIn('id="msg-31"', html)
        self.assertNotIn("message 31", html)

    def test_a_resolution_is_the_items_outcome(self) -> None:
        """An item uncertain at the backend and then resolved by asking it reads as what the
        backend answered: a message's outcome, on its row; an outbound request's send, or its
        withdrawal, on the request's."""
        a = "agent/primary"
        attached = {"channel": "asks", "kind": "request", "direction": "outbound",
                    "receives": "str", "sends": "str", "bound": 8, "wake": "wake"}
        uncertain = {"outcome": "uncertain", "reason": "lost", "reference": None}
        resolved = [
            ("message.sent", {"message": 30, "channel": "inbox", "from": a, "to": "backend",
                              "sender": None, "body": '"x"'}, a),
            ("channel.item.outcome", {"channel": "inbox", "item": 30, **uncertain}, a),
            ("channel.item.resolved",
             {"channel": "inbox", "item": 30, "request": None, "operation": "send",
              "answer": "accepted", "reason": None, "reference": "row-3"}, a),
            ("channel.attached", attached, a),
            ("channel.request.sent",
             {"request": 5, "channel": "asks", "item": 31, "body": '"may I?"'}, a),
            ("channel.item.outcome", {"channel": "asks", "item": 31, **uncertain}, a),
            ("channel.item.resolved",
             {"channel": "asks", "item": 31, "request": 5, "operation": "withdrawal",
              "answer": "replied", "reason": None, "reference": None}, a),
        ]
        events = ordinary()
        html = self.page(events[:4] + resolved + events[4:])
        self.assertIn("message 30: accepted at the backend, its send resolved (row-3)", html)
        self.assertIn(
            "request 5 on asks: replied at the backend, its withdrawal resolved", html
        )
        self.assertNotIn('id="msg-31"', html)

    def test_identical_sources_join_by_call_not_submission_order(self) -> None:
        events = [
            ("round.started", {"round": 1, "requests": None}),
            ("exec.submitted", {"execid": 4, "source": "same()", "call": "second"}),
            ("exec.submitted", {"execid": 5, "source": "same()", "call": "first"}),
            ("turn.committed", {"turn": 0, "round": 1, "messages": [
                {"role": "assistant", "parts": [
                    {"type": "tool_call", "id": call, "name": "submit_python",
                     "arguments": {"source": "same()"}}
                    for call in ["first", "second"]
                ]},
            ]}),
        ]
        page = self.page(events)
        self.assertIn('submitted as exec 5 -- <a href="#exec-5">', page)
        self.assertIn('submitted as exec 4 -- <a href="#exec-4">', page)
        self.assertLess(page.index('submitted as exec 5 -- <a href="#exec-5">'),
                        page.index('submitted as exec 4 -- <a href="#exec-4">'))
        self.assertNotIn("matched by source text", page)
        # An explicit, different id must not silently turn into a content match.
        events[1][1]["call"] = "different"
        page = self.page(events)
        self.assertNotIn('submitted as exec 4 -- <a href="#exec-4">', page)
        self.assertIn("with no submission of this source recorded", page)

    def test_a_lost_commit_cannot_lend_its_call_id_to_a_later_response(self) -> None:
        for old_source in ["old()", "new()"]:
            with self.subTest(old_source=old_source):
                events = [
                    ("round.started", {"round": 1}),
                    ("model.call", model_call(0, 1)),
                    ("exec.submitted", {"execid": 4, "source": old_source, "call": "c"}),
                    # The earlier turn.committed was lost. The provider reuses c.
                    ("model.call", model_call(1, 1)),
                    ("exec.submitted", {"execid": 5, "source": "new()", "call": "c"}),
                    ("turn.committed", {"turn": 1, "round": 1, "messages": [
                        {"role": "assistant", "parts": [
                            {"type": "tool_call", "id": "c", "name": "submit_python",
                             "arguments": {"source": "new()"}},
                        ]},
                    ]}),
                ]
                page = self.page(events)
                self.assertIn('submitted as exec 5 -- <a href="#exec-5">', page)
                self.assertNotIn("submitted as exec 4", page)

    def test_ambiguous_or_inconsistent_execution_candidates_are_not_joined(self) -> None:
        for calls, sources in [
            (["c", "c"], ["old()", "new()"]),
            (["c", "c"], ["new()", "new()"]),
            ([None, None], ["new()", "new()"]),
            (["c"], ["old()"]),
        ]:
            with self.subTest(calls=calls, sources=sources):
                events = [("round.started", {"round": 1}), ("model.call", model_call(0, 1))]
                events += [("exec.submitted", {"execid": i + 4, "source": source, "call": call})
                           for i, (call, source) in enumerate(zip(calls, sources))]
                # A missing model.call leaves no reliable boundary between candidates.
                events.append(("turn.committed", {"turn": 1, "round": 1, "messages": [
                    {"role": "assistant", "parts": [
                        {"type": "tool_call", "id": "c", "name": "submit_python",
                         "arguments": {"source": "new()"}},
                    ]},
                ]}))
                page = self.page(events)
                self.assertNotIn("submitted as exec", page)
                self.assertIn("with no submission of this source recorded", page)

    def test_a_commit_expires_unmatched_candidates_when_the_next_call_is_lost(self) -> None:
        events = [
            ("round.started", {"round": 1}),
            ("model.call", model_call(0, 1)),
            ("exec.submitted", {"execid": 4, "source": "new()", "call": "c"}),
            ("turn.committed", {"turn": 0, "round": 1, "messages": []}),
            ("exec.submitted", {"execid": 5, "source": "new()", "call": "c"}),
            ("turn.committed", {"turn": 1, "round": 1, "messages": [
                {"role": "assistant", "parts": [
                    {"type": "tool_call", "id": "c", "name": "submit_python",
                     "arguments": {"source": "new()"}},
                ]},
            ]}),
        ]
        page = self.page(events)
        self.assertIn('submitted as exec 5 -- <a href="#exec-5">', page)
        self.assertNotIn("submitted as exec 4", page)

    def test_null_call_and_older_logs_label_source_fallback(self) -> None:
        for explicit_null in [False, True]:
            with self.subTest(explicit_null=explicit_null):
                events = ordinary()
                if explicit_null:
                    next(d for k, d in events if k == "exec.submitted")["call"] = None
                    turn = next(d for k, d in events if k == "turn.committed")
                    # rig issues a local id when the provider supplies none; the execution
                    # event deliberately keeps call=null rather than claiming a provider id.
                    local_id = "ca03f6a8-801d-4b89-9fea-1c0c8d4a1dab"
                    turn["messages"][1]["parts"][-1].update(id=local_id, issued=True)
                    turn["messages"][-1]["parts"][0].update(call=local_id, issued=True)
                page = self.page(events)
                self.assertIn("submitted as exec 4 (matched by source text, not by id)", page)

    def test_refusals_show_source_and_join_even_an_error_result(self) -> None:
        for holder in [None, 9]:
            with self.subTest(holder=holder):
                events = ordinary(source="refused_source()")
                events = [("exec.refused", d | {"holder": holder, "reason": "closed",
                                               "call": "toolu_1"})
                          if k == "exec.submitted" else (k, d)
                          for k, d in events if k != "exec.completed"]
                turn = next(d for k, d in events if k == "turn.committed")
                turn["messages"][-1]["parts"][0]["error"] = True
                page = self.page(events)
                self.assertIn('submitted as exec 4 -- <a href="#exec-4">', page)
                entry = page[page.index('<div class="exec" id="exec-4"'):]
                self.assertIn("refused_source()", entry)
                self.assertNotIn("Its source is in the turn", page)

    def test_message_execution_join_is_labeled_as_a_claim(self) -> None:
        for execid in [4, None]:
            with self.subTest(execid=execid):
                events = ordinary()
                next(d for k, d in events if k == "message.received")["execid"] = execid
                page = self.page(events)
                if execid is None:
                    self.assertNotIn("as the agent", page)
                else:
                    self.assertIn('exec 4 (as the agent&#39;s code reported) -- <a href="#exec-4">', page)

    def test_producer_task_is_an_escaped_fact(self) -> None:
        page = self.page([("session.producer", {
            "name": "outrig", "version": "0.3.0", "schema": 1, "task": "job-42<owner>",
        }, None)])
        self.assertIn("job-42&lt;owner&gt;", page)
        self.assertIn("task", page)

    def test_a_session_with_no_primary_titles_its_shared_section_session(self) -> None:
        """`no_primary()` means `agent/primary` never names a real agent, so the section a
        shared, subjectless event joins must not claim to be one -- and, since neither that
        section nor the owner's ever opens a round, each is titled plainly rather than as if one
        were coming, the way a child's own legitimate prelude still is."""
        html = self.page(no_primary_session())
        self.assertNotIn("primary", html)
        self.assertIn('<h3 id="agent-0">session</h3>', html)
        self.assertIn('<h3 id="agent-1">agent/c1</h3>', html)
        self.assertIn('<h3 id="agent-2">owner</h3>', html)
        self.assertIn("Round 1 -- completed", html)
        session_section = html[html.index('id="agent-0"') : html.index('id="agent-1"')]
        self.assertIn("Session events", session_section)
        self.assertNotIn("Before the first round", session_section)
        self.assertNotIn("Outside a round", session_section)
        child_section = html[html.index('id="agent-1"') : html.index('id="agent-2"')]
        self.assertIn("Before the first round", child_section)
        owner_section = html[html.index('id="agent-2"') :]
        self.assertIn("Owner events", owner_section)
        self.assertNotIn("Before the first round", owner_section)
        self.assertNotIn("Outside a round", owner_section)

    def test_an_unheld_channels_events_stay_in_the_session_section(self) -> None:
        """An item pushed on an external channel no agent holds yet, and the owner's close of it,
        carry no subject: in a session with no primary they are the session's, and nothing
        names a primary the session never had."""
        events = no_primary_session()
        unheld = [
            (
                "message.sent",
                {
                    "message": 7,
                    "channel": "inbox",
                    "from": "backend",
                    "to": "none",
                    "sender": "alice",
                    "body": "first",
                },
                None,
            ),
            ("channel.closed", {"channel": "inbox", "reason": "peer gone"}, None),
        ]
        html = self.page([events[0], *unheld, *events[1:]])
        self.assertNotIn("primary", html)
        session_section = html[html.index('id="agent-0"') : html.index('id="agent-1"')]
        self.assertIn("backend (from alice) -&gt; none on inbox: first", session_section)
        self.assertIn("channel inbox closed: peer gone", session_section)

    def test_question_transport_mapping_survives_delayed_request_publication(self) -> None:
        events = ordinary()
        a = "agent/primary"
        events[1:1] = [
            ("agent.question.asked", {"question": "target-branch", "request": 71,
                                       "body": '{"text":"which?"}'}, "agent/c1"),
            ("agent.question.forwarded", {"question": "target-branch", "hop": "target-branch-2",
                "hop_request": 74, "target": "c3", "chain": ["c1", "primary"]}, a),
            ("agent.request.sent", {"request": 73, "channel": "other", "sender": a,
                                     "body": '"unrelated"', "attempts_max": 3}, "agent/c2"),
            ("agent.request.sent", {"request": 74, "channel": "q", "sender": a,
                                     "body": '{"text":"which?"}', "attempts_max": 3}, "agent/c3"),
            ("agent.request.ended", {"request": 74, "outcome": "accepted", "attempts": 1,
                                      "rounds": [2]}, "agent/c3"),
        ]
        html = self.page(events)
        self.assertIn("forwarded to c3 as target-branch-2", html)
        self.assertIn('transport request</div><pre>71</pre>', html)
        self.assertIn('delegated transport request</div><pre>74</pre>', html)
        self.assertIn('id="req-74"', html)
        self.assertIn("request 74: accepted", html)

    def test_child_question_hops_show_chain_and_outcome(self) -> None:
        events = ordinary()
        a = "agent/primary"
        events[1:1] = [
            ("agent.question.asked", {"question": "q-7k3f", "body": '{"text":"which?"}',
                                      "chain": ["c2", "c1"]}, a),
            ("agent.question.escalated", {"question": "q-7k3f", "hop": "q-9h2m", "target": "user",
                                          "chain": ["c2", "c1", "primary"]}, a),
            ("agent.question.forwarded", {"question": "q-0azx", "hop": "q-v4jp", "target": "c3",
                                          "chain": ["c2", "primary"]}, a),
            ("agent.question.answered", {"question": "q-7k3f", "answer": {"text": "yes",
                                          "by": "user", "chain": ["c2", "c1", "primary"]}}, a),
        ]
        html = self.page(events)
        for expected in ["asker chain", "c2 -&gt; c1 -&gt; primary", "escalated to user as q-9h2m",
                         "forwarded to c3 as q-v4jp", "question q-7k3f: answered"]:
            self.assertIn(expected, html)

    def test_a_message_uncertain_at_the_close_is_in_the_shutdown_summary(self) -> None:
        """A message whose send was uncertain when admission closed is not one of the close's
        sends: the summary lists it apart, with what its backend said since -- the outcome, and
        its reference or why it is still uncertain."""
        report = {
            "closed_by": {"by": "owner"},
            "stopped": {"state": "proven"},
            "executions": [],
            "hosted": [],
            "bindings": None,
            "channels": [
                {
                    "channel": "inbox",
                    "holder": "c2",
                    "uncertain": [
                        {
                            "item": 7,
                            "agent": "c2",
                            "outcome": "accepted",
                            "reason": None,
                            "reference": "found-late",
                        },
                        {
                            "item": 8,
                            "agent": "c2",
                            "outcome": "uncertain",
                            "reason": "the store is down",
                            "reference": None,
                        },
                    ],
                },
            ],
            "verdict": "clean",
        }
        events = [(kind, report if kind == "session.report" else data) for kind, data in ordinary()]
        html = self.page(events)
        self.assertIn("uncertain at the close, item 7 by c2: accepted (found-late)", html)
        self.assertIn("uncertain at the close, item 8 by c2: uncertain (the store is down)", html)

    def test_a_plan_id_cannot_forge_a_shutdown_summary_row(self) -> None:
        forged = "agent c2 plan release revision 99: completed=64, pending=0"
        plan_id = 'migration\n' + forged + '\r\t"\\\u2028'
        report = {
            "closed_by": {"by": "owner"},
            "stopped": {"state": "proven"},
            "verdict": "clean",
            "plans": [{"agent": "c1", "lists": [{"id": plan_id, "revision": 7,
                       "counts": {"pending": 2, "completed": 1}}]}],
        }
        page = self.page([("session.report", report, None)])
        expected = f"agent c1 plan {json.dumps(plan_id)} revision 7: pending=2, completed=1"
        self.assertIn(expected, html.unescape(page))
        self.assertNotIn("\n" + forged, page)
        self.assertNotIn("\u2028", page)

    def test_shared_events_with_no_subject_join_the_primary_section(self) -> None:
        """`session.state`, `session.report`, and the rest of what the schema gives no subject
        are session-level, not a second agent's: they join the main agent's own section, the way
        a single shared timeline held them before sections existed."""
        events = ordinary()
        wrapped = [
            ("session.state", {"state": "starting"}, None),
            *events,
            ("session.state", {"state": "closing"}, None),
        ]
        html = self.page(wrapped)
        # One section only: a session-level event joins it rather than starting a second one,
        # so no per-section heading is needed, the same as for any other single-agent session.
        self.assertNotIn('<h3 id="agent-', html)
        self.assertLess(html.rindex("Round 1 -- completed"), html.rindex("closing"))

    def test_continuation_section_interprets_all_lifecycle_events(self) -> None:
        page = self.page(every_event())
        section = page.split('<h2 id="continuation">', 1)[1].split('<h2 id="timeline">', 1)[0]
        for kind, _, _ in every_event():
            if kind.startswith("continuation."):
                self.assertIn(f'<span class="kind">{kind}</span>', section)
        self.assertNotIn("does not interpret", section)
        for detail in ("not preparation or a save", "not proof of capture", "not publication",
                       "prior effects are not rolled back", "Unproven writers",
                       "First-round resume notice", "notice entries omitted", "restored (1)",
                       "omitted (1)", "kept (1)", "lost (1)", "changed (1)",
                       "refusals_omitted", "reviewed_at", "alias_fallback"):
            self.assertIn(detail, section)
        self.assertIn('href="#continuation"', page)
        targets = re.findall(r'id="(continuation-event-[0-9]+)"', page)
        self.assertEqual(len(targets), 9)
        self.assertEqual(len(set(targets)), len(targets))
        for target in targets:
            self.assertIn(f'href="#{target}"', page)

    def test_resume_updates_share_checkpoint_but_keep_each_notice(self) -> None:
        checkpoint = {"session": "saved", "sequence": 2, "since": 17, "digest": "digest",
                      "resumed_from": None}
        page = self.page([
            ("continuation.resumed", {"outcome": {"checkpoint": checkpoint, "notice": "first notice"}}, None),
            ("continuation.resumed", {"outcome": {"checkpoint": checkpoint, "notice": "updated notice",
                                                 "future_field": "future outcome detail"}}, None),
        ])
        self.assertEqual(len(re.findall(r'id="checkpoint-[a-f0-9]+"', page)), 1)
        self.assertEqual(page.count('First-round resume notice'), 2)
        self.assertIn("first notice", page)
        self.assertIn("updated notice", page)
        self.assertIn("future outcome detail", page)

    def test_continuation_tolerates_missing_and_wrong_typed_fields(self) -> None:
        events = []
        for kind, _, _ in every_event():
            if kind.startswith("continuation."):
                events.extend([(kind, {}, None), (kind, None, None)])
        events.extend([
            ("continuation.published", {"checkpoint": {"session": "../<bad>", "sequence": True,
              "since": [], "digest": "digest"}, "acknowledged": []}, None),
            ("continuation.resumed", {"outcome": {"checkpoint": [], "restored": {},
              "notice": ["<notice>"], "changed": None}}, None),
        ])
        page = self.page(events)
        self.assertIn("acknowledgement unknown", page)
        self.assertIn("&lt;notice&gt;", page)
        self.assertNotRegex(page, r'id="checkpoint-')

    def checkpoint_pair(self, name: str = "resuming") -> tuple[dict, Path]:
        checkpoint = {"session": "saving", "sequence": 2, "since": 17,
                      "digest": "checkpoint-content", "resumed_from": None}
        sibling = self.record(self.dir.parent / name)
        self.write([("continuation.published", {"checkpoint": checkpoint, "acknowledged": True}, None)])
        self.write([("continuation.resumed", {"outcome": {"checkpoint": checkpoint,
                    "notice": "resume here"}}, None)], where=sibling)
        return checkpoint, sibling

    def test_checkpoint_links_connect_both_reports_and_respect_out(self) -> None:
        checkpoint, sibling = self.checkpoint_pair()
        missing = self.page()
        self.assertIn("Resume recorded in resuming", missing)
        self.assertIn("report.html not generated", missing)
        self.assertNotIn('href="./../resuming/', missing)
        result = self.run_renderer(sibling)
        self.assertEqual(result.returncode, 0, result.stderr)
        page = self.page()
        target, = re.findall(r'id="(checkpoint-[a-f0-9]+)"', page)
        self.assertIn(f'href="./../resuming/report.html#{target}"', page)
        resumed_page = (sibling / REPORT).read_text()
        self.assertIn(f'href="./../session/report.html#{target}"', resumed_page)
        self.assertIn(f'id="{target}"', resumed_page)
        # Moving the output changes the relative URL, not the report it names.
        out = self.dir.parent / "elsewhere.html"
        result = self.run_renderer(self.dir, "--out", out)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f'href="./resuming/report.html#{target}"', out.read_text())

    def test_stale_sibling_reports_need_regeneration_before_linking(self) -> None:
        checkpoint, sibling = self.checkpoint_pair()
        # A report from before the resume event, and one from the old renderer, both exist
        # but neither contains the target. The log alone must not authorize a fragment link.
        self.write(ordinary(), where=sibling)
        result = self.run_renderer(sibling)
        self.assertEqual(result.returncode, 0, result.stderr)
        stale = (sibling / REPORT).read_text()
        self.write([("continuation.resumed", {"outcome": {"checkpoint": checkpoint}}, None)], where=sibling)
        for report in (stale, "<html><body>Older renderer without checkpoints</body></html>"):
            with self.subTest(report=report[:40]):
                (sibling / REPORT).write_text(report)
                page = self.page()
                self.assertIn("regenerate this report", page)
                self.assertNotIn('href="./../resuming/', page)
        result = self.run_renderer(sibling)
        self.assertEqual(result.returncode, 0, result.stderr)
        page = self.page()
        self.assertIn('href="./../resuming/report.html#checkpoint-', page)
        self.assertNotIn("regenerate this report", page)

    def test_sibling_checkpoint_index_reuses_unchanged_logs_and_invalidates_changes(self) -> None:
        self.checkpoint_pair()
        # Probe the cache through uv with the renderer's dependency installed, counting actual
        # JSONL reads rather than relying on request timing or filesystem access timestamps.
        source = r"""
import importlib.util
import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import patch
spec = importlib.util.spec_from_file_location("renderer", sys.argv[1])
m = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = m
spec.loader.exec_module(m)
directory = Path(sys.argv[2])
log = directory.parent / "resuming" / m.EVENTS
original = log.read_bytes()
index = m.CheckpointIndex()
with patch.object(m, "read_jsonl", wraps=m.read_jsonl) as read:
    with ThreadPoolExecutor(max_workers=4) as workers:
        results = list(workers.map(lambda _: index.matches(directory), range(4)))
    assert read.call_count == 1, read.call_count
    assert all(result == results[0] for result in results)
    assert results[0][0][1]
    # Appended data, including completion of a partial final line, invalidates the entry.
    with log.open("ab") as f:
        f.write(b'{')
    index.matches(directory)
    assert read.call_count == 2
    with log.open("ab") as f:
        f.write(original[1:])
    index.matches(directory)
    assert read.call_count == 3
    # An atomic replacement with the same size and mtime must not reuse the old inode's data.
    stamp = log.stat()
    replacement = log.with_suffix(".replacement")
    replacement.write_bytes(b' ' * stamp.st_size)
    os.utime(replacement, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
    replacement.replace(log)
    assert index.matches(directory)[0][1] == []
    assert read.call_count == 4
    log.write_bytes(original)
    assert index.matches(directory)[0][1]
    assert read.call_count == 5
    log.write_bytes(b'')
    assert index.matches(directory)[0][1] == []
    assert read.call_count == 6
    log.unlink()
    assert index.matches(directory) == []
    assert not index.entries
    log.write_bytes(original)
    assert index.matches(directory)[0][1]
    assert read.call_count == 7
    # Do not cache a read that raced a writer, even when it returned useful records.
    index.entries.clear()
    real_read = m.read_jsonl
    def changing(path, **kw):
        result = real_read(path, **kw)
        with path.open("ab") as f:
            f.write(b'\n')
        return result
    with patch.object(m, "read_jsonl", side_effect=changing):
        assert index.matches(directory)[0][1]
        assert not index.entries
"""
        result = subprocess.run(
            [UV, "run", "--quiet", "--with", "jinja2>=3.1", "python", "-c", source,
             str(RENDERER), str(self.dir)],
            capture_output=True, text=True, env=self.environment(), timeout=300,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_hosted_reload_discovers_appended_new_and_removed_sibling_matches(self) -> None:
        checkpoint, sibling = self.checkpoint_pair()
        self.write(ordinary(), where=sibling)
        resume = ("continuation.resumed", {"outcome": {"checkpoint": checkpoint}}, None)
        with self.serving("--host") as url:
            def page() -> str:
                with urllib.request.urlopen(url, timeout=10) as response:
                    return response.read().decode()
            self.assertNotIn("Resume recorded in resuming", page())
            with (sibling / EVENTS).open("a") as f:
                f.write(json.dumps(envelope(999, *resume)) + "\n")
            self.assertIn("Resume recorded in resuming", page())
            other = self.record(self.dir.parent / "new-resume")
            self.write([resume], where=other)
            self.assertIn("Resume recorded in new-resume", page())
            (sibling / EVENTS).unlink()
            self.assertNotIn("Resume recorded in resuming", page())
            self.assertIn("Resume recorded in new-resume", page())

    def test_checkpoint_links_match_full_identity_and_deduplicate_resume_updates(self) -> None:
        checkpoint, sibling = self.checkpoint_pair()
        self.write([
            ("continuation.resumed", {"outcome": {"checkpoint": checkpoint, "notice": "first"}}, None),
            ("continuation.resumed", {"outcome": {"checkpoint": checkpoint, "notice": "updated"}}, None),
        ], where=sibling)
        for field, value in (("session", "other"), ("sequence", 3), ("since", 18),
                             ("digest", "other-content")):
            other = self.record(self.dir.parent / f"different-{field}")
            self.write([("continuation.resumed", {"outcome": {
                "checkpoint": checkpoint | {field: value}}}, None)], where=other)
        damaged = self.record(self.dir.parent / "damaged")
        (damaged / EVENTS).write_bytes(b'[]\nnot JSON\n{"partial":')
        page = self.page()
        self.assertEqual(page.count("Resume recorded in resuming"), 1)
        self.assertNotIn("Resume recorded in different-", page)
        self.assertNotIn("Resume recorded in damaged", page)
        # Missing checkpoint lineage (a raw package restore) never joins a publication by name.
        self.write([("continuation.resumed", {"outcome": {"identity": "saving-2"}}, None)], where=sibling)
        self.assertNotIn("Resume recorded in", self.page())

    def test_checkpoint_link_paths_are_discovered_not_taken_from_event_text(self) -> None:
        checkpoint, sibling = self.checkpoint_pair('resume?query#fragment%"<tag>')
        hostile = checkpoint | {"session": "javascript:alert(1)/../../outside", "digest": payload("CHECKPOINT")}
        self.write([("continuation.published", {"checkpoint": hostile}, None)])
        self.write([("continuation.resumed", {"outcome": {"checkpoint": hostile}}, None)], where=sibling)
        result = self.run_renderer(sibling)
        self.assertEqual(result.returncode, 0, result.stderr)
        page = self.page()
        self.assertIn('href="./../resume%3Fquery%23fragment%25%22%3Ctag%3E/report.html#checkpoint-', page)
        self.assertNotIn('href="javascript:', page)
        self.assertNotIn('href="./../outside', page)
        self.assert_escaped(page, "CHECKPOINT")
        self.assertIn("resume?query#fragment%&#34;&lt;tag&gt;", page)

    def test_hosted_checkpoint_relations_do_not_expose_other_sessions(self) -> None:
        _, sibling = self.checkpoint_pair()
        result = self.run_renderer(sibling)
        self.assertEqual(result.returncode, 0, result.stderr)
        with self.serving("--host") as url:
            with urllib.request.urlopen(url, timeout=10) as response:
                page = response.read().decode()
            self.assertIn("Resume recorded in resuming", page)
            self.assertIn("--host serves only this session", page)
            self.assertNotIn('href="./', page)
            with self.assertRaises(urllib.error.HTTPError) as failure:
                urllib.request.urlopen(url + "resuming/report.html", timeout=10)
            self.assertEqual(failure.exception.code, 404)
            failure.exception.close()

    def test_logs_without_continuation_have_no_section(self) -> None:
        page = self.page(ordinary())
        self.assertNotIn('id="continuation"', page)
        self.assertNotIn('href="#continuation"', page)

    def test_publication_event_shows_identity_and_acknowledgement_safely(self) -> None:
        page = self.page(every_event())
        self.assertIn("continuation.published", page)
        self.assertIn("checkpoint-digest-hostile-&lt;tag&gt;", page)
        self.assertIn("acknowledged", page)
        self.assertNotIn("checkpoint-digest-hostile-<tag>", page)

    def test_resumed_event_shows_hostile_notice_and_outcome_lists_safely(self) -> None:
        page = self.page(every_event())
        self.assertIn("continuation.resumed", page)
        for field in ("restored", "omitted", "kept", "lost", "changed", "alias_fallback", "notice"):
            with self.subTest(field=field):
                marker = f"RESUME_{field.upper()}"
                self.assert_escaped(page, marker)
                self.assertNotIn(payload(marker), page)

    def test_disposition_event_escapes_each_field(self) -> None:
        page = self.page(every_event())
        self.assertIn("continuation.disposition", page)
        for field in ("KIND", "ID", "VALUE"):
            with self.subTest(field=field):
                marker = f"DISPOSITION_{field}"
                self.assert_escaped(page, marker)
                self.assertNotIn(payload(marker), page)

    def test_the_sweep_covers_every_event_there_is(self) -> None:
        swept = {kind for kind, _, _ in every_event()}
        written = set(re.findall(r'Payload::\w+[^=\n]*=> "([a-z.]+)"', CATALOG_RS.read_text()))
        documented = {
            name
            for line in EVENTS_MD.read_text().splitlines()
            if (bullet := re.match(r"- ((?:`[a-z.]+`(?:, )?)+) --", line))
            for name in re.findall(r"`([a-z.]+)`", bullet.group(1))
        }
        self.assertEqual(written, swept, "the catalog has events the sweep does not plant")
        self.assertEqual(documented, swept, "events.md documents events the sweep does not plant")

    def test_the_page_allows_no_script(self) -> None:
        csp = r'<meta http-equiv="Content-Security-Policy"\s+content="default-src \'none\';'
        self.assertRegex(self.page(ordinary()), csp)

    # -- what the record is missing ----------------------------------------------------------

    def test_a_session_without_a_network_log_renders_without_it(self) -> None:
        html = self.page(ordinary())
        self.assertNotIn('id="network"', html)

    def test_a_network_log_is_shown(self) -> None:
        html = self.page(ordinary(), network=[connection(**{"id.resp_p": 80})])
        self.assertIn('id="network"', html)
        self.assertIn("example.com (asserted)", html)
        self.assertIn("93.184.215.14:80", html)

    def test_a_cut_off_final_line_is_skipped_and_said(self) -> None:
        events = ordinary()
        html = self.page(events, tail=b'{"specversion": "1.0", "id": "99", "da')
        self.assertIn(f"events.jsonl line {len(events) + 1} skipped: cut off", html)
        self.assertIn("Done.", html)

    def test_a_final_line_cut_inside_a_character_is_skipped(self) -> None:
        cut = '{"data": {"body": "café'.encode()[:-1]
        html = self.page(ordinary(), tail=cut)
        self.assertIn(f"events.jsonl line {len(ordinary()) + 1} skipped: cut off", html)

    def test_an_empty_log_renders(self) -> None:
        page = self.page([])
        self.assertIn("nothing was recorded", page)
        self.assertIn("does not show whether an agent started", page)
        self.assertNotIn("the agent never started", page)

    def test_an_unreadable_session_record_renders(self) -> None:
        html = self.page(ordinary(), session="{not json")
        self.assertIn("session.json could not be read", html)

    def test_no_session_record_renders(self) -> None:
        self.assertIn("There is no session.json.", self.page(ordinary(), session=False))

    def test_a_call_names_what_its_provider_was_not_sent(self) -> None:
        left_out = {
            "left_out": [
                {"turn": 0, "message": 1, "part": 0, "reason": "other-provider"},
                {"turn": 0, "message": 1, "part": 1},
            ]
        }
        events = [
            (kind, data | left_out) if kind == "model.call" else (kind, data)
            for kind, data in ordinary()
        ]
        html = self.page(events)
        self.assertIn(
            "left out of turn 0: part 0 of message 1, what a model of another provider style wrote",
            html,
        )
        # A log written before calls said why names none.
        self.assertIn(
            "left out of turn 0: part 1 of message 1, which this model&#39;s provider cannot take",
            html,
        )

    def test_an_attached_conversation_says_where_it_came_from_and_what_is_never_sent(self) -> None:
        html = self.page(
            ordinary()
            + [
                (
                    "history.imported",
                    {
                        "version": 1,
                        "from": {"session": "s0", "agent": "c1"},
                        "turns": 3,
                        "promoted": [1],
                        "omitted": [{"reason": "other-session", "count": 2}],
                    },
                ),
                ("history.exported", {"turns": 5, "sequence": 40}),
            ]
        )
        self.assertIn("conversation attached: 3 turns of c1 in session s0", html)
        self.assertIn("2 reasoning an earlier session encrypted", html)
        self.assertIn("conversation exported: 5 turns, after event 40", html)

    def test_a_turn_a_log_holds_in_rigs_form_still_renders(self) -> None:
        """A log written before OutRig had a form of its own holds each turn as rig's JSON."""
        rig = {
            "turn": 0,
            "round": 1,
            "incomplete": False,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "[outrig] 1 message"}]},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "reasoning", "text": "thinking it over"},
                        {"type": "text", "text": "Running it."},
                        {
                            "type": "toolcall",
                            "id": {"provider": "toolu_1"},
                            "function": {"name": "other", "arguments": {"x": "a"}},
                        },
                    ],
                    "origin": {"api": "anthropic.messages", "provider": "anthropic", "model": "m"},
                    "stop": "tool_use",
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "toolresult",
                            "call": {"provider": "toolu_1"},
                            "name": "other",
                            "content": [{"type": "text", "text": "the result"}],
                        }
                    ],
                },
            ],
        }
        events = [
            (kind, rig if kind == "turn.committed" and data.get("turn") == 0 else data)
            for kind, data in ordinary()
        ]
        html = self.page(events)
        self.assertIn("thinking it over", html)
        self.assertIn("Running it.", html)
        self.assertIn("call to other", html)

    def test_a_refusal_of_what_a_call_carried_names_what_was_sent_in_its_place(self) -> None:
        refused = {"refused": [{"turn": 0, "notice": "[outrig: not sent -- refused]"}]}
        events = [
            (kind, data | refused) if kind == "model.call" else (kind, data)
            for kind, data in ordinary()
        ] + [
            (
                "model.withheld",
                {"model": "sonnet", "call_id": 1, "turn": 0, "finish_reason": "content_filter"},
            )
        ]
        html = self.page(events)
        self.assertIn(
            "turn 0&#39;s results, which a provider refused, sent as: "
            "[outrig: not sent -- refused]",
            html,
        )
        self.assertIn(
            "sonnet refused call 1 for what it carried (finish reason content_filter); sent again "
            "with a note in place of turn 0&#39;s results",
            html,
        )
        self.assertNotIn("which a provider refused", self.page(ordinary()))

    def test_a_call_names_what_it_withheld_so_the_roles_alternate(self) -> None:
        withheld = {"withheld": [{"turn": 3, "why": "recent"}, {"turn": 5, "why": "promoted"}]}
        events = [
            (kind, data | withheld) if kind == "model.call" else (kind, data)
            for kind, data in ordinary()
        ]
        self.assertIn("withheld so the roles alternate: 3 (recent), 5 (promoted)", self.page(events))
        self.assertNotIn("withheld so the roles alternate", self.page(ordinary()))
        self.assertIn("role alternation: relaxed", self.page(ordinary()))

    def test_a_call_that_cut_the_view_says_to_how_much(self) -> None:
        events = [
            (kind, data | {"cut": 48000}) if kind == "model.call" else (kind, data)
            for kind, data in ordinary()
        ]
        self.assertIn("cut to 48,000 tokens, which later calls grow from", self.page(events))
        self.assertNotIn("cut to", self.page(ordinary()))

    def test_a_call_names_the_scale_its_estimate_was_held_to_only_above_the_rule(self) -> None:
        def scaled(scale: float) -> str:
            budget = model_call(0, 1)["budget"] | {"estimate_scale": scale}
            return self.page(
                [
                    (kind, data | {"budget": budget}) if kind == "model.call" else (kind, data)
                    for kind, data in ordinary()
                ]
            )

        self.assertIn("estimate scale: 1.126x", scaled(1.126))
        self.assertNotIn("estimate scale", scaled(1.0))

    def test_an_attempt_says_it_failed_and_why_the_provider_stopped(self) -> None:
        attempt = {
            "call_id": 1,
            "attempt_id": 2,
            "model": "m",
            "identifier": "i",
            "max_tokens": 1,
            "error": "unusable response (finish reason content_filter: empty)",
            "usage": None,
            "finish_reason": "content_filter",
        }
        html = self.page(ordinary() + [("model.attempt", attempt)])
        self.assertIn(
            "failed: request 2 of call 1: m (i), max tokens 1 -- finish reason content_filter",
            html,
        )
        self.assertIn(
            '<div class="label">error</div><pre>unusable response (finish reason content_filter',
            html,
        )

    def test_a_child_round_retry_says_why_it_waits_and_what_happens_next(self) -> None:
        for after_work, action in (
            (False, "reopen with the same opening"),
            (True, "decide from outstanding work"),
        ):
            with self.subTest(after_work=after_work):
                retry = {
                    "round": 1,
                    "delay": 2.0,
                    "error": "HTTP 503 Service Unavailable",
                    "attempt_id": 7,
                    "after_work": after_work,
                }
                html = self.page(ordinary() + [("agent.round.retry", retry, "agent/c1")])
                self.assertIn(f"round 1 failed; wait 2.00 s, then {action} (failed request 7)", html)
                self.assertIn("HTTP 503 Service Unavailable", html)

    def test_a_field_its_handler_does_not_read_is_still_shown(self) -> None:
        retry = {"model": "m", "attempt": 1, "delay": 1.0, "error": "e", "novel": "it says"}
        html = self.page(ordinary() + [("model.retry", retry)])
        self.assertIn("<summary>novel</summary><pre>it says</pre>", html)

    def test_an_unknown_type_is_shown_as_it_is(self) -> None:
        html = self.page(ordinary() + [("something.new", {"what": "it says"})])
        self.assertIn("org.outrig.something.new", html)
        self.assertIn("it says", html)

    def test_an_unknown_type_has_bounded_json_detail(self) -> None:
        # Scalars, objects and arrays all survive; UTF-8 truncation counts bytes, not chars.
        for data in ["x" * (1024 * 1024), {"what": "é" * 6000}, ["🙂" * 6000], "\ud800" * 10000]:
            with self.subTest(type=type(data).__name__):
                page = self.page(ordinary() + [(payload("UNKNOWN"), data)])
                self.assert_escaped(page, "UNKNOWN")
                self.assertIn("this renderer does not interpret this event type", page)
                raw = json.dumps(data, ensure_ascii=False, indent=2).encode(
                    "utf-8", errors="backslashreplace"
                )
                shown = raw[:4096].decode("utf-8", errors="ignore")
                omitted = len(raw) - len(shown.encode("utf-8"))
                self.assertIn(f"{omitted} bytes omitted", page)
                blocks = [html.unescape(block) for block in re.findall(r"<pre>(.*?)</pre>", page, re.S)]
                self.assertIn(shown, blocks)
                self.assertLessEqual(len(shown.encode("utf-8")), 4096)
                self.assertLess(len(page.encode("utf-8")), 50000)

    def test_producer_facts_and_schema_compatibility(self) -> None:
        for schema in [1, 99]:
            page = self.page([
                ("session.producer", {"name": "outrig", "version": "0.3.0", "schema": schema}, None),
                *ordinary(),
            ])
            for key, value in [("producer", "outrig"), ("producer version", "0.3.0"),
                               ("event schema", str(schema))]:
                self.assertIn(f"<th>{key}</th><td>{value}</td>", page)
            self.assertEqual("newer than this renderer" in page, schema == 99)
            self.assertNotIn("No producer record", page)
            self.assertIn("Round 1", page)
            self.assertIn("Done.", page)

    def test_a_log_without_a_producer_still_renders(self) -> None:
        page = self.page(ordinary())
        self.assertIn("No producer record", page)
        self.assertIn("Done.", page)

    def test_timeline_rows_name_their_records(self) -> None:
        page = self.page(ordinary())
        timeline = page[page.index('<h2 id="timeline"'):page.index('<h2 id="executions"')]
        rows = re.findall(r'<div class="row"[^>]*>(.*?)(?=<div class="row"|$)', timeline, re.S)
        self.assertTrue(rows)
        for row in rows:
            self.assertRegex(row, r'<span class="label">record [0-9]+</span>')
        for record_id in range(1, len(ordinary()) + 1):
            self.assertIn(f"record {record_id}</span>", timeline)

    def test_grouped_unattributed_output_names_only_its_contributing_records(self) -> None:
        page = self.page([
            ("output.unattributed", {"text": "first line"}, None),
            ("output.unattributed", {"text": "second line"}, None),
            ("exec.submitted", {"execid": 1, "source": "print(1)"}, "agent/c1"),
            ("output.unattributed", {"text": "third line"}, None),
        ])
        timeline = page[page.index('<h2 id="timeline"'):page.index('<h2 id="executions"')]
        self.assertEqual(timeline.count('<span class="kind">output.unattributed</span>'), 1)
        self.assertIn('<span class="label">records 1, 2, 4</span>', timeline)
        self.assertIn('<span class="label">record 3</span>', timeline)
        self.assertIn("3 lines no execution can be billed for", timeline)
        self.assertIn("<pre>first line\nsecond line\nthird line</pre>", timeline)
        self.assertNotIn("records 1, 2, 3", timeline)

    def test_a_record_that_stops_short_says_so(self) -> None:
        html = self.page(ordinary()[:5])
        self.assertIn("Round 1 -- unfinished: the record ends inside it", html)
        self.assertIn("does not end with the shutdown report", html)

    def test_only_an_exit_the_shutdown_did_not_ask_for_is_a_health_note(self) -> None:
        def closed(expected: bool) -> list[tuple[str, dict]]:
            events = ordinary()
            at = next(i for i, (kind, _) in enumerate(events) if kind == "agent.stopped")
            exited = ("interpreter.exited", {"cause": "end of output", "expected": expected})
            return events[:at] + [("session.state", {"state": "closing"}), exited] + events[at:]

        note = "The interpreter exited while the session ran"
        self.assertNotIn(note, self.page(closed(True)))
        self.assertIn(note, self.page(closed(False)))

    def test_a_childs_start_and_instructions_are_its_own(self) -> None:
        started = {"model": "haiku", "python": "3.13.15", "container": "outrig-x"}
        instructions = {"model": "haiku", "preamble": "CHILD", "tools": [], "max_tokens": 99}
        events, c = ordinary(), "agent/c1"
        child = [("agent.started", started, c), ("model.instructions", instructions, c)]
        html = self.page(events[:2] + child + events[2:])
        self.assertIn("<th>model</th><td>sonnet</td>", html)
        self.assertIn("<th>max tokens</th><td>4096</td>", html)
        self.assertIn('<h4 id="instructions-1">agent/c1, max tokens 99</h4>', html)
        self.assertIn('<a href="#instructions-1">0 tool(s)</a>', html)
        self.assertIn("CHILD", html)
        self.assertNotIn("logs were joined", html)
        self.assertIn("2 starts of one agent: logs were joined", self.page(events[:1] + events))

    def test_a_child_is_labeled_by_the_name_its_launch_gave_it(self) -> None:
        spawned = {"name": "city_fact", "parent": "agent/primary", "kind": "work", "model": "haiku"}
        started = {"model": "haiku", "python": "3.13.15", "container": "outrig-x"}
        events, c = ordinary(), "agent/c1"
        child = [("agent.spawned", spawned, c), ("agent.started", started, c)]
        html = self.page(events[:2] + child + events[2:])
        self.assertIn("launched by agent/primary as city_fact, a work child on haiku", html)
        self.assertIn("city_fact (c1) on haiku", html)
        # With the launch missing, the id stands alone.
        self.assertIn("agent/c1 on haiku", self.page(events[:2] + child[1:] + events[2:]))

    def test_a_childs_round_does_not_interrupt_its_parents(self) -> None:
        """Since a child's round can run while its parent's is open, each is tracked by its own
        subject: the parent's is not closed as unfinished by the child's starting, and each gets
        its own section."""
        c = "agent/c1"
        child_usage = {"input_tokens": 5, "output_tokens": 5, "total_tokens": 10}
        child = [
            (
                "agent.spawned",
                {"name": "city_fact", "parent": "agent/primary", "kind": "work", "model": "haiku"},
                c,
            ),
            (
                "agent.started",
                {"model": "haiku", "python": "3.13.15", "container": "outrig-x"},
                c,
            ),
            ("round.started", {"round": 1}, c),
            (
                "model.round.completed",
                {"round": 1, "stopped": None, "usage": child_usage, "calls": [], "input_tokens_max": 5},
                c,
            ),
        ]
        events = ordinary()
        html = self.page(events[:11] + child + events[11:])
        self.assertNotIn("unfinished", html)
        self.assertIn("Done.", html)
        self.assertEqual(html.count("Round 1 -- completed"), 2)
        self.assertIn('<h3 id="agent-0">primary</h3>', html)
        self.assertIn('<h3 id="agent-1">city_fact (c1)</h3>', html)
        self.assertIn("launched city_fact (c1)", html)

    def test_a_requests_outcome_and_value_are_shown(self) -> None:
        c = "agent/c1"
        usage = {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
        child = [
            (
                "agent.spawned",
                {"name": "city_fact", "parent": "agent/primary", "kind": "request", "model": "haiku"},
                c,
            ),
            ("agent.started", {"model": "haiku", "python": "3.13.15", "container": "outrig-x"}, c),
            (
                "agent.call.started",
                {
                    "request": 7,
                    "parent": "agent/primary",
                    "module": "review",
                    "qualname": "analyze",
                    "digest": "abcd1234",
                    "invocation": None,
                },
                c,
            ),
            (
                "agent.request.sent",
                {"request": 7, "channel": None, "sender": "agent/primary", "body": '{"n": 5}',
                 "attempts_max": 3},
                c,
            ),
            ("round.started", {"round": 1}, c),
            ("agent.request.received", {"request": 7, "round": 1}, c),
            ("agent.request.replied", {"request": 7, "attempt": 1, "value": '{"n": 5}'}, c),
            (
                "agent.request.ended",
                {"request": 7, "outcome": "accepted", "attempts": 1, "rounds": [1], "cause": None},
                c,
            ),
            (
                "model.round.completed",
                {"round": 1, "stopped": None, "usage": usage, "calls": [], "input_tokens_max": 1},
                c,
            ),
            (
                "agent.call.ended",
                {"request": 7, "outcome": "accepted", "usage": usage, "invocation": None,
                 "value": '{"n": 5}'},
                c,
            ),
        ]
        events = ordinary()
        html = self.page(events[:4] + child + events[4:])
        requests = html[html.index('id="requests"') :]
        self.assertIn("accepted", requests)
        self.assertIn("agent/primary", requests)
        self.assertIn("city_fact (c1)", requests)
        self.assertIn("review.analyze", requests)
        self.assertIn("abcd1234", requests)
        self.assertIn("&#34;n&#34;: 5", requests)

    def test_a_descendants_usage_reported_before_its_round_closes_still_counts(self) -> None:
        """`descendant()` in `ledger.rs` emits `model.round.usage` once the round it names is
        not the one currently open -- which, under its own lock, is true the instant `close_round`
        runs, strictly before the completing event is published outside it. A concurrent
        descendant can win that race, so the usage event can reach the log first."""
        events = ordinary()
        late = (
            "model.round.usage",
            {"round": 1, "attempts": [9], "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}},
        )
        at = next(i for i, (kind, _) in enumerate(events) if kind == "model.round.completed")
        kind, data = events[at]
        data = dict(data)
        data["total"] = {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110}
        data["descendants"] = [7]
        events[at] = (kind, data)
        html = self.page(events[:at] + [late] + events[at:])
        tokens_section = html[html.index('id="tokens"') : html.index('id="timeline"')]
        self.assertIn("103 in, 12 out", tokens_section)
        self.assertIn("2 request(s)", tokens_section)

    def test_the_token_table_names_each_rounds_agent_and_its_total(self) -> None:
        c = "agent/c1"
        child_usage = {"input_tokens": 5, "output_tokens": 5, "total_tokens": 10}
        child = [
            (
                "agent.spawned",
                {"name": "city_fact", "parent": "agent/primary", "kind": "work", "model": "haiku"},
                c,
            ),
            ("agent.started", {"model": "haiku", "python": "3.13.15", "container": "outrig-x"}, c),
            ("round.started", {"round": 1}, c),
            (
                "model.round.completed",
                {"round": 1, "stopped": None, "usage": child_usage, "calls": [], "input_tokens_max": 5},
                c,
            ),
        ]
        events = ordinary()
        primary_total = {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110}
        kind, completed = events[11]
        completed = dict(completed)
        completed["total"] = primary_total
        completed["descendants"] = [9]
        events[11] = (kind, completed)
        html = self.page(events[:11] + child + events[11:])
        tokens_section = html[html.index('id="tokens"') : html.index('id="timeline"')]
        self.assertIn("primary", tokens_section)
        self.assertIn("city_fact (c1)", tokens_section)
        self.assertIn("100 in, 10 out", tokens_section)
        self.assertIn("1 request(s)", tokens_section)

    def test_missing_ids_are_reported(self) -> None:
        self.write(ordinary())
        log = self.dir / EVENTS
        lines = log.read_text().splitlines(keepends=True)
        log.write_text("".join(lines[:3] + lines[5:]))
        html = self.page()
        self.assertIn("2 id(s) missing (4-5)", html)

    # -- what a damaged or crafted record does not get to do ----------------------------------

    def test_a_rejected_call_does_not_claim_its_siblings_execution(self) -> None:
        for issued in (False, True):
            for explicit_success in (False, True):
                with self.subTest(issued=issued, explicit_success=explicit_success):
                    events = ordinary()
                    turn = next(data for kind, data in events if kind == "turn.committed")
                    assistant, results = turn["messages"][1:]
                    valid = assistant["parts"][-1]
                    rejected_id, valid_id = ("0", "1") if issued else ("toolu_0", "toolu_1")
                    valid["id"], valid["issued"] = valid_id, issued
                    results["parts"][0]["call"] = valid_id
                    results["parts"][0]["issued"] = issued
                    if explicit_success:
                        results["parts"][0]["error"] = False
                    rejected = {
                        "type": "tool_call",
                        "id": rejected_id,
                        "issued": issued,
                        "name": "submit_python",
                        "arguments": {**valid["arguments"], "extra": True},
                    }
                    assistant["parts"][-1:] = [
                        rejected,
                        {"type": "text", "text": "Valid call follows."},
                        valid,
                    ]
                    # The error follows the successful result: pair by id, not by position.
                    results["parts"].append(
                        {
                            "type": "tool_result",
                            "call": rejected_id,
                            "issued": issued,
                            "name": "submit_python",
                            "content": [{"type": "text", "text": payload("REJECTION")}],
                            "error": True,
                        }
                    )
                    html = self.page(events)
                    rejected_html, valid_html = html.split("Valid call follows.", 1)
                    self.assertIn("submit_python, rejected before submission", rejected_html)
                    self.assertIn(escaped("REJECTION"), rejected_html)
                    self.assertNotIn("submitted as exec 4", rejected_html)
                    self.assertIn('submitted as exec 4 (matched by source text, not by id) -- <a href="#exec-4">', valid_html)
                    self.assertNotIn("no submission of this source recorded", html)
                    self.assert_no_markup(html)

    def test_results_without_error_flags_keep_source_matching(self) -> None:
        events = ordinary()
        turn = next(data for kind, data in events if kind == "turn.committed")
        assistant, results = turn["messages"][1:]
        valid = assistant["parts"][-1]
        assistant["parts"][-1:] = [
            {**valid, "id": "toolu_0"},
            {"type": "text", "text": "Second call follows."},
            valid,
        ]
        results["parts"].insert(
            0,
            {**results["parts"][0], "call": "toolu_0"},
        )
        html = self.page(events)
        first, second = html.split("Second call follows.", 1)
        self.assertIn('submitted as exec 4 (matched by source text, not by id) -- <a href="#exec-4">', first)
        self.assertIn("submit_python, with no submission of this source recorded", second)

    def test_a_call_with_no_recorded_submission_is_not_said_not_to_have_run(self) -> None:
        html = self.page([e for e in ordinary() if e[0] != "exec.submitted"])
        self.assertIn("submit_python, with no submission of this source recorded", html)
        self.assertNotIn("not run", html)

    def test_a_round_whose_start_was_lost_keeps_its_calls(self) -> None:
        html = self.page([e for e in ordinary() if e[0] != "round.started"])
        self.assertIn("Round 1 (its start was not recorded) -- completed", html)
        tokens = html[html.index('id="tokens"') : html.index('id="timeline"')]
        cells = re.findall(r'<td class="n">([^<]*)</td>', tokens)
        # Its two calls, one of which reported usage, and what they were held to.
        self.assertEqual([cells[0], *cells[8:10]], ["2 (1 reported)", "1,700", "128,000 (assumed)"])

    def test_the_window_says_where_it_came_from(self) -> None:
        for source, window in (
            ("configured", "1,000,000"),
            ("provider", "1,000,000 (reported by provider)"),
            ("assumed", "1,000,000 (assumed)"),
        ):
            budget = model_call(0, 1)["budget"] | {"window": 1000000, "window_source": source}
            events = [
                (kind, data | {"budget": budget}) if kind == "model.call" else (kind, data)
                for kind, data in ordinary()
            ]
            html = self.page(events)
            self.assertEqual(token_rows(html)[0][9], window, source)
            self.assertIn(f"window source: {source}", html)

    def test_a_window_source_that_is_not_a_string_is_shown_as_it_is(self) -> None:
        for source in ([], {}, [1], {"a": 1}, 7, True, None):
            budget = model_call(0, 1)["budget"] | {"window": 1000000, "window_source": source}
            events = [
                (kind, data | {"budget": budget}) if kind == "model.call" else (kind, data)
                for kind, data in ordinary()
            ]
            html = self.page(events)
            self.assertEqual(token_rows(html)[0][9], "1,000,000", repr(source))

    def test_lost_executions_are_not_said_never_to_have_been_submitted(self) -> None:
        events = [e for e in ordinary() if not e[0].startswith("exec.")]
        html = self.page(events)
        self.assertIn("No executions were recorded.", html)
        self.assertNotIn("Nothing was submitted", html)

    def test_a_lost_boundary_between_rounds_splits_their_calls(self) -> None:
        start, rest = ordinary()[:5], ordinary()[5:]
        # Round 1's end and round 2's start are lost; round 2's call and its end survive.
        usage = {"input_tokens": 70, "output_tokens": 1, "total_tokens": 71}
        events = [
            *start,
            ("model.call", model_call(1, 2, estimate=2500)),
            ("model.round.completed", {"round": 2, "usage": usage, "calls": [{"usage": usage}]}),
            rest[-1],
        ]
        html = self.page(events)
        self.assertIn("Round 1 -- unfinished: its end was not recorded", html)
        self.assertIn("Round 2 (its start was not recorded) -- completed", html)
        rows = [row[:2] for row in token_rows(html)[:2]]
        # Each round its own call, and round 2's tokens on round 2; round 1's, whose end was
        # lost, are unknown rather than zero.
        self.assertEqual(rows, [["1 (0 reported)", ""], ["1", "70"]])

    def test_a_record_without_gaps_is_not_said_to_have_lost_nothing(self) -> None:
        html = self.page(ordinary())
        self.assertNotIn("Nothing missing", html)
        self.assertIn("unless it came\nafter the last one the log wrote, which leaves none", html)

    def test_numbers_the_record_could_not_have_written_are_shown_as_they_are(self) -> None:
        self.write(ordinary())
        log = self.dir / EVENTS
        log.write_text(
            log.read_text()
            .replace('"duration": 0.25', '"duration": 1e309')
            .replace('"output_tokens": 10', '"output_tokens": NaN')
            .replace('"input_tokens": 100', f'"input_tokens": {10**30}')
        )
        self.assertIn("exec 4: ok in Infinity", self.page())

    def test_an_id_too_long_to_be_a_number_is_reported(self) -> None:
        self.write(ordinary())
        log = self.dir / EVENTS
        log.write_text(log.read_text().replace('"id": "1",', f'"id": "{"1" * 4301}",', 1))
        self.assertIn("ids are not numbers", self.page())

    def test_a_session_record_too_deeply_nested_to_read_is_reported(self) -> None:
        # Python 3.12 and 3.13 refuse this nesting; 3.14 parses it as a list.
        html = self.page(ordinary(), session="[" * 10000 + "]" * 10000)
        self.assertIn("session.json could not be read", html)

    # -- the timeline ------------------------------------------------------------------------

    def test_a_round_number_used_twice_is_two_rounds(self) -> None:
        events = (
            ordinary()[:3]
            + [
                ("round.started", {"round": 1}),
                ("model.call", model_call(0, 1)),
                ("model.round.failed", {"round": 1, "error": "HTTP 500", "calls": []}),
            ]
            + ordinary()[3:]
        )
        html = self.page(events)
        self.assertIn("Round 1 -- failed", html)
        self.assertIn("Round 1, attempt 2 -- completed", html)

    def test_a_round_links_its_executions_and_messages_by_id(self) -> None:
        html = self.page(ordinary())
        round_1 = html[html.index("Round 1 -- completed") : html.index('id="executions"')]
        self.assertIn('<a href="#exec-4">exec 4: ok', round_1)
        self.assertIn('<a href="#msg-2">message 2: taken by agent/primary', round_1)
        self.assertIn('submitted as exec 4 (matched by source text, not by id) -- <a href="#exec-4">', round_1)
        self.assertIn('id="exec-4"', html)
        self.assertIn('id="msg-2"', html)

    def test_a_wait_is_noted_under_its_execution_with_how_it_ended(self) -> None:
        events = ordinary()
        at = next(i for i, e in enumerate(events) if e[0] == "exec.completed")
        on = [
            {"kind": "task", "name": "ci_run", "code": "watch"},
            {"kind": "task", "name": "Task-7", "code": "watch_ci"},
            {"kind": "call", "id": 7, "function": "pkg.review", "child": "c1", "name": "reviewer"},
            {"kind": "future", "type": "Future"},
        ]
        events[at:at] = [
            (
                "exec.wait.started",
                {
                    "execid": 4,
                    "wait": 1,
                    "on": on,
                    "more": 2,
                    "return_when": "FIRST_COMPLETED",
                    "timeout": 30,
                },
            ),
            (
                "exec.wait.ended",
                {
                    "execid": 4,
                    "wait": 1,
                    "how": "returned",
                    "done": on[:1],
                    "channels": [],
                    "error": None,
                    "duration": 12.5,
                },
            ),
        ]
        html = self.page(events)
        self.assertIn(
            "awaiting the first of ci_run, watch_ci and 4 more, for up to 30.00 s",
            html,
            "a task nobody named reads as its coroutine",
        )
        self.assertIn("wait over after 12.50 s: ci_run done", html)
        self.assertIn("call 7 of pkg.review to c1", html)
        self.assertNotIn("Waiting now", html)
        self.assertNotIn("still waiting", html)

    def test_thread_calls_appear_in_wait_summary_and_detail(self) -> None:
        events = ordinary()
        at = next(i for i, e in enumerate(events) if e[0] == "exec.completed")
        from html import unescape

        call = "runlog(['cargo', 'test', '-p', 'outrig-cli'], 'tests')"
        on = [
            {"kind": "task", "name": "Task-7", "code": "to_thread", "call": call},
            {"kind": "task", "name": "nap", "code": "to_thread", "call": "time.sleep(3)"},
        ]
        events[at:at] = [
            ("exec.wait.started", {"execid": 4, "wait": 1, "on": on, "more": 0,
                                   "return_when": "ALL_COMPLETED", "timeout": None}),
            ("exec.wait.ended", {"execid": 4, "wait": 1, "how": "returned", "done": on,
                                 "channels": [], "error": None, "duration": 3}),
        ]
        html = unescape(self.page(events))
        self.assertIn("awaiting " + call[:40] + ", nap", html)
        self.assertIn("task Task-7 running " + call, html)
        self.assertIn("task nap running time.sleep(3)", html)
        self.assertIn("wait over after 3.00 s: " + call[:40] + ", nap done", html)

    def test_a_wait_still_open_at_the_end_is_listed_under_its_agent(self) -> None:
        events = ordinary()
        at = next(i for i, e in enumerate(events) if e[0] == "exec.completed")
        started = (
            "exec.wait.started",
            {
                "execid": 4,
                "wait": 1,
                "on": [{"kind": "task", "name": "ci_run", "code": "watch"}],
                "more": 0,
                "return_when": "ALL_COMPLETED",
                "timeout": None,
            },
        )
        # Ended with its execution: not still waiting.
        events[at:at] = [started]
        html = self.page(events)
        self.assertIn("awaiting ci_run (as the agent&#39;s code reported) (no end recorded before the execution ended)", html)
        self.assertNotIn("Waiting now", html)
        # The record ends inside the execution: still waiting, and listed under its agent.
        events = ordinary()[:at] + [started]
        html = self.page(events)
        self.assertIn("Waiting now", html)
        self.assertIn('<a href="#waiting">Waiting</a>', html)
        self.assertIn(
            "exec 4: awaiting ci_run (as the agent&#39;s code reported) "
            "(still waiting at the end of the record)", html,
        )

    def test_a_wait_open_when_the_interpreter_exited_is_not_still_waiting(self) -> None:
        """A task of a finished execution can start a wait after it; the interpreter's exit,
        expected or not, ends that wait whether or not its end was recorded."""
        events = ordinary()
        at = next(i for i, e in enumerate(events) if e[0] == "exec.completed") + 1
        started = (
            "exec.wait.started",
            {
                "execid": 4,
                "wait": 2,
                "on": [{"kind": "task", "name": "poll", "code": "poll"}],
                "more": 0,
                "return_when": "ALL_COMPLETED",
                "timeout": None,
                "elapsed": 1.0,
            },
        )
        for expected in (True, False):
            exited = ("interpreter.exited", {"cause": "end of output", "expected": expected})
            html = self.page(events[:at] + [started, exited])
            self.assertIn("awaiting poll (as the agent&#39;s code reported) (no end recorded before the interpreter exited)", html)
            self.assertNotIn("Waiting now", html)
            self.assertNotIn("still waiting", html)

    def test_a_late_result_says_where_it_was_submitted(self) -> None:
        events = ordinary()
        completed = next(e for e in events if e[0] == "exec.completed")
        events.remove(completed)
        events[-1:-1] = [
            ("round.started", {"round": 2}),
            completed,
            ("model.round.completed", {"round": 2, "usage": {}, "calls": []}),
        ]
        html = self.page(events)
        self.assertIn("exec 4: ok in 0.25 s, submitted in Round 1", html)
        self.assertIn("submitted in Round 1, ended in Round 2", html)

    def test_tokens_keep_round_totals_apart_from_the_largest_request(self) -> None:
        def call(index: int, tokens_in: int) -> dict:
            return {
                "index": index,
                "usage": {
                    "input_tokens": tokens_in,
                    "output_tokens": 5,
                    "total_tokens": tokens_in + 5,
                },
            }

        # Up to the round's end, which is replaced, and the session's own ending, kept.
        events = ordinary()[:-4] + [
            (
                "model.round.completed",
                {
                    "round": 1,
                    "stopped": None,
                    "usage": {"input_tokens": 1300, "output_tokens": 10, "total_tokens": 1310},
                    "calls": [call(0, 300), call(1, 1000)],
                    "input_tokens_max": 1000,
                },
            ),
            ("round.started", {"round": 2}),
            ("model.call", model_call(2, 2, estimate=2500)),
            ("model.round.failed", {"round": 2, "error": "e", "calls": [call(0, 2000)]}),
        ] + ordinary()[-3:]
        # calls, input, output, cache read, cache write, reasoning, total; then the largest
        # request reported, the largest OutRig estimated, and the window.
        self.assertEqual(
            token_rows(self.page(events)),
            [
                ["2", "1,300", "10", "0", "0", "0", "1,310", "1,000", "1,700", "128,000 (assumed)"],
                # Failed, so summed over the one call it reported.
                ["1", "2,000", "5", "0", "0", "0", "2,005", "2,000", "2,500", "128,000 (assumed)"],
                # The session: totals add up, and the largest request is the largest of any.
                ["3", "3,300", "15", "0", "0", "0", "3,315", "2,000", "2,500", ""],
            ],
        )

    def test_usage_no_call_reported_is_unknown_not_zero(self) -> None:
        def unreported(index: int) -> dict:
            return {"index": index, "call_id": index + 1, "attempt_id": index + 1, "usage": None}

        events = ordinary()[:-4] + [
            (
                "model.round.failed",
                {
                    "round": 1,
                    "error": "e",
                    "calls": [unreported(0), unreported(1)],
                    "usage": None,
                    "input_tokens_max": None,
                    "attempts": [1, 2],
                },
            ),
        ] + ordinary()[-3:]
        self.assertEqual(
            token_rows(self.page(events)),
            [
                ["2 (0 reported)", "", "", "", "", "", "", "", "1,700", "128,000 (assumed)"],
                ["2 (0 reported)", "", "", "", "", "", "", "", "1,700", ""],
            ],
        )

    # -- the page file -----------------------------------------------------------------------

    def test_the_page_is_its_owners_alone(self) -> None:
        self.page(ordinary())
        mode = stat.S_IMODE((self.dir / REPORT).stat().st_mode)
        self.assertEqual(mode, 0o600)

    def test_a_wider_page_already_there_is_replaced(self) -> None:
        out = self.dir / REPORT
        out.write_text("old")
        out.chmod(0o644)
        self.page(ordinary())
        self.assertEqual(stat.S_IMODE(out.stat().st_mode), 0o600)
        self.assertNotEqual(out.read_text(), "old")

    def test_out_names_the_page(self) -> None:
        self.write(ordinary())
        out = self.dir.parent / "elsewhere.html"
        result = self.run_renderer(self.dir, "--out", out)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), str(out))
        self.assertIn("Done.", out.read_text())

    def test_the_page_is_never_written_over_what_it_reads(self) -> None:
        self.write(ordinary())
        log = self.dir / EVENTS
        before = log.read_bytes()
        result = self.run_renderer(self.dir, "--out", log)
        self.assertEqual(result.returncode, 1)
        self.assertIn("refusing to write the page over", result.stderr)
        self.assertEqual(log.read_bytes(), before)

    # -- serving it instead of writing it ----------------------------------------------------

    def test_host_serves_the_page_and_writes_nothing(self) -> None:
        self.write([
            ("session.producer", {"name": "outrig", "version": "0.3.0", "schema": 99}, None),
            *ordinary(),
            ("new.type", {"detail": "x" * 10000}),
        ])
        written = self.run_renderer(self.dir)
        self.assertEqual(written.returncode, 0, written.stderr)
        expected = (self.dir / REPORT).read_text()
        (self.dir / REPORT).unlink()
        with self.serving("--host") as url:
            self.assertTrue(url.startswith("http://127.0.0.1:"), url)
            status, headers, body = fetch(url)
            self.assertEqual(status, 200)
            self.assertEqual(headers["Content-Type"], "text/html; charset=utf-8")
            self.assertIn("Done.", body)
            self.assertEqual(body, expected)
        self.assertFalse((self.dir / REPORT).exists(), "serving left a page behind")

    def test_a_served_page_escapes_what_a_written_one_does(self) -> None:
        self.write(ordinary(source=payload("SERVED")))
        with self.serving("--host") as url:
            body = fetch(url)[2]
        self.assert_escaped(body, "SERVED")

    def test_plans_show_last_recorded_lists_and_changes_per_agent(self) -> None:
        a = {"id": "a", "title": "Build", "state": "active", "items": [
            {"id": "i", "text": payload("ITEM"), "status": "pending",
             "reason": payload("REASON"),
             "expected": [{"description": payload("EXPECTED"), "location": "out"}],
             "reported": [{"location": payload("REPORTED"), "note": payload("NOTE")}]},
        ]}
        first = json.loads(json.dumps(a))
        first["items"][0]["text"] = "initial"
        first["items"][0]["reported"] = []
        final = json.loads(json.dumps(a))
        final["state"] = "archived"
        final["items"][0]["status"] = "blocked"
        child = {"id": "b", "title": "Review", "state": "active", "items": [
            {"id": "c", "text": "child item", "status": "in_progress"}]}
        self.write([
            ("agent.started", {"model": "m"}),
            ("plan.changed", {"list_id": "a", "revision": 1, "plan_revision": 1,
                              "list": first}),
            ("agent.spawned", {"name": "helper", "parent": "agent/primary", "kind": "agent"}, "child/1"),
            ("plan.changed", {"list_id": "b", "revision": 3, "plan_revision": 3,
                              "list": child}, "child/1"),
            ("agent.released", {"released": ["child/1"], "ended": ["child/1"]}),
            ("plan.changed", {"list_id": "a", "revision": 2, "plan_revision": 2,
                              "list": a}),
            ("plan.changed", {"list_id": "a", "revision": 3, "plan_revision": 3,
                              "list": final}),
            ("agent.stopped", {}),
        ])
        result = self.run_renderer(self.dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        page = (self.dir / REPORT).read_text()
        for phrase in ("Plans at the end of the record", "primary -- stopped", "helper (child/1) -- released",
                       "revision 3", "earlier revision not recorded; whole list", "reworded",
                       "pending -&gt; blocked", "list active -&gt; archived", "Reported output",
                       "Expected output", "child item"):
            self.assertIn(phrase, page)
        for marker in ("ITEM", "REASON", "EXPECTED", "REPORTED", "NOTE"):
            self.assert_escaped(page, marker)
        self.assertNotIn("revision 1)</h4>", page)

    def test_a_served_reload_shows_the_latest_plan(self) -> None:
        def events(status: str) -> list:
            return [("plan.changed", {"list_id": "x", "revision": 1 if status == "pending" else 2,
                                      "plan_revision": 1 if status == "pending" else 2,
                                      "list": {"id": "x", "title": "Tasks", "state": "active",
                                               "items": [{"id": "i", "text": "work", "status": status}]}})]
        self.write(events("pending"))
        with self.serving("--host") as url:
            self.assertIn("pending", fetch(url)[2])
            self.write(events("pending") + events("completed"))
            page = fetch(url)[2]
            self.assertIn("pending -&gt; completed", page)
            self.assertIn("<strong>completed</strong>", page)

    def test_a_served_page_carries_the_policy_as_a_header_too(self) -> None:
        self.write(ordinary())
        with self.serving("--host") as url:
            headers, body = fetch(url)[1:]
        meta = re.search(r'http-equiv="Content-Security-Policy"\s+content="([^"]*)"', body)
        self.assertIsNotNone(meta)
        self.assertEqual(headers["Content-Security-Policy"], meta.group(1))
        self.assertEqual(headers["X-Content-Type-Options"], "nosniff")
        self.assertEqual(headers["Cache-Control"], "no-store")

    def test_a_reload_shows_what_the_record_has_grown(self) -> None:
        self.write(ordinary())
        with self.serving("--host") as url:
            self.assertNotIn("LATER", fetch(url)[2])
            with (self.dir / EVENTS).open("a") as log:
                log.write(json.dumps(envelope(99, "interpreter.diagnostic", {"text": "LATER"})))
                log.write("\n")
            self.assertIn("LATER", fetch(url)[2])

    def test_nothing_but_the_page_is_served(self) -> None:
        self.write(ordinary())
        with self.serving("--host") as url:
            self.assertEqual(fetch(url + "logs/events.jsonl")[0], 404)
            self.assertEqual(fetch(url + "../../etc/passwd")[0], 404)
            self.assertEqual(fetch(url, "HEAD")[0], 200)
            self.assertEqual(fetch(url, "HEAD")[2], "")

    def test_a_record_that_goes_away_mid_serve_does_not_end_the_serving(self) -> None:
        self.write(ordinary())
        with self.serving("--host") as url:
            self.assertEqual(fetch(url)[0], 200)
            (self.dir / EVENTS).unlink()
            self.assertEqual(fetch(url)[0], 500)
            self.write(ordinary())
            self.assertEqual(fetch(url)[0], 200)

    def test_a_given_port_is_the_one_bound(self) -> None:
        self.write(ordinary())
        port = free_port()
        with self.serving("--host", f"127.0.0.1:{port}") as url:
            self.assertEqual(url, f"http://127.0.0.1:{port}/")
            self.assertEqual(fetch(url)[0], 200)

    def test_a_port_alone_is_the_loopback(self) -> None:
        self.write(ordinary())
        port = free_port()
        with self.serving("--host", f":{port}") as url:
            self.assertEqual(url, f"http://127.0.0.1:{port}/")
            self.assertEqual(fetch(url)[0], 200)

    def test_every_interface_is_bound_on_request_and_said_to_be_wide(self) -> None:
        self.write(ordinary())
        with self.serving("--host", "0.0.0.0:0") as url:
            port = url.rsplit(":", 1)[1].rstrip("/")
            self.assertEqual(url, f"http://0.0.0.0:{port}/")
            self.assertEqual(fetch(f"http://127.0.0.1:{port}/")[0], 200)
        self.assertIn("reachable from other machines", self.served.stderr)

    def test_the_loopback_is_not_said_to_be_wide(self) -> None:
        self.write(ordinary())
        with self.serving("--host") as url:
            self.assertEqual(fetch(url)[0], 200)
        self.assertNotIn("reachable from other machines", self.served.stderr)

    def test_an_ipv6_address_is_bound_and_its_url_is_bracketed(self) -> None:
        if not has_ipv6_loopback():
            self.skipTest("no IPv6 loopback here")
        self.write(ordinary())
        port = free_port()
        with self.serving("--host", f"[::1]:{port}") as url:
            self.assertEqual(url, f"http://[::1]:{port}/")
            self.assertEqual(fetch(url)[0], 200)

    def test_ctrl_c_stops_the_serving(self) -> None:
        self.write(ordinary())
        with self.serving("--host") as url:
            self.assertEqual(fetch(url)[0], 200)
        self.assertTrue(refused(url), f"something still answers at {url}")

    def test_out_beside_host_writes_the_page_and_serves_it(self) -> None:
        self.write(ordinary())
        out = self.dir.parent / "elsewhere.html"
        with self.serving("--host", "--out", out) as url:
            self.assertEqual(self.printed_first, [str(out)])
            self.assertIn("Done.", out.read_text())
            self.assertIn("Done.", fetch(url)[2])

    def test_a_port_already_taken_is_reported(self) -> None:
        self.write(ordinary())
        with socket.socket() as held:
            held.bind(("127.0.0.1", 0))
            held.listen()
            port = held.getsockname()[1]
            result = self.run_renderer(self.dir, "--host", f"127.0.0.1:{port}")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"binding 127.0.0.1:{port}", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_an_address_this_machine_does_not_have_is_reported(self) -> None:
        self.write(ordinary())
        # 192.0.2.0/24 is the documentation range: no machine routes it, so no machine has it.
        result = self.run_renderer(self.dir, "--host", "192.0.2.1:0")
        self.assertEqual(result.returncode, 1)
        self.assertIn("binding 192.0.2.1:0", result.stderr)

    def test_an_address_that_is_not_one_is_a_usage_error(self) -> None:
        self.write(ordinary())
        for given in (":twenty", "127.0.0.1:99999", "[::1", "[not-v6]:80"):
            with self.subTest(given=given):
                result = self.run_renderer(self.dir, "--host", given)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("--host", result.stderr)

    def test_the_session_after_host_is_not_taken_for_an_address(self) -> None:
        self.write(ordinary())
        result = self.run_renderer("--host", self.dir)
        self.assertEqual(result.returncode, 2)
        self.assertIn("is a path, not an address", result.stderr)
        self.assertIn("the session goes before it", result.stderr)

    def test_a_session_that_did_not_record_is_not_served(self) -> None:
        result = self.run_renderer(self.dir, "--host")
        self.assertEqual(result.returncode, 1)
        self.assertIn("Only `outrig run-new` records one", result.stderr)

    # -- naming a session by its id, as the outrig subcommands take one ----------------------

    def rendered(self, result: subprocess.CompletedProcess[str], session: Path) -> None:
        """`result` rendered `session`, and wrote the page into it."""
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), str(session / REPORT))
        self.assertIn("Done.", (session / REPORT).read_text())

    def test_an_id_is_looked_up_under_the_default_session_root(self) -> None:
        home, env = self.elsewhere()
        session = self.record(home / "data" / "outrig" / "sessions" / "20261006T192731-cc23")
        self.rendered(self.run_renderer("20261006T192731-cc23", env=env, cwd=home), session)

    def test_part_of_an_id_is_enough_when_it_names_one_session(self) -> None:
        home, env = self.elsewhere()
        root = home / "data" / "outrig" / "sessions"
        session = self.record(root / "20261006T192731-cc23")
        self.record(root / "20261006T201500-0b8e")
        self.rendered(self.run_renderer("cc23", env=env, cwd=home), session)

    def test_part_of_an_id_that_names_two_sessions_lists_them(self) -> None:
        home, env = self.elsewhere()
        root = home / "data" / "outrig" / "sessions"
        self.record(root / "20261006T192731-cc23")
        self.record(root / "20261006T201500-0b8e")
        result = self.run_renderer("20261006", env=env, cwd=home)
        self.assertEqual(result.returncode, 1)
        self.assertIn('ambiguous session "20261006"; candidates:', result.stderr)
        self.assertIn("20261006T192731-cc23", result.stderr)
        self.assertIn("20261006T201500-0b8e", result.stderr)

    def test_an_id_no_session_has_is_not_blamed_on_the_config(self) -> None:
        home, env = self.elsewhere()
        root = home / "data" / "outrig" / "sessions"
        self.record(root / "20261006T192731-cc23")
        result = self.run_renderer("ffff", env=env, cwd=home)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f'no session matching "ffff" under {root}', result.stderr)
        self.assertNotIn("[events]", result.stderr)

    def test_no_session_root_yet_says_so(self) -> None:
        home, env = self.elsewhere()
        result = self.run_renderer("cc23", env=env, cwd=home)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"no session root at {home / 'data' / 'outrig' / 'sessions'}", result.stderr)

    def test_a_session_kept_elsewhere_is_found_through_its_link(self) -> None:
        home, env = self.elsewhere()
        kept = self.record(home / "debug-run")
        root = home / "data" / "outrig" / "sessions"
        root.mkdir(parents=True)
        (root / "20261006T192731-cc23").symlink_to(kept)
        self.rendered(self.run_renderer("cc23", env=env, cwd=home), root / "20261006T192731-cc23")
        self.assertTrue((kept / REPORT).is_file())

    def test_the_session_root_flag_wins(self) -> None:
        home, env = self.elsewhere()
        config = home / "config" / "outrig" / "config.toml"
        config.parent.mkdir(parents=True)
        config.write_text('session-root = "/nowhere"\n')
        session = self.record(home / "kept" / "20261006T192731-cc23")
        result = self.run_renderer("cc23", "--session-root", home / "kept", env=env, cwd=home)
        self.rendered(result, session)

    def test_the_global_config_names_the_session_root(self) -> None:
        home, env = self.elsewhere()
        session = self.record(home / "kept" / "20261006T192731-cc23")
        config = home / "config" / "outrig" / "config.toml"
        config.parent.mkdir(parents=True)
        config.write_text(f'session-root = "{home / "kept"}"\n')
        self.rendered(self.run_renderer("cc23", env=env, cwd=home), session)

    def test_without_xdg_the_global_config_is_under_home(self) -> None:
        home, env = self.elsewhere()
        env["XDG_CONFIG_HOME"] = None
        session = self.record(home / "kept" / "20261006T192731-cc23")
        (home / ".outrig").mkdir()
        (home / ".outrig" / "config.toml").write_text(f'session-root = "{home / "kept"}"\n')
        self.rendered(self.run_renderer("cc23", env=env, cwd=home), session)

    def test_the_repo_config_found_above_the_working_directory_wins(self) -> None:
        home, env = self.elsewhere()
        session = self.record(home / "kept" / "20261006T192731-cc23")
        config = home / "config" / "outrig" / "config.toml"
        config.parent.mkdir(parents=True)
        config.write_text('session-root = "/nowhere"\n')
        repo = home / "repo"
        (repo / ".agents" / "outrig").mkdir(parents=True)
        (repo / ".agents" / "outrig" / "config.toml").write_text(
            f'session-root = "{home / "kept"}"\n'
        )
        (repo / "deep" / "er").mkdir(parents=True)
        self.rendered(self.run_renderer("cc23", env=env, cwd=repo / "deep" / "er"), session)

    def test_a_config_that_does_not_parse_is_named(self) -> None:
        home, env = self.elsewhere()
        config = home / "config" / "outrig" / "config.toml"
        config.parent.mkdir(parents=True)
        config.write_text("session-root =\n")
        result = self.run_renderer("cc23", env=env, cwd=home)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"reading {config}", result.stderr)

    def test_a_directory_given_by_path_needs_no_lookup(self) -> None:
        home, env = self.elsewhere()
        config = home / "config" / "outrig" / "config.toml"
        config.parent.mkdir(parents=True)
        config.write_text("session-root =\n")
        self.write(ordinary())
        self.rendered(self.run_renderer(self.dir, env=env, cwd=home), self.dir)

    # -- being pointed at the wrong thing ----------------------------------------------------

    def test_a_session_that_did_not_record_says_how_to(self) -> None:
        result = self.run_renderer(self.dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Only `outrig run-new` records one", result.stderr)
        self.assertIn('[events] mode = "record"', result.stderr)

    def test_a_path_that_is_not_a_directory_is_not_blamed_on_the_config(self) -> None:
        result = self.run_renderer(self.dir / "nope")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{self.dir / 'nope'} is not a directory", result.stderr)
        self.assertNotIn("[events]", result.stderr)

    def test_the_logs_directory_points_at_its_parent(self) -> None:
        self.write(ordinary())
        result = self.run_renderer(self.dir / "logs")
        self.assertEqual(result.returncode, 1)
        self.assertIn("pass the session directory above it", result.stderr)

    def test_the_log_itself_points_at_its_session(self) -> None:
        self.write(ordinary())
        result = self.run_renderer(self.dir / EVENTS)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"pass the session directory, {self.dir}, not the log itself", result.stderr)


if __name__ == "__main__":
    unittest.main()
