#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = ["jinja2>=3.1"]
# ///
"""Render an OutRig session to one self-contained HTML page.

    uv run --script scripts/render-session.py <session> [--session-root PATH] [--out PATH]
                                              [--host [ADDRESS]]

`<session>` is a session directory, or a session id -- or enough of one to name a single session,
as `outrig logs` takes it -- looked up under the session root, found the way `outrig` finds it:
`--session-root`, else `session-root` in the repo's `.agents/outrig/config.toml` or in the global
config, else `$XDG_DATA_HOME/outrig/sessions`. Reads `session.json`, `logs/events.jsonl` -- whose
schema is `doc/reference/events.md` -- and `logs/network.jsonl` when there is one.
`doc/usage/sessions.md` says what the page shows. It goes to `<session>/report.html` unless
`--out` says otherwise, readable by its owner only, since it holds what `events.jsonl` holds; its
path is printed.

Everything the page shows was written by a model, by code a model wrote, by a user, or by a
container -- source, tracebacks, captured output, message bodies, the host a connection claimed
-- so all of it is hostile-shaped text going into HTML. It reaches the page only through Jinja
with autoescaping enabled, which is not Jinja's default, and only into text and quoted
attributes: never through `|safe` or `Markup`, never into a `<style>`. In-page links use
validated ids or encoded identities. Cross-report URLs use only discovered filesystem paths,
percent-encoded and relative to the output file; event text never supplies a path or URL. A
Content-Security-Policy that allows no script is a second line, not the first.

`--host` serves the page over HTTP instead of writing it, until Ctrl-C, and prints the URL it
bound. Bare, it binds `127.0.0.1:0`: the loopback, on a port the kernel picks. `--host :9090`
takes that port, `--host 0.0.0.0:0` binds every interface, and `--host '[::1]:9090'` is the same
in IPv6. Each request renders the session again, so reloading follows a session still being
written. The page holds what `events.jsonl` holds, which is why the default is the loopback and
why binding anything wider says so. `--out` alongside `--host` writes the page as well.

A record still being written, or one whose session died, can end in a partial line. A line that
does not parse is skipped and listed on the page rather than ending the render.

Exit status: 0 when the page was written, or when serving ended on Ctrl-C; 1 when the session
could not be read, the page could not be written, or the address could not be bound; 2 on a
usage error.

Unlike the repo's CI scripts this is not standard-library only. It is run by a person, `uv`
provisions what the block above declares, and that block is kept short enough to read first.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import ipaddress
import json
import math
import os
import re
import socket
import socketserver
import sys
import tempfile
import threading
import tomllib
from collections import Counter
from dataclasses import dataclass, field
from datetime import UTC, datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote_from_bytes

from jinja2 import Environment, StrictUndefined

PREFIX = "org.outrig."
# Payload schema understood here, not the CloudEvents envelope version.
SCHEMA = 1
# UTF-8 bytes of JSON shown for an uninterpreted event, before HTML escaping.
UNKNOWN_DATA_MAX = 4096
# The subjects whose `agent.started` and `model.instructions` the facts table shows: the main
# agent's, and none at all. Any other is a child's.
MAIN = ("agent/primary", "")
EVENTS = Path("logs") / "events.jsonl"
NETWORK = Path("logs") / "network.jsonl"
SESSION = Path("session.json")
REPORT = "report.html"
REPO_CONFIG = Path(".agents") / "outrig" / "config.toml"
# Where `--host` binds when it is given no address: the loopback, on a port the kernel picks.
DEFAULT_ADDRESS = "127.0.0.1:0"
# What a served page's Content-Security-Policy header says, which is what the page's own `<meta>`
# says: the header is the copy a browser honors first, and the one no page the renderer built
# could have written. A test holds the two to each other, so neither drifts.
CSP = "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"
# What the served answers that are not the page are.
TEXT = "text/plain; charset=utf-8"
# The token table's usage columns: each field as the record names it, and as the page does.
USAGE = (
    ("input_tokens", "input"),
    ("output_tokens", "output"),
    ("cached_input_tokens", "cache read"),
    ("cache_creation_input_tokens", "cache write"),
    ("reasoning_tokens", "reasoning"),
    ("total_tokens", "total"),
)
# What the token table says of where a call's window came from, by the manifest's
# `window_source`. A window the model row set needs no note.
WINDOW_SOURCES = {
    "assumed": " (assumed)",
    "provider": " (reported by provider)",
    "rejected": " (lowered after a rejection)",
}
# The token table's columns.
TOKEN_COLUMNS = (
    ("round", False),
    ("agent", False),
    ("outcome", False),
    ("calls", True),
    *((label, True) for _, label in USAGE),
    ("largest request", True),
    ("estimated", True),
    ("window", True),
    ("total (with descendants)", False),
    ("descendants", False),
)
MESSAGE_COLUMNS = tuple(
    (label, False) for label in ("id", "channel", "from", "to", "sent", "then", "body")
)
# The Requests table's columns.
REQUEST_COLUMNS = tuple(
    (label, False)
    for label in ("id", "sender", "child", "call", "inputs", "outcome", "attempts", "value", "usage")
)
# The network table's columns, in the order `network_rows` gives its cells, and whether each is a
# number.
NETWORK_COLUMNS = (
    ("time", False),
    ("host", False),
    ("address", False),
    ("service", False),
    ("SNI", False),
    ("action", False),
    ("rule", False),
    ("bytes out / in", True),
    ("duration", True),
)


# ---------------------------------------------------------------------------
# Reading. Every field is read through one of these, so a missing or
# wrong-typed one renders as nothing rather than failing the page.


def stop_text(value: object) -> str:
    """Why OutRig stopped a round: its `kind`, then the fields beside it -- or, from a log
    written before the stop had a kind, its text as it is."""
    if not isinstance(value, dict):
        return text(value)
    kind = text(value.get("kind")).replace("_", " ")
    fields = ", ".join(f"{name} {text(v)}" for name, v in value.items() if name != "kind")
    return f"{kind} ({fields})" if fields else kind


def text(value: object) -> str:
    """A field as text: a string as it is, nothing as nothing, anything else as JSON."""
    if value is None:
        return ""
    if isinstance(value, str):
        return value
    return json.dumps(value, ensure_ascii=False)


# The largest number the record writes: its counts and ids are u64s.
U64 = 2**64 - 1


def num(value: object) -> int | float | None:
    """A number the record could have written: a u64 count, or a finite f64. JSON can say
    `1e309`, which is infinite, and integers too long to print, and neither is one of them."""
    if isinstance(value, bool) or not isinstance(value, int | float):
        return None
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    return value if -U64 <= value <= U64 else None


def ident(value: object) -> int | None:
    """An id that can name an anchor: an integer the record could have written, and nothing
    else."""
    n = num(value)
    return n if isinstance(n, int) else None


def decimal(value: object) -> int | None:
    """An envelope's `id`, a decimal string, as a number; or `None` for anything else, including
    digits too many for a u64 -- which `int` would refuse past 4,300 of them."""
    t = text(value)
    return int(t) if t.isdecimal() and len(t) <= len(str(U64)) else None


def seq(value: object) -> list:
    return value if isinstance(value, list) else []


def obj(value: object) -> dict:
    return value if isinstance(value, dict) else {}


def objs(value: object) -> list[dict]:
    return [obj(v) for v in seq(value)]


def key(value: object) -> int | str:
    """An id to correlate by: an integer as it is, anything else as its text."""
    n = ident(value)
    return n if n is not None else text(value)


def backend_why(d: dict) -> str:
    """What a channel's backend said with an outcome: why, and its reference, each in brackets."""
    return "".join(
        f" ({text(d.get(k))})" for k in ("reason", "reference") if d.get(k) is not None
    )


class Read(dict):
    """An event's `data`, noting each field a handler reads through `get`, so the ones it never
    read are still shown."""

    def __init__(self, data: dict) -> None:
        super().__init__(data)
        self.read: set[str] = set()

    def get(self, name: str, default: object = None) -> object:  # type: ignore[override]
        self.read.add(name)
        return super().get(name, default)

    def leave(self, *names: str) -> None:
        """Fields the handler leaves off its row on purpose, shown elsewhere."""
        self.read.update(names)

    def unread(self) -> list[Part]:
        """A collapsed part for each field no handler read, named for it."""
        return [Part(name, text(value)) for name, value in self.items() if name not in self.read]


def first_line(value: str, width: int = 80) -> str:
    line = value.strip().split("\n", 1)[0]
    more = len(line) > width or "\n" in value.strip()
    return line[:width] + (" ..." if more else "")


@dataclass
class Skipped:
    line: int
    why: str


def read_jsonl(path: Path, *, kinds: tuple[str, ...] | None = None) -> tuple[list[dict], list[Skipped]]:
    """Each whole line's object, and the lines that were not one.

    Decoded a line at a time, so a final line cut off mid-character costs that line alone.
    With `kinds`, retain only matching records when looking for related checkpoints.
    """
    records: list[dict] = []
    skipped: list[Skipped] = []
    with path.open("rb") as f:
        for number, raw in enumerate(f, 1):
            if not raw.strip():
                continue
            try:
                record = json.loads(raw.decode("utf-8"))
            except (ValueError, RecursionError) as e:
                why = (
                    "cut off: the record was being written when it was read, or when the session "
                    "ended"
                    if not raw.endswith(b"\n")
                    else f"not JSON ({e})"
                )
                skipped.append(Skipped(number, why))
                continue
            if isinstance(record, dict):
                if kinds is None or record.get("type") in kinds:
                    records.append(record)
            else:
                skipped.append(Skipped(number, "not a JSON object"))
    return records, skipped


# ---------------------------------------------------------------------------
# What the template is given.


@dataclass
class Part:
    """A block of preformatted text, open or behind a `<details>`; or, with `href`, a link."""

    label: str
    body: str = ""
    open: bool = False
    href: str = ""


@dataclass
class CheckpointView:
    anchor: str
    label: str
    body: str
    links: list[Part] = field(default_factory=list)


@dataclass
class Item:
    """One timeline row."""

    time: str
    kind: str
    summary: str
    href: str = ""
    anchor: str = ""
    parts: list[Part] = field(default_factory=list)
    subject: str = ""
    record_ids: list[str] = field(default_factory=list)


@dataclass
class Block:
    """A round, from `round.started` to how it ended, or what happened outside one; and, closed,
    a row of the token table."""

    anchor: str
    title: str
    # The round's number as the record gives it; `None` for what happened outside a round.
    round: str | None = None
    outcome: str = ""
    items: list[Item] = field(default_factory=list)
    # Submissions since the latest model.call/turn.committed boundary, not yet claimed:
    # provider call id, source, execution. Provider ids may repeat in later responses.
    sources: list[tuple[object, str, Exec]] = field(default_factory=list)
    calls: int = 0
    reported: int = 0
    # `None` when nothing in it reported usage: unknown, which is not zero.
    usage: dict[str, int | float] | None = None
    peak: int | float | None = None
    estimate: int | float | None = None
    window: str = ""
    # The subject whose round this is, and its label once every `agent.spawned` is seen.
    subject: str = ""
    agent: str = ""
    # The round's own usage plus its descendants' -- the children it launched while it ran --
    # and the requests those descendants made, each attempt counted once. Grown by a
    # `model.round.usage` that names this round after it closed.
    total: dict[str, int | float] | None = None
    descendants: list = field(default_factory=list)
    total_text: str = ""
    descendants_text: str = ""


@dataclass
class Section:
    """One agent's rounds and what happened outside them: the main agent's, or one child's.
    Holds the same open/closed bookkeeping `Builder` used to do for the single agent it knew."""

    anchor: str
    subject: str
    title: str = ""
    blocks: list[Block] = field(default_factory=list)
    open: Block | None = None
    attempts: Counter[str] = field(default_factory=Counter)
    plans: dict[str, dict] = field(default_factory=dict)
    lifecycle: str = ""
    plan_revisions: dict[str, str] = field(default_factory=dict)


@dataclass
class Request:
    """A request a sender made of a child, or a typed call: gathered on one entry from
    `agent.request.*`, and, for a decorated call, `agent.call.*` as well."""

    id: int | str
    anchor: str
    sender: str = ""
    child: str = ""
    channel: str | None = None
    body: str = ""
    attempts_max: int | None = None
    call: str = ""
    digest: str = ""
    outcome: str = "open"
    attempts: int | None = None
    rounds: list[str] = field(default_factory=list)
    value: str = ""
    usage: dict[str, int | float] | None = None
    # What became of an outbound request's send at its channel's backend.
    sent: str = ""


@dataclass
class Exec:
    id: int | str
    anchor: str
    subject: str
    source: str = ""
    status: str = ""
    duration: str = ""
    output: str = ""
    dropped: int | float | None = None
    error: str = ""
    submitted: str = ""
    ended: str = ""
    background: list[Part] = field(default_factory=list)
    notes: list[Item] = field(default_factory=list)


@dataclass
class Msg:
    id: int | str
    anchor: str
    channel: str = ""
    sender: str = ""
    to: str = ""
    body: str | None = None
    sent: str = ""
    outcome: str = "not taken"
    outcome_at: str = ""


def anchor(prefix: str, value: object) -> str:
    n = ident(value)
    return "" if n is None else f"{prefix}-{n}"


def question_anchor(value: object) -> str:
    # Keep old numeric and opaque recordings linkable. Encode arbitrary names so
    # untrusted event text cannot become markup or an ambiguous URL fragment.
    if isinstance(value, str):
        if re.fullmatch(r"q-[0123456789abcdefghjkmnpqrstvwxyz]{4,}", value):
            return f"question-{value}"
        if value:
            return "question-name-" + value.encode("utf-8", "surrogatepass").hex()
    return anchor("question", value)


def checkpoint_anchor(value: object) -> str:
    """Match the four scalar identity fields, not display labels or lineage encodings.
    Hashing gives arbitrary recorded names a fixed-size, URL-safe fragment, not authority."""
    c = obj(value)
    if not isinstance(c.get("session"), str) or not isinstance(c.get("digest"), str):
        return ""
    if not c["session"] or not c["digest"]:
        return ""
    for name in ("sequence", "since"):
        n = ident(c.get(name))
        if n is None or n < 0:
            return ""
    identity = [c[name] for name in ("session", "sequence", "since", "digest")]
    encoded = json.dumps(identity, ensure_ascii=True).encode("ascii")
    return "checkpoint-" + hashlib.sha256(encoded).hexdigest()


def link(to: str) -> str:
    return f"#{to}" if to else ""


def clock(value: object) -> str:
    """`HH:MM:SS.mmm` of an RFC 3339 time, or the value as it is."""
    t = text(value)
    return t[11:23] if len(t) >= 23 and t[10] == "T" else t


def seconds(value: object) -> str:
    s = num(value)
    if s is None:
        return text(value)
    return f"{s:.2f} s" if s < 60 else f"{int(s // 60)}m {s % 60:.1f}s"


def tokens(value: object) -> str:
    n = num(value)
    return "" if n is None else f"{n:,}"


AWAITED_MAX = 2  # of what a wait is on, how many are named before "and N more"


def awaited_name(a: dict) -> str:
    """One thing a wait is on, as a summary names it: a task by its name, a handle by its child,
    or by its request while the child is unknown, a typed call by its function."""
    kind = text(a.get("kind"))
    child, name = text(a.get("child")), text(a.get("name"))
    if kind == "task":
        # A task nobody named reads as its threaded call, or its coroutine.
        code = text(a.get("call"))[:40] or text(a.get("code"))
        return code if code and re.fullmatch(r"Task-\d+", name) else name
    if kind in ("submission", "request"):
        if child:
            return f"{child} '{name}'" if name else child
        return f"{kind} {tokens(a.get('id'))}".rstrip()
    if kind == "call":
        return text(a.get("function")).rsplit(".", 1)[-1] + "()"
    if kind == "skill":
        return f"skill '{text(a.get('skill'))}'"
    if kind == "future":
        return text(a.get("type"))
    return kind or "something"


def awaited_names(on: list[dict], more: int | float) -> str:
    names = [awaited_name(a) for a in on[:AWAITED_MAX]]
    rest = max(len(on) - AWAITED_MAX, 0) + more
    if not names:
        return f"{tokens(rest)} futures" if rest else ""
    return ", ".join(names) + (f" and {tokens(rest)} more" if rest else "")


def awaited_lines(on: list[dict]) -> list[str]:
    """Everything the record says of each thing a wait is on, one per line."""
    lines = []
    for a in on:
        kind, name, id_ = text(a.get("kind")), text(a.get("name")), tokens(a.get("id"))
        if child := text(a.get("child")):
            to = f"to {child} '{name}'" if name else f"to {child}"
        else:
            to = "child not yet known"
        if kind == "task":
            code = text(a.get("call")) or text(a.get("code"))
            line = f"task {name}" + (f" running {code}" if code else "")
        elif kind == "submission":
            line = f"submission {id_} {to}"
        elif kind == "request":
            line = f"request {id_} on channel {text(a.get('channel'))} {to}"
        elif kind == "call":
            line = f"call {id_} of {text(a.get('function'))} {to}"
        elif kind == "skill":
            line = f"skill invocation {id_} of '{text(a.get('skill'))}'"
        elif kind == "future":
            line = f"future {text(a.get('type'))}"
        else:
            line = " ".join(f"{k}={text(v)}" for k, v in a.items())
        lines.append(line)
    return lines


def usage_of(value: object) -> dict[str, int | float]:
    return {name: num(obj(value).get(name)) or 0 for name, _ in USAGE}


def reported(value: object) -> dict[str, int | float] | None:
    """A usage the provider reported, or `None` for one it did not: `null` is unknown."""
    return usage_of(value) if isinstance(value, dict) else None


def summed(usages: list[dict[str, int | float]]) -> dict[str, int | float] | None:
    """What `usages` add up to; `None` when there are none, rather than a fabricated zero."""
    if not usages:
        return None
    return {name: sum(u[name] for u in usages) for name, _ in USAGE}


def usage_summary(value: object) -> str:
    usage = usage_of(value)
    return f"{usage['input_tokens']:,} in, {usage['output_tokens']:,} out"


def turn_list(chosen: object) -> str:
    return ", ".join(f"{text(c.get('turn'))} ({text(c.get('why'))})" for c in objs(chosen))


# ---------------------------------------------------------------------------
# One pass over the record, in file order -- which is the order things happened in, since
# every event is numbered and queued in one step.


class Builder:
    """The record, read in one pass. Each `on_<type>` handler is given the event's `data`, as a
    `Read`; its type, time, and agent are on `self` while it is handled."""

    def __init__(self, has_primary: bool = True) -> None:
        # Whether `agent/primary` ever names a real agent in this record: `False` only for a
        # session built with `SessionBuilder::no_primary`, which decides what a session-level
        # event's section is called, and what it joins.
        self.has_primary = has_primary
        # One `Section` per subject that had a round or a block of its own: the main agent's,
        # and one per child, in the order each first appeared.
        self.sections: dict[str, Section] = {}
        self.rounds: list[Block] = []
        self.execs: dict[int | str, Exec] = {}
        self.messages: dict[int | str, Msg] = {}
        self.requests: dict[int | str, Request] = {}
        self.questions: dict[int | str, tuple[Item, str]] = {}
        self.continuation: list[Item] = []
        self.checkpoints: dict[str, CheckpointView] = {}
        # Each outbound request on an external channel, by the item its send was given: what
        # became of that send is the request's, not a message's.
        self.request_items: dict[int | str, Request] = {}
        # Each agent's inbound request channel, as (subject, channel): what is sent on one is
        # sent by a backend's identity, not an agent's or the owner's.
        self.inbound: set[tuple[str, str]] = set()
        self.health: list[str] = []
        self.facts: dict[str, str] = {}
        # Each agent's instructions -- a heading naming it and its max tokens, and the parts -- by
        # its subject, in the order they first appeared.
        self.instructions: dict[str, tuple[str, list[Part]]] = {}
        self.agents: set[str] = set()
        # The name each child's `agent.spawned` gave it, by subject.
        self.names: dict[str, str] = {}
        # Each `runtime.wait` recorded starting and not yet ending, by its agent and the
        # interpreter's id for it: the execution it belongs to, and the rows that say it began,
        # on the execution's entry and on the timeline.
        self.open_waits: dict[tuple[str, int | str], tuple[Exec, list[Item]]] = {}
        # What each agent's code was still waiting on when the record ended, by the agent's label.
        self.waiting: dict[str, list[Item]] = {}
        self.record_id = ""
        self.kind = ""
        self.time = ""
        self.instant = ""
        self.subject = ""
        # The row the event being handled last added, for the fields its handler did not read.
        self.last: Item | None = None

    # -- sections and blocks --------------------------------------------------

    def section(self, subject: str | None = None) -> Section:
        """The subject's section -- the main agent's, or one child's -- made the first time
        anything of its is read or added. A session-level event -- `session.state`,
        `session.report`, and the rest the schema gives no subject -- carries none, and joins
        the main agent's section when there is one: `MAIN` says the two name the same agent.
        A session built with no primary (`SessionBuilder::no_primary`) never has an
        `agent/primary` of its own, so there is no section to join; the shared events get one
        neutrally titled, rather than one named for an agent that never ran."""
        subject = self.subject if subject is None else subject
        if subject in MAIN:
            subject = MAIN[0] if self.has_primary else MAIN[1]
        if subject not in self.sections:
            self.sections[subject] = Section(f"agent-{len(self.sections)}", subject)
        return self.sections[subject]

    def here(self, subject: str | None = None) -> Block:
        """`subject`'s open round, or the block of what happened outside one. Each subject's
        rounds are kept apart, so a child's round neither closes nor joins its parent's. Two
        subjects never open one at all, so "before the first" and "outside a" round, which both
        promise one, are wrong for their sections: the shared one a session with no primary
        agent gets (`section()`'s note), and `owner`, the host program itself
        (`doc/reference/events.md`, "A child agent") -- reached by a spawn's or a request's
        cross-post, or directly by the `agent.released` of a child it released itself. Each
        gets a plain title instead."""
        sec = self.section(subject)
        if sec.open is not None:
            return sec.open
        if not sec.blocks or sec.blocks[-1].round is not None:
            if sec.subject == "owner":
                title = "Owner events"
            elif sec.subject == MAIN[1] and not self.has_primary:
                title = "Session events"
            else:
                title = "Before the first round" if not sec.blocks else "Outside a round"
            sec.blocks.append(Block(f"{sec.anchor}-block-{len(sec.blocks)}", title))
        return sec.blocks[-1]

    def begin(self, number: object, subject: str | None = None) -> Block:
        """Open a round for `subject`. Keyed by when it started, not by its number, which a
        round that commits no turn leaves to the next."""
        subject = self.subject if subject is None else subject
        sec = self.section(subject)
        if sec.open is not None:
            self.close("unfinished: the next round started before it ended", subject=subject)
        label = text(number) or "?"
        sec.attempts[label] += 1
        attempt = sec.attempts[label]
        title = f"Round {label}" + (f", attempt {attempt}" if attempt > 1 else "")
        sec.open = Block(f"{sec.anchor}-block-{len(sec.blocks)}", title, label, subject=subject)
        sec.blocks.append(sec.open)
        return sec.open

    def close(self, outcome: str, data: dict | None = None, subject: str | None = None) -> None:
        sec = self.section(subject)
        block, sec.open = sec.open, None
        if block is None:
            return
        block.outcome = outcome
        data = data or {}
        # Only the calls that reported usage: one that did not is unknown, not zero.
        calls = [u for c in objs(data.get("calls")) if (u := reported(c.get("usage")))]
        block.reported = len(calls)
        # A round's own total when it carries one; otherwise its calls', summed here.
        block.usage = reported(data.get("usage")) or summed(calls)
        block.peak = num(data.get("input_tokens_max"))
        if block.peak is None and calls:
            block.peak = max(c["input_tokens"] for c in calls)
        # A descendant's spend can reach `model.round.usage` before this round's own close does
        # (`on_model_round_usage`'s note), so this adds its own `total` to whatever is already
        # there rather than replacing it, and appends to `descendants` rather than overwriting.
        own_total = reported(data.get("total"))
        block.total = summed([u for u in (block.total, own_total) if u is not None])
        block.descendants = [*block.descendants, *seq(data.get("descendants"))]
        self.rounds.append(block)

    def label(self, subject: str) -> str:
        """`subject`, with the name its launch gave it when that was seen: `city_fact (c3)`."""
        name = self.names.get(subject)
        return f"{name} ({subject.removeprefix('agent/')})" if name else subject

    def add(self, summary: str, **kw: object) -> Item:
        item = Item(
            self.time, self.kind, summary, record_ids=[self.record_id] if self.record_id else [],
            subject=self.label(self.subject), **kw,  # type: ignore[arg-type]
        )
        self.here().items.append(item)
        self.last = item
        return item

    def add_to(self, subject: str, summary: str, **kw: object) -> Item:
        """A row for something that happened to `subject`, from the point of view of the event
        being handled -- a cross-link into another subject's section, beside the row `add` put
        in this event's own."""
        item = Item(
            self.time, self.kind, summary, record_ids=[self.record_id] if self.record_id else [],
            subject=self.label(subject), **kw,  # type: ignore[arg-type]
        )
        self.here(subject).items.append(item)
        return item

    # -- correlation --------------------------------------------------------

    def exec(self, value: object) -> Exec:
        k = key(value)
        if k not in self.execs:
            self.execs[k] = Exec(k, anchor("exec", value), self.label(self.subject) or "(no subject)")
        return self.execs[k]

    def request(self, value: object) -> Request:
        k = key(value)
        if k not in self.requests:
            self.requests[k] = Request(k, anchor("req", value))
        return self.requests[k]

    def message(self, value: object, d: dict) -> Msg:
        """The message `value` names. Its ends are its sending's, or, with no sending recorded,
        those of the first event to name it."""
        k = key(value)
        if k not in self.messages:
            self.messages[k] = Msg(k, anchor("msg", value))
        m = self.messages[k]
        if m.body is None:
            m.channel, m.sender, m.to = (
                text(d.get("channel")),
                text(d.get("from")),
                text(d.get("to")),
            )
        # Its sending names them, and a taking or a refusal repeats them.
        d.leave("channel", "from", "to")
        return m

    def claim(self, source: str, call: object, allow_source: bool = True) -> Part | None:
        """Join only an unambiguous candidate in this model response's window. Source must
        agree even with a known id: lost boundaries can leave a previous response's id here.
        Only unidentified submissions may fall back to the labeled source-text heuristic."""
        sources = self.here().sources
        if call is not None:
            matches = [(i, submitted, x) for i, (submitted_call, submitted, x) in enumerate(sources)
                       if submitted_call == call]
            if matches:
                if len(matches) != 1 or matches[0][1] != source:
                    return None
                i, _, x = matches[0]
                del sources[i]
                return Part(f"submitted as exec {x.id}", href=link(x.anchor))
        if allow_source:
            matches = [(i, x) for i, (submitted_call, submitted, x) in enumerate(sources)
                       if submitted_call is None and submitted == source]
            if len(matches) == 1:
                i, x = matches[0]
                del sources[i]
                return Part(
                    f"submitted as exec {x.id} (matched by source text, not by id)",
                    href=link(x.anchor),
                )
        return None

    def note(self, d: dict, summary: str, parts: list[Part] | None = None) -> None:
        """Something that happened to an execution: on its entry, and on the timeline."""
        x = self.exec(d.get("execid"))
        if self.kind in ("exec.wait.started", "exec.wait.ended"):
            summary += " (as the agent's code reported)"
        x.notes.append(Item(
            self.time, self.kind, summary,
            record_ids=[self.record_id] if self.record_id else [], parts=parts or [],
        ))
        self.add(f"exec {x.id}: {summary}", href=link(x.anchor), parts=parts or [])

    # -- the record ---------------------------------------------------------

    def feed(self, record: dict) -> None:
        self.record_id = text(record.get("id"))
        kind = text(record.get("type"))
        name = kind.removeprefix(PREFIX) if kind.startswith(PREFIX) else ""
        handler = getattr(self, "on_" + name.replace(".", "_"), None) if name else None
        self.kind = name if handler else kind or "(no type)"
        self.instant = text(record.get("time"))
        self.time = clock(record.get("time"))
        self.subject = text(record.get("subject"))
        if self.subject:
            self.agents.add(self.subject)
        if handler is None:
            # Preserve even scalar/array data, and cut only at a UTF-8 boundary. The notice
            # lives outside the bounded block; HTML escaping happens later in the template.
            raw = json.dumps(record.get("data"), ensure_ascii=False, indent=2).encode(
                "utf-8", errors="backslashreplace"
            )
            shown = raw[:UNKNOWN_DATA_MAX].decode("utf-8", errors="ignore")
            omitted = len(raw) - len(shown.encode("utf-8"))
            notice = "this renderer does not interpret this event type"
            if omitted:
                notice += f"; {omitted} bytes omitted"
            self.add(notice, parts=[Part("data", shown)])
            return
        data = obj(record.get("data"))
        # What the handler did not read is shown on its row, so no field is left out unseen.
        self.last = None
        data = Read(data)
        handler(data)
        if unread := data.unread():
            if self.last is None:
                self.add("", parts=unread)
            else:
                self.last.parts = [*self.last.parts, *unread]

    def on_model_instructions(self, d: dict) -> None:
        # agent.started or agent.spawned names the same model.
        d.leave("model")
        tools = objs(d.get("tools"))
        max_tokens = text(d.get("max_tokens")) or "none sent"
        if self.subject in MAIN:
            self.facts["max tokens"] = max_tokens
        parts = [Part("system prompt", text(d.get("preamble")))] + [
            Part(
                f"tool {text(t.get('name'))}",
                text(t.get("description")) + "\n\n" + json.dumps(t.get("parameters"), indent=2),
            )
            for t in tools
        ]
        heading = f"{self.label(self.subject) or '(no subject)'}, max tokens {max_tokens}"
        self.instructions[self.subject] = (heading, parts)
        at = list(self.instructions).index(self.subject)
        self.add(f"{len(tools)} tool(s)", href=f"#instructions-{at}")

    def on_plan_changed(self, d: dict) -> None:
        """Compare only with the last revision *recorded* for this agent and list."""
        list_id = text(d.get("list_id"))
        revision = text(d.get("revision"))
        d.get("plan_revision")
        current = obj(d.get("list"))
        sec = self.section()
        previous = sec.plans.get(list_id)
        changes = []
        if previous is None:
            changes.append("earlier revision not recorded; whole list")
        else:
            if previous.get("title") != current.get("title"):
                changes.append(f"title: {text(previous.get('title'))} -> {text(current.get('title'))}")
            if previous.get("state") != current.get("state"):
                changes.append(f"list {text(previous.get('state'))} -> {text(current.get('state'))}")
            old = {text(i.get("id")): i for i in objs(previous.get("items"))}
            new = {text(i.get("id")): i for i in objs(current.get("items"))}
            for item_id, item in new.items():
                name = text(item.get("text"))
                if item_id not in old:
                    changes.append(f"added {name}")
                    continue
                before = old[item_id]
                if before.get("text") != item.get("text"):
                    changes.append(f"reworded {text(before.get('text'))} -> {name}")
                if before.get("status") != item.get("status"):
                    changes.append(
                        f"{name}: {text(before.get('status'))} -> {text(item.get('status'))}"
                    )
                for field in ("description", "reason", "criteria", "expected"):
                    if before.get(field) != item.get(field):
                        changes.append(f"{name}: {field} changed")
                past = seq(before.get("reported"))
                now = seq(item.get("reported"))
                for output in now:
                    if output not in past:
                        changes.append(f"{name}: output reported at {text(obj(output).get('location'))}")
                for output in past:
                    if output not in now:
                        changes.append(f"{name}: reported output removed at "
                                       f"{text(obj(output).get('location'))}")
            for item_id, item in old.items():
                if item_id not in new:
                    changes.append(f"removed {text(item.get('text'))}")
            if [text(i.get("id")) for i in objs(previous.get("items"))] != [
                text(i.get("id")) for i in objs(current.get("items"))
            ] and not any(c.startswith(("added ", "removed ")) for c in changes):
                changes.append("items reordered")
        sec.plans[list_id] = current
        sec.plan_revisions[list_id] = revision
        # Preserve the complete recorded data on the timeline, including fields a newer writer
        # might introduce. The page's HTML autoescape applies to this text too.
        self.add(
            f"{text(current.get('title')) or list_id} [{list_id}] (revision {revision}): "
            + "; ".join(changes or ["no visible change"]),
            parts=[Part("whole list", json.dumps(current, ensure_ascii=False, indent=2))],
        )

    def on_agent_spawned(self, d: dict) -> None:
        name = text(d.get("name"))
        if name and self.subject:
            self.names[self.subject] = name
        kind = text(d.get("kind"))
        by = text(d.get("parent"))
        as_ = f" as {name}" if name else ""
        section = self.section(self.subject)
        section.lifecycle = "launched"
        self.add(f"launched by {by}{as_}, a {kind} child on {text(d.get('model'))}")
        if by:
            self.add_to(by, f"launched {self.label(self.subject)}", href=link(section.anchor))

    def on_agent_released(self, d: dict) -> None:
        released = [text(s) for s in seq(d.get("released"))]
        for subject in released:
            self.section(subject).lifecycle = "released"
        ended = [text(s) for s in seq(d.get("ended"))]
        requests = [text(r) for r in seq(d.get("requests"))]
        summary = f"released {', '.join(released) or 'nothing'}"
        parts = []
        if ended and ended != released:
            parts.append(Part("every child this ended, in their subtrees", "\n".join(ended)))
        if requests:
            parts.append(Part("requests this ended", ", ".join(requests)))
        self.add(summary, parts=parts)

    def on_agent_wedged(self, d: dict) -> None:
        self.section().lifecycle = "wedged"
        self.add("did not stop: its code never yielded, so its thread runs on")

    def on_model_limit_warned(self, d: dict) -> None:
        self.add(
            f"warned: {text(d.get('remaining'))} of its limit of {text(d.get('limit'))} model "
            f"requests remain ({text(d.get('spent'))} made; threshold {text(d.get('threshold'))})"
        )

    def on_model_limit_reached(self, d: dict) -> None:
        requests = [text(r) for r in seq(d.get("requests"))]
        round_ = d.get("round")
        after = f", after round {text(round_)}" if round_ is not None else ""
        self.add(
            f"reached its model-request limit: {text(d.get('spent'))} of "
            f"{text(d.get('limit'))}{after}",
            parts=[Part("requests this ended", ", ".join(requests))] if requests else [],
        )

    def on_model_limit_reset(self, d: dict) -> None:
        def count(spent: object, limit: object) -> str:
            return f"{text(spent)} of {text(limit) or 'no limit'}"

        before = count(d.get("spent_before"), d.get("limit_before"))
        after = count(d.get("spent_after"), d.get("limit_after"))
        self.add(f"model-request count changed by its {text(d.get('by'))}: {before} -> {after}")

    def on_history_exported(self, d: dict) -> None:
        self.add(
            f"conversation exported: {text(d.get('turns'))} turns, after event "
            f"{text(d.get('sequence'))}"
        )

    def on_history_imported(self, d: dict) -> None:
        source = obj(d.get("from"))
        summary = f"conversation attached: {text(d.get('turns'))} turns"
        if source.get("agent") is not None:
            summary += f" of {text(source.get('agent'))}"
        if source.get("session") is not None:
            summary += f" in session {text(source.get('session'))}"
        parts = [Part("format version", text(d.get("version")))]
        promoted = [text(t) for t in seq(d.get("promoted"))]
        if promoted:
            parts.append(Part("promoted", ", ".join(promoted)))
        omitted = [
            f"{text(o.get('count'))} {LEFT_OUT.get(text(o.get('reason')), text(o.get('reason')))}"
            for o in objs(d.get("omitted"))
        ]
        if omitted:
            parts.append(Part("never sent to its first model", "\n".join(omitted), True))
        self.add(summary, parts=parts)

    def on_agent_question_asked(self, d: dict) -> None:
        qid = key(d.get("question"))
        body = text(d.get("body"))
        try:
            q = obj(json.loads(body))
        except (ValueError, TypeError, RecursionError):
            q = {}
        parts = [Part("question", text(q.get("text", body)), True), Part("question data", body)]
        if d.get("request") is not None:
            parts.append(Part("transport request", text(d.get("request")), True))
        if d.get("chain"):
            parts.append(Part("asker chain", " -> ".join(map(text, seq(d.get("chain")))), True))
        for n, choice in enumerate(objs(q.get("choices")), 1):
            parts.append(Part(f"choice {n}: {text(choice.get('label'))}",
                              text(choice.get("description")), True))
        context = obj(q.get("context"))
        if context:
            parts.append(Part("context", text(context.get("description")), True))
            for reference in objs(context.get("references")):
                at = text(reference.get("path"))
                if reference.get("line") is not None:
                    at += ":" + text(reference.get("line"))
                    if reference.get("end_line") is not None:
                        at += "-" + text(reference.get("end_line"))
                parts.append(Part("reference: " + at, text(reference.get("description")), True))
        parts.append(Part("outcome", "still open when the record ended", True))
        row = self.add(f"question {qid} asked by {self.label(self.subject)}",
                       anchor=question_anchor(qid), parts=parts)
        self.questions[qid] = (row, self.instant)

    def question_hop(self, d: dict, kind: str) -> None:
        qid, hop = key(d.get("question")), key(d.get("hop"))
        chain = " -> ".join(map(text, seq(d.get("chain"))))
        parts = [Part("asker chain", chain, True),
                 Part("delegated question", hop, True)]
        if d.get("hop_request") is not None:
            parts.append(Part("delegated transport request", text(d.get("hop_request")), True))
        self.add(f"question {qid} {kind} to {text(d.get('target'))} as {hop}",
                 href=link(question_anchor(qid)), parts=parts)
        start = self.questions.get(qid)
        if start is not None:
            start[0].parts.append(Part(kind, f"{chain} -> {text(d.get('target'))}; question {hop}", True))

    def on_agent_question_escalated(self, d: dict) -> None:
        self.question_hop(d, "escalated")

    def on_agent_question_forwarded(self, d: dict) -> None:
        self.question_hop(d, "forwarded")

    def question_end(self, d: dict, outcome: str) -> None:
        qid = key(d.get("question"))
        detail = text(d.get("answer") if outcome == "answered" else d.get("reason"))
        row_start = self.questions.get(qid)
        if row_start is not None:
            row, start = row_start
            try:
                elapsed = (datetime.fromisoformat(self.instant.replace("Z", "+00:00")) -
                           datetime.fromisoformat(start.replace("Z", "+00:00"))).total_seconds()
                duration = f"; open for {elapsed:g}s"
            except ValueError:
                duration = ""
            row.parts.append(Part(outcome + duration, detail, True))
            for part in row.parts:
                if part.label == "outcome": part.body = outcome
        self.add(f"question {qid}: {outcome}", href=link(question_anchor(qid)),
                 parts=[Part(outcome, detail, True)])

    def on_agent_question_answered(self, d: dict) -> None:
        self.question_end(d, "answered")

    def on_agent_question_declined(self, d: dict) -> None:
        self.question_end(d, "declined")

    def on_agent_question_cancelled(self, d: dict) -> None:
        self.question_end(d, "cancelled")

    def on_agent_question_refused(self, d: dict) -> None:
        self.add(f"question {text(d.get('question'))}: answer refused",
                 parts=[Part("reason", text(d.get("reason")), True)])

    def request_outcome(self, req: Request, outcome: object) -> None:
        req.outcome = text(outcome)

    def on_agent_request_sent(self, d: dict) -> None:
        req = self.request(d.get("request"))
        req.sender = text(d.get("sender"))
        req.child = self.label(self.subject)
        channel = d.get("channel")
        req.channel = text(channel) if channel is not None else None
        req.body = text(d.get("body"))
        req.attempts_max = num(d.get("attempts_max"))
        where = f"on {req.channel}" if channel is not None else "a submission"
        summary = f"request {req.id} sent by {req.sender} ({where}): {first_line(req.body)}"
        self.add(summary, href=link(req.anchor))
        # An inbound request on an external channel names its sender as the backend gave it:
        # no section of the record's is theirs.
        if (self.subject, req.channel) not in self.inbound:
            self.add_to(
                req.sender,
                f"sent request {req.id} to {self.label(self.subject)} ({where})",
                href=link(req.anchor),
            )

    def on_agent_request_received(self, d: dict) -> None:
        req = self.request(d.get("request"))
        round_ = d.get("round")
        self.add(
            f"request {req.id} taken" + (f" in round {text(round_)}" if round_ is not None else ""),
            href=link(req.anchor),
        )

    def on_agent_request_replied(self, d: dict) -> None:
        """A reply, which may arrive after the request has already ended -- a cancellation
        racing an answer being checked, say. The aggregate `attempts` the Requests table shows
        is `agent.request.ended`'s alone, the one event that counts them authoritatively; a
        reply never sets it, so a late one cannot undo a count already recorded."""
        req = self.request(d.get("request"))
        req.value = text(d.get("value"))
        self.add(
            f"request {req.id}: replied, attempt {text(d.get('attempt'))}",
            href=link(req.anchor),
            parts=[Part("value", req.value)],
        )

    def on_agent_request_invalid(self, d: dict) -> None:
        req = self.request(d.get("request"))
        problems = [text(p) for p in seq(d.get("problems"))]
        self.add(
            f"request {req.id}: attempt {text(d.get('attempt'))} failed its check",
            href=link(req.anchor),
            parts=[Part("problems", "\n".join(problems), True)],
        )

    def on_agent_request_progress(self, d: dict) -> None:
        req = self.request(d.get("request"))
        self.add(
            f"request {req.id}: progress",
            href=link(req.anchor),
            parts=[Part("progress", text(d.get("body")), True)],
        )

    def on_agent_request_failed(self, d: dict) -> None:
        req = self.request(d.get("request"))
        req.outcome = "failed"
        req.value = text(d.get("message"))
        self.add(
            f"request {req.id}: failed on purpose: {first_line(req.value)}", href=link(req.anchor)
        )

    def on_agent_request_cancelled(self, d: dict) -> None:
        req = self.request(d.get("request"))
        taken = " (already taken)" if d.get("received") else " (not yet taken)"
        # Who cancelled it; a record from before `by` was carried says it by `reason` alone.
        reason = d.get("reason")
        by = d.get("by") or ("sender" if reason is None else "host")
        who = {
            "sender": "its sender",
            "owner": "the session's owner",
            "host": "the host",
            "peer": "the channel's close",
        }.get(text(by), text(by))
        why = f": {first_line(text(reason))}" if reason is not None else ""
        said = f"cancelled by {who}{taken}{why}"
        self.add(f"request {req.id}: {said}", href=link(req.anchor))

    def on_agent_request_ended(self, d: dict) -> None:
        req = self.request(d.get("request"))
        self.request_outcome(req, d.get("outcome"))
        req.attempts = num(d.get("attempts"))
        req.rounds = [text(r) for r in seq(d.get("rounds"))]
        cause = d.get("cause")
        summary = (
            f"request {req.id}: {req.outcome}, {tokens(req.attempts)} attempt(s) over round(s) "
            f"{', '.join(req.rounds)}"
        )
        self.add(
            summary, href=link(req.anchor), parts=[Part("cause", text(cause), True)] if cause else []
        )

    def on_agent_request_refused(self, d: dict) -> None:
        req = self.request(d.get("request"))
        self.add(
            f"request {req.id}: an answer arrived after it had already ended "
            f"({text(d.get('ended'))})",
            href=link(req.anchor),
        )

    def on_agent_call_started(self, d: dict) -> None:
        req = self.request(d.get("request"))
        req.sender = text(d.get("parent"))
        req.child = self.label(self.subject)
        req.call = f"{text(d.get('module'))}.{text(d.get('qualname'))}"
        req.digest = text(d.get("digest"))
        self.add(f"typed call {req.call} by {req.sender}", href=link(req.anchor))

    def on_agent_call_ended(self, d: dict) -> None:
        req = self.request(d.get("request"))
        self.request_outcome(req, d.get("outcome"))
        req.usage = reported(d.get("usage"))
        value = d.get("value")
        if value is not None:
            req.value = text(value)
        summary = f"typed call {req.id}: {req.outcome}"
        if d.get("usage") is not None:
            summary += f" -- {usage_summary(d.get('usage'))}"
        self.add(
            summary,
            href=link(req.anchor),
            parts=[Part("result", text(value))] if value is not None else [],
        )

    def on_agent_construct_failed(self, d: dict) -> None:
        self.add(
            f"root {text(d.get('class'))} ({text(d.get('module'))}, {text(d.get('qualname'))}) "
            f"was not constructed: {text(d.get('code'))}",
            parts=[Part("reason", text(d.get("reason")), True)],
        )

    def on_agent_instance_started(self, d: dict) -> None:
        self.add(
            f"instance launched by {text(d.get('parent'))}: "
            f"{text(d.get('module'))}.{text(d.get('qualname'))}"
        )

    def on_agent_instance_ready(self, d: dict) -> None:
        error = d.get("error")
        self.add("ready for its first request" if error is None else f"not ready: {text(error)}")

    def on_agent_instance_released(self, d: dict) -> None:
        self.section().lifecycle = "released"
        requests = [text(r) for r in seq(d.get("requests"))]
        summary = f"instance released ({text(d.get('how'))})"
        if d.get("usage") is not None:
            summary += f" -- {usage_summary(d.get('usage'))}"
        self.add(
            summary, parts=[Part("requests ended", ", ".join(requests))] if requests else []
        )

    def on_agent_instance_collected(self, d: dict) -> None:
        self.add("instance collected")

    def on_agent_instance_handle_collected(self, d: dict) -> None:
        self.add(f"a handle for request {text(d.get('request'))} was collected while it was open")

    def on_agent_started(self, d: dict) -> None:
        self.section().lifecycle = "started"
        facts = {
            name.replace("_", " "): text(d.get(name))
            for name in ("model", "python", "container", "tool_call_max", "tool_result_max")
        }
        parts = []
        if self.subject in MAIN:
            self.facts |= facts
        else:
            # A child's, which the facts table does not hold.
            lines = "\n".join(f"{name}: {value}" for name, value in facts.items())
            parts = [Part("what it started with", lines)]
        self.add(f"{self.label(self.subject)} on {facts['model']}", parts=parts)

    def on_agent_stopped(self, d: dict) -> None:
        self.section().lifecycle = "stopped"
        self.add(self.subject)

    def on_session_producer(self, d: dict) -> None:
        name, version, schema = d.get("name"), d.get("version"), d.get("schema")
        self.facts |= {
            "producer": text(name),
            "producer version": text(version),
            "event schema": text(schema),
            "renderer event schema": str(SCHEMA),
        }
        task = d.get("task")
        if task is not None:
            self.facts["task"] = text(task)
        self.add(f"{text(name)} {text(version)}, event schema {text(schema)}")
        if isinstance(schema, int) and schema > SCHEMA:
            self.health.append(
                f"Event schema {schema} is newer than this renderer's schema {SCHEMA}: "
                "fields it knows may have changed meaning."
            )

    def on_session_state(self, d: dict) -> None:
        self.add(text(d.get("state")))

    def continuation_event(self, summary: str, parts: list[Part] | None = None) -> None:
        """Keep the full record in Continuation, with a pointer at its timeline position."""
        target = f"continuation-event-{len(self.continuation)}"
        timeline = self.add(summary, href=link(target))
        item = Item(
            self.time, self.kind, summary, anchor=target, parts=parts or [],
            subject=timeline.subject, record_ids=timeline.record_ids,
        )
        self.continuation.append(item)
        self.last = item

    def checkpoint(self, value: object) -> list[Part]:
        checkpoint = obj(value)
        target = checkpoint_anchor(checkpoint)
        if not target:
            return [Part("checkpoint", text(value))]
        label = f"checkpoint {text(checkpoint.get('session'))}-{text(checkpoint.get('sequence'))}"
        if target not in self.checkpoints:
            self.checkpoints[target] = CheckpointView(target, label, text(checkpoint))
        return [Part(label, href=link(target)), Part("checkpoint", text(checkpoint))]

    def on_continuation_assessed(self, d: dict) -> None:
        self.continuation_event(
            f"Advisory assessment at event {text(d.get('sequence'))}; "
            "not preparation or a save"
        )

    def on_continuation_designated(self, d: dict) -> None:
        self.continuation_event(
            f"{text(d.get('operation'))}: selection revision {text(d.get('revision'))}; "
            "not proof of capture"
        )

    def on_continuation_disposition(self, d: dict) -> None:
        self.continuation_event(
            f"{text(d.get('kind'))} {text(d.get('id'))}: {text(d.get('disposition'))}"
        )

    def on_continuation_cut_staged(self, d: dict) -> None:
        self.continuation_event(f"Package {text(d.get('identity'))} staged; not publication")

    def on_continuation_cut_refused(self, d: dict) -> None:
        self.continuation_event("Cut refused; no staging confirmed; prior effects are not rolled back")

    def on_continuation_cut_degraded(self, d: dict) -> None:
        self.continuation_event("Unproven writers explicitly accepted")

    def on_continuation_storage(self, d: dict) -> None:
        self.continuation_event(
            f"Package {text(d.get('identity'))}: {text(d.get('method'))} -- "
            f"{text(d.get('outcome'))}"
        )

    def on_continuation_published(self, d: dict) -> None:
        parts = self.checkpoint(d.get("checkpoint"))
        acknowledged = d.get("acknowledged")
        if acknowledged is True:
            state = "acknowledged"
        elif acknowledged is False:
            state = "not acknowledged"
        else:
            state = "acknowledgement unknown"
        self.continuation_event(f"Publication: {state}", parts)

    def on_continuation_resumed(self, d: dict) -> None:
        outcome = Read(obj(d.get("outcome")))
        parts = self.checkpoint(outcome.get("checkpoint"))
        identity = text(outcome.get("identity"))
        parts.append(Part("First-round resume notice", text(outcome.get("notice")), open=True))
        parts.append(Part("notice entries omitted", text(outcome.get("notice_omitted")), open=True))
        for name in ("restored", "omitted", "kept", "lost", "changed"):
            value = outcome.get(name)
            count = f" ({len(value)})" if isinstance(value, list) else ""
            parts.append(Part(name + count, text(value)))
        parts.extend(outcome.unread())
        self.continuation_event(f"Resumed package {identity}; no saved execution replayed", parts)

    def on_session_report(self, d: dict) -> None:
        closed, stopped = obj(d.get("closed_by")), obj(d.get("stopped"))
        self.facts["shutdown"] = text(d.get("verdict"))
        outcomes = [
            f"exec {text(e.get('execid'))}: {text(e.get('status'))}"
            for e in objs(d.get("executions"))
        ]
        calls = [
            f"hosted call {text(c.get('request'))} on {text(c.get('binding'))} by "
            f"{text(c.get('agent'))}: {text(c.get('outcome'))}"
            + (f" ({text(c.get('reason'))})" if c.get("reason") is not None else "")
            for c in objs(d.get("hosted"))
        ]
        services = [
            f"service call {text(c.get('call'))} to {text(c.get('service'))}."
            f"{text(c.get('method'))} by {text(c.get('agent'))}: {text(c.get('outcome'))}"
            + "".join(
                f" ({text(c.get(why))})" for why in ("category", "reason") if c.get(why) is not None
            )
            for c in objs(d.get("services"))
        ]
        requests = [
            f"request {text(r.get('request'))} of {text(r.get('child'))}"
            + (
                f" on {text(r.get('channel'))}"
                if r.get("channel") is not None
                else " (a submission)"
            )
            + f": {text(r.get('outcome'))}"
            for r in objs(d.get("requests"))
        ]
        # Quote IDs so embedded line breaks cannot impersonate another agent's summary.
        plans = [
            f"agent {text(agent.get('agent'))} plan {json.dumps(text(plan.get('id')))} "
            f"revision {text(plan.get('revision'))}: "
            + ", ".join(f"{text(status)}={text(count)}"
                        for status, count in obj(plan.get("counts")).items())
            for agent in objs(d.get("plans"))
            for plan in objs(agent.get("lists"))
        ]
        channels = [
            f"channel {text(c.get('channel'))}, held by "
            + (text(c.get("holder")) if c.get("holder") is not None else "no agent")
            + "".join(
                f"; {what} {', '.join(text(i) for i in c.get(key) or [])}"
                for what, key in (("unread", "unread"), ("not acknowledged", "unacknowledged"))
                if c.get(key)
            )
            + "".join(
                f"; send {text(s.get('item'))} by {text(s.get('agent'))}: "
                f"{text(s.get('outcome'))}"
                + (f" ({text(s.get('reason'))})" if s.get("reason") is not None else "")
                for s in objs(c.get("sends"))
            )
            + "".join(
                f"; uncertain at the close, item {text(u.get('item'))} by {text(u.get('agent'))}: "
                f"{text(u.get('outcome'))}" + backend_why(u)
                for u in objs(c.get("uncertain"))
            )
            + "".join(
                f"; {text(r.get('direction'))} request {text(r.get('request'))}"
                + (f" (item {text(r.get('item'))})" if r.get("item") is not None else "")
                + f": {text(r.get('end'))}"
                + ("" if r.get("acknowledged") else ", not acknowledged")
                for r in objs(c.get("requests"))
            )
            for c in objs(d.get("channels"))
        ]
        bindings = obj(d.get("bindings"))
        stop = (
            [
                f"bindings process ({', '.join(text(n) for n in bindings.get('names') or [])}): "
                f"{'group empty' if bindings.get('group_empty') else 'group not proven empty'}"
                + (", killed" if bindings.get("killed") else ""),
                *(
                    [f"it had ended earlier: {text(bindings.get('exited'))}"]
                    if bindings.get("exited") is not None
                    else []
                ),
                *(f"left: {text(s)}" for s in bindings.get("survivors") or []),
            ]
            if bindings
            else []
        )
        lines = [
            f"closed by: {text(closed.get('by'))}",
            *([f"cause: {text(closed.get('cause'))}"] if "cause" in closed else []),
            f"stopped: {text(stopped.get('state'))}",
            *([f"why not: {text(stopped.get('reason'))}"] if "reason" in stopped else []),
            *(outcomes or ["no execution was running at the close"]),
            *calls,
            *services,
            *requests,
            *plans,
            *channels,
            *stop,
        ]
        self.add(text(d.get("verdict")), parts=[Part("the shutdown report", "\n".join(lines))])

    def on_round_started(self, d: dict) -> None:
        self.begin(d.get("round"))
        self.add("")

    def within(self, number: object) -> Block:
        """The round an event that names round `number` belongs to, in the current subject's
        section: the open one, or, where the record lost a boundary, one opened for it and
        marked as such.

        A boundary is inferred only from a different number. The same number twice may be one
        round or two, since a round that commits no turn leaves its number to the next, and a
        round whose own number was never read says nothing either way."""
        sec = self.section()
        label = text(number)
        if sec.open is not None and label and sec.open.round not in (label, "?"):
            self.close("unfinished: its end was not recorded")
        if sec.open is None:
            self.begin(number).title += " (its start was not recorded)"
        return sec.open

    def end_round(self, d: dict, outcome: str, parts: list[Part]) -> None:
        self.within(d.get("round"))
        summary = outcome
        if d.get("usage") is not None:
            summary += f" -- {usage_summary(d.get('usage'))}"
        self.add(summary, parts=parts)
        self.close(outcome, d)

    def on_model_round_completed(self, d: dict) -> None:
        stopped = stop_text(d.get("stopped"))
        self.end_round(d, f"stopped by OutRig: {stopped}" if stopped else "completed", [])

    def on_model_round_failed(self, d: dict) -> None:
        self.end_round(d, "failed", [Part("error", text(d.get("error")), True)])

    def on_model_round_dropped(self, d: dict) -> None:
        self.end_round(d, "dropped", [])

    def on_model_round_usage(self, d: dict) -> None:
        """A descendant's spend, counted apart because it was not available when its round's own
        total was read: ordinarily that is because the round had already closed, but the ledger
        guards its own state with a lock the event bus does not share, so a descendant can report
        up after its round's close in real time and still have this reach the log first. Either
        way the round -- open or already closed -- is found by its number in this subject's own
        blocks, which hold it from `begin` on, and the spend is added rather than assumed to
        replace anything: `close` adds its own event's `total` and `descendants` the same way, so
        whichever of the two is read first, neither is lost to the other."""
        label = text(d.get("round"))
        block = next((b for b in reversed(self.section().blocks) if b.round == label), None)
        usage = reported(d.get("usage"))
        if block is not None:
            block.total = summed([u for u in (block.total, usage) if u is not None])
            block.descendants = [*block.descendants, *seq(d.get("attempts"))]
        summary = f"usage from a descendant of round {label}, counted apart"
        if usage is not None:
            summary += f": {usage_summary(d.get('usage'))}"
        self.add(summary, href=link(block.anchor) if block is not None else "")

    def on_agent_round_retry(self, d: dict) -> None:
        action = "decide from outstanding work" if d.get("after_work") else "reopen with the same opening"
        summary = (
            f"round {text(d.get('round'))} failed; wait {seconds(d.get('delay'))}, then {action}"
        )
        attempt = d.get("attempt_id")
        if attempt is not None:
            summary += f" (failed request {text(attempt)})"
        self.add(summary, parts=[Part("error", text(d.get("error")), True)])

    def on_model_retry(self, d: dict) -> None:
        summary = (
            f"{text(d.get('model'))}: retry {text(d.get('attempt'))} after "
            f"{seconds(d.get('delay'))}"
        )
        self.add(summary, parts=[Part("error", text(d.get("error")), True)])

    def on_model_attempt(self, d: dict) -> None:
        failed = d.get("error") is not None
        summary = (
            f"{'failed: ' if failed else ''}"
            f"request {text(d.get('attempt_id'))} of call {text(d.get('call_id'))}: "
            f"{text(d.get('model'))} ({text(d.get('identifier'))}), max tokens "
            f"{text(d.get('max_tokens')) or 'none sent'}"
        )
        if d.get("finish_reason") is not None:
            summary += f" -- finish reason {text(d.get('finish_reason'))}"
        if d.get("usage") is None:
            summary += " -- no usage reported"
        else:
            summary += f" -- {usage_summary(d.get('usage'))}"
        parts = [Part("error", text(d.get("error")), True)] if failed else []
        self.add(summary, parts=parts)

    def on_model_usage_replaced(self, d: dict) -> None:
        self.add(
            f"request {text(d.get('attempt_id'))}'s usage, reported late: "
            f"{usage_summary(d.get('usage'))}"
        )

    def on_model_usage_refused(self, d: dict) -> None:
        self.add(
            f"a late usage for request {text(d.get('attempt_id'))} refused: "
            f"{text(d.get('reason'))}"
        )

    def on_model_failover(self, d: dict) -> None:
        summary = f"{text(d.get('from'))} -> {text(d.get('to'))}"
        if d.get("class") is not None:
            summary += f" ({text(d.get('class'))})"
        self.add(summary, parts=[Part("error", text(d.get("error")), True)])

    def on_model_selection_moved(self, d: dict) -> None:
        self.add(
            f"{text(d.get('alias'))}: calls now start at {text(d.get('to'))}, not "
            f"{text(d.get('from'))} ({text(d.get('class'))}, call {text(d.get('call_id'))})"
        )

    def on_model_selection_restored(self, d: dict) -> None:
        member = d.get("member")
        if member is None:
            how = "kept, not applied"
        elif d.get("fallback"):
            how = f"no member has that name; calls start at {text(member)}"
        else:
            how = f"calls start at {text(member)}"
        alias = d.get("alias")
        on = f"{text(alias)}: " if alias is not None else ""
        order = [text(name) for name in seq(d.get("order"))]
        self.add(
            f"{on}saved {text(d.get('requested'))}: {how}",
            parts=[Part("order", ", ".join(order))] if order else [],
        )

    def on_model_withheld(self, d: dict) -> None:
        self.add(
            f"{text(d.get('model'))} refused call {text(d.get('call_id'))} for what it carried "
            f"(finish reason {text(d.get('finish_reason'))}); sent again with a note in place "
            f"of turn {text(d.get('turn'))}'s results"
        )

    def on_model_call(self, d: dict) -> None:
        block = self.within(d.get("round"))
        # A missing commit must not leave this response's ids available to the next one.
        block.sources.clear()
        block.calls += 1
        budget = obj(d.get("budget"))
        estimate = num(d.get("estimate"))
        if estimate is not None and (block.estimate is None or estimate > block.estimate):
            block.estimate = estimate
        window = tokens(budget.get("window"))
        block.window = window + WINDOW_SOURCES.get(text(budget.get("window_source")), "")
        summary = (
            f"call {text(d.get('call'))} to {text(budget.get('model'))}: "
            f"about {tokens(estimate)} tokens, window {block.window}, "
            f"{tokens(budget.get('reserve'))} reserved for the reply"
        )
        manifest = [
            f"carried: {turn_list(d.get('carried')) or 'nothing'}",
            f"evicted: {turn_list(d.get('evicted')) or 'nothing'}",
            *(
                [f"withheld so the roles alternate: {turn_list(w)}"]
                if (w := d.get("withheld"))
                else []
            ),
            *(
                [f"cut to {tokens(cut)} tokens, which later calls grow from"]
                if (cut := d.get("cut")) is not None
                else []
            ),
            f"window source: {text(budget.get('window_source'))}",
            f"overhead: {tokens(budget.get('overhead'))} tokens",
            *(
                [f"estimate scale: {scale:g}x"]
                if (scale := num(budget.get("estimate_scale"))) is not None and scale > 1
                else []
            ),
            f"role alternation: {text(budget.get('role_alternation'))}",
        ] + [
            f"left out of turn {text(part.get('turn'))}: part {text(part.get('part'))} of message "
            f"{text(part.get('message'))}, "
            + LEFT_OUT.get(text(part.get("reason")), "which this model's provider cannot take")
            for part in objs(d.get("left_out"))
        ] + [
            f"{text(a.get('role'))} follows itself at "
            + (f"turn {text(a['turn'])}" if a.get("turn") is not None else "the opening")
            for a in objs(d.get("adjacent"))
        ] + [
            f"turn {text(r.get('turn'))}'s results, which a provider refused, sent as: "
            f"{text(r.get('notice'))}"
            for r in objs(d.get("refused"))
        ]
        parts = [Part("what it carried", "\n".join(manifest))]
        # Also the first thing the round's first turn holds, so folded away here; this is the
        # one place to read it when the round commits no turn.
        if d.get("opening") is not None:
            for opening in turn_parts([d.get("opening")], lambda _: None):
                opening.open, opening.label = False, "the round's opening"
                parts.append(opening)
        self.add(summary, parts=parts)

    def on_turn_committed(self, d: dict) -> None:
        summary = f"turn {text(d.get('turn'))} of round {text(d.get('round'))}"
        if d.get("incomplete") is True:
            summary += ", ended while its calls ran"
        parts = turn_parts(d.get("messages"), self.claim)
        # Unmatched submissions belong to this turn, even if the next model.call is lost.
        self.here().sources.clear()
        self.add(summary, anchor=anchor("turn", d.get("turn")), parts=parts)

    def submission(self, d: dict) -> Exec:
        x = self.exec(d.get("execid"))
        source = d.get("source")
        x.source = text(source)
        x.submitted = self.here().title
        if source is not None:
            self.here().sources.append((d.get("call"), x.source, x))
        return x

    def on_exec_submitted(self, d: dict) -> None:
        x = self.submission(d)
        self.add(f"exec {x.id}: {first_line(x.source)}", href=link(x.anchor),
                 parts=[Part("tool call", text(d.get("call")))] if d.get("call") is not None else [])

    def on_exec_refused(self, d: dict) -> None:
        x = self.submission(d)
        x.status = "refused"
        parts = [Part("tool call", text(d.get("call")))] if d.get("call") is not None else []
        if d.get("holder") is None:
            x.error = f"Not run: the session was closed to new work ({text(d.get('reason'))})."
            self.add(f"exec {x.id}: the session was closed to new work",
                     href=link(x.anchor), parts=parts)
            return
        holder = self.exec(d.get("holder"))
        # The reason says only that an execution held the interpreter, which this names.
        d.leave("reason")
        x.error = f"Not run: exec {holder.id} held the interpreter."
        self.add(f"exec {x.id}: exec {holder.id} held the interpreter",
                 href=link(x.anchor), parts=parts)

    def retire_waits(self, why: str, of: Exec | None = None) -> None:
        """The waits still open ended, recorded or not: those of execution `of`, or every one."""
        for k, (waiting, items) in list(self.open_waits.items()):
            if of is None or waiting is of:
                for item in items:
                    item.summary += f" (no end recorded before {why})"
                del self.open_waits[k]

    def on_exec_completed(self, d: dict) -> None:
        x = self.exec(d.get("execid"))
        self.retire_waits("the execution ended", x)
        x.status = text(d.get("status"))
        x.duration = seconds(d.get("duration"))
        x.output = text(d.get("output"))
        x.dropped = num(d.get("dropped"))
        x.error = text(d.get("error"))
        x.ended = self.here().title
        for b in objs(d.get("background")):
            # No id: what an agent's construction wrote, which no execution ran.
            earlier = None if b.get("id") is None else self.exec(b.get("id"))
            label = ("output the agent's construction wrote" if earlier is None
                     else f"output exec {earlier.id} wrote after it ended")
            label += " (as the agent's code reported)"
            if num(b.get("dropped")):
                label += f" ({tokens(b.get('dropped'))} bytes past the bound not recorded)"
            x.background.append(Part(label, text(b.get("output")), True))
            if earlier is not None:
                summary = (f"wrote more output, recorded with exec {x.id} "
                           "(as the agent's code reported)")
                earlier.notes.append(Item(
                    self.time, "background", summary,
                    record_ids=[self.record_id] if self.record_id else [], href=link(x.anchor),
                ))
        summary = f"exec {x.id}: {x.status} in {x.duration}"
        if x.submitted and x.submitted != x.ended:
            summary += f", submitted in {x.submitted}"
        elif not x.submitted:
            summary += ", with no submission recorded"
        self.add(summary, href=link(x.anchor))

    def on_memory_exhausted(self, d: dict) -> None:
        self.note(d, "raised MemoryError at the memory ceiling")

    def on_exec_cancel_sent(self, d: dict) -> None:
        self.note(d, "cancel sent")

    def on_exec_interrupt_sent(self, d: dict) -> None:
        why = "it kept a CPU busy" if d.get("runaway") is True else "a Ctrl-C"
        self.note(d, f"interrupt sent, for {why}")

    def on_exec_probe_failed(self, d: dict) -> None:
        self.note(d, f"liveness check failed: {text(d.get('verdict'))}")

    def on_exec_abandoned(self, d: dict) -> None:
        self.note(d, f"OutRig stopped waiting for it ({text(d.get('why'))})")

    def on_inventory_observed(self, d: dict) -> None:
        names = [f"{text(n.get('name'))}: {text(n.get('type'))}" for n in objs(d.get("names"))]
        if num(d.get("more")):
            names.append(f"... and {tokens(d.get('more'))} more")
        summary = f"its namespace held {tokens(d.get('total'))} name(s)"
        self.note(d, summary, [Part("names", "\n".join(names))])

    def on_exec_wait_started(self, d: dict) -> None:
        on, more = objs(d.get("on")), num(d.get("more")) or 0
        return_when = text(d.get("return_when"))
        first = "the first of " if return_when == "FIRST_COMPLETED" and len(on) + more > 1 else ""
        summary = f"awaiting {first}{awaited_names(on, more)}"
        if return_when not in ("", "ALL_COMPLETED", "FIRST_COMPLETED"):
            summary += f" ({return_when})"
        if d.get("timeout") is not None:
            summary += f", for up to {seconds(d.get('timeout'))}"
        parts = [Part("awaiting", "\n".join(awaited_lines(on)))] if on else []
        x = self.exec(d.get("execid"))
        self.note(d, summary, parts)
        rows = [x.notes[-1]] + ([self.last] if self.last is not None else [])
        self.open_waits[(self.subject, key(d.get("wait")))] = (x, rows)

    def on_exec_wait_ended(self, d: dict) -> None:
        self.open_waits.pop((self.subject, key(d.get("wait"))), None)
        how, done = text(d.get("how")), objs(d.get("done"))
        channels = [text(c) for c in seq(d.get("channels"))]
        error = text(d.get("error"))
        said = {
            "returned": "over",
            "timeout": "timed out",
            "message": "ended by a message",
            "raised": "ended by an exception",
        }.get(how, f"ended ({how})")
        details = []
        if done:
            details.append(f"{awaited_names(done, 0)} done")
        if channels:
            details.append("message(s) waiting on " + ", ".join(channels))
        if error:
            details.append(error)
        summary = f"wait {said} after {seconds(d.get('duration'))}"
        if details:
            summary += ": " + "; ".join(details)
        self.note(d, summary, [Part("done", "\n".join(awaited_lines(done)))] if done else [])

    def on_tool_result_truncated(self, d: dict) -> None:
        self.note(
            d,
            f"result cut from {tokens(d.get('size'))} bytes to {tokens(d.get('kept'))} "
            f"(limit {tokens(d.get('max'))})",
        )

    def on_context_promoted(self, d: dict) -> None:
        self.add("turns " + ", ".join(text(t) for t in seq(d.get("turns"))))

    on_context_demoted = on_context_promoted

    def on_output_unattributed(self, d: dict) -> None:
        # A run of them is one row: a child process outside any execution can write thousands.
        items = self.here().items
        if items and items[-1].kind == self.kind:
            row = items[-1]
            if self.record_id:
                row.record_ids.append(self.record_id)
            row.parts.append(Part("text", text(d.get("text")), True))
            row.summary = f"{len(row.parts)} lines no execution can be billed for"
            return
        self.add(
            "a line no execution can be billed for", parts=[Part("text", text(d.get("text")), True)]
        )

    def on_interpreter_diagnostic(self, d: dict) -> None:
        self.add("", parts=[Part("text", text(d.get("text")), True)])

    def on_interpreter_exited(self, d: dict) -> None:
        # Every agent's code ran in it, so nothing waits any longer, told of or not.
        self.retire_waits("the interpreter exited")
        # One the session's shutdown stopped is expected; any other is the interpreter dying.
        if d.get("expected") is not True:
            self.health.append(
                "The interpreter exited while the session ran; the timeline has its cause."
            )
        self.add("", parts=[Part("cause", text(d.get("cause")), True)])

    def on_message_sent(self, d: dict) -> None:
        m = self.message(d.get("message"), d)
        m.body = text(d.get("body"))
        m.sent = f"{self.time}, {self.here().title}"
        # Who the far end says sent it, when that is not the end itself: an external channel's.
        sender = d.get("sender")
        said = f" (from {text(sender)})" if sender is not None and text(sender) != m.sender else ""
        summary = (
            f"message {m.id}: {m.sender}{said} -> {m.to} on {m.channel}: {first_line(m.body)}"
        )
        self.add(summary, href=link(m.anchor))

    def settle(self, d: dict, outcome: str) -> None:
        m = self.message(d.get("message"), d)
        m.outcome = outcome
        m.outcome_at = f"{self.time}, {self.here().title}"
        self.add(f"message {m.id}: {outcome}", href=link(m.anchor))

    def on_message_received(self, d: dict) -> None:
        self.settle(d, f"taken by {text(d.get('to'))}")
        execid = d.get("execid")
        if execid is not None:
            x = self.exec(execid)
            self.last.parts.append(Part(
                f"exec {x.id} (as the agent's code reported)", href=link(x.anchor),
            ))

    def on_message_refused(self, d: dict) -> None:
        self.settle(d, f"refused: {text(d.get('reason'))}")

    def on_channel_attached(self, d: dict) -> None:
        direction = d.get("direction")
        if direction == "inbound":
            # What its requests are sent by is the backend's identity, which no section holds.
            self.inbound.add((self.subject, text(d.get("channel"))))
        kind = text(d.get("kind")) + (f" ({text(direction)})" if direction is not None else "")
        self.add(
            f"channel {text(d.get('channel'))} attached: a {kind} channel receiving "
            f"{text(d.get('receives'))} and sending {text(d.get('sends'))}, {text(d.get('bound'))} "
            f"open at most, arrivals {text(d.get('wake'))}"
        )

    def on_channel_consumed(self, d: dict) -> None:
        m = self.message(d.get("delivery"), d)
        self.add(
            f"message {m.id}: the backend of {text(d.get('channel'))} recorded item "
            f"{text(d.get('item'))} as received",
            href=link(m.anchor),
        )

    def on_channel_closed(self, d: dict) -> None:
        self.add(f"channel {text(d.get('channel'))} closed: {text(d.get('reason'))}")

    def on_channel_request_sent(self, d: dict) -> None:
        req = self.request(d.get("request"))
        req.sender = self.label(self.subject)
        req.child = "backend"
        req.channel = text(d.get("channel"))
        req.body = text(d.get("body"))
        item = d.get("item")
        self.request_items[key(item)] = req
        self.add(
            f"request {req.id} sent to the backend of {req.channel} as item "
            f"{text(item)}: {first_line(req.body)}",
            href=link(req.anchor),
        )

    def on_channel_request_ended(self, d: dict) -> None:
        req = self.request(d.get("request"))
        self.request_outcome(req, d.get("outcome"))
        reason = d.get("reason")
        if reason is not None:
            req.value = text(reason)
        self.add(
            f"request {req.id} on {text(d.get('channel'))}: {text(d.get('outcome'))}"
            + (f": {first_line(text(reason))}" if reason is not None else ""),
            href=link(req.anchor),
        )

    def on_channel_request_refused(self, d: dict) -> None:
        req = self.request(d.get("request"))
        self.add(
            f"request {req.id} on {text(d.get('channel'))}: the owner's settle refused, it had "
            f"ended {text(d.get('ended'))}",
            href=link(req.anchor),
        )

    def on_channel_settled(self, d: dict) -> None:
        req = self.request(d.get("request"))
        item = d.get("item")
        # A refused answer's notice, or the end's: the backend is told of both.
        what = "a refused answer to it" if d.get("refused") is True else "its end"
        self.add(
            f"request {req.id}: the backend of {text(d.get('channel'))} recorded {what}"
            + (f" (item {text(item)})" if item is not None else ""),
            href=link(req.anchor),
        )

    def on_channel_item_outcome(self, d: dict) -> None:
        outcome = f"{text(d.get('outcome'))} at the backend{backend_why(d)}"
        req = self.request_items.get(key(d.get("item")))
        if req is not None:
            req.sent = outcome
            self.add(
                f"request {req.id} on {text(d.get('channel'))}: its send {outcome}",
                href=link(req.anchor),
            )
            return
        self.item_outcome(d, outcome)

    def on_channel_item_resolved(self, d: dict) -> None:
        # Asked after an uncertain outcome: what the backend said is the item's outcome now.
        operation = text(d.get("operation"))
        outcome = f"{text(d.get('answer'))} at the backend, its {operation} resolved"
        outcome += backend_why(d)
        if d.get("request") is not None:
            req = self.request(d.get("request"))
            if operation == "send":
                req.sent = outcome
            self.add(
                f"request {req.id} on {text(d.get('channel'))}: {outcome}",
                href=link(req.anchor),
            )
            return
        self.item_outcome(d, outcome)

    def item_outcome(self, d: dict, outcome: str) -> None:
        """What became of the message an agent sent as `d`'s item, at the backend."""
        m = self.message(d.get("item"), d)
        m.outcome = outcome
        m.outcome_at = f"{self.time}, {self.here().title}"
        self.add(f"message {m.id}: {m.outcome}", href=link(m.anchor))

    # -- the end ------------------------------------------------------------

    def finish(self, records: list[dict]) -> None:
        """Close what the record left open, and say what about it as a whole is wrong."""
        for subject, sec in list(self.sections.items()):
            if sec.open is not None:
                self.close("unfinished: the record ends inside it", subject=subject)
        all_blocks = [b for sec in self.sections.values() for b in sec.blocks]
        for item in (i for b in all_blocks for i in b.items if i.kind == "output.unattributed"):
            item.parts = [Part("text", "\n".join(p.body for p in item.parts), True)]
        for x, items in self.open_waits.values():
            for item in items:
                item.summary += " (still waiting at the end of the record)"
            item = items[0]
            self.waiting.setdefault(x.subject, []).append(
                Item(
                    item.time, item.kind, f"exec {x.id}: {item.summary}",
                    record_ids=item.record_ids.copy(), href=link(x.anchor),
                )
            )
        self.open_waits.clear()
        if not any(r.get("type") == PREFIX + "session.producer" for r in records):
            self.health.append(
                "No producer record: older OutRig recordings did not name their producer. "
                "The producer and payload schema versions are not known."
            )
        if not records:
            self.health.append(
                "The event log is empty: nothing was recorded. "
                "This does not show whether an agent started."
            )
            return
        ids = [decimal(r.get("id")) for r in records]
        if None in ids:
            self.health.append("Some records' ids are not numbers, so gaps cannot be checked.")
        elif gaps := id_gaps(ids):
            shown = ", ".join(str(a) if a == b else f"{a}-{b}" for a, b in gaps[:10])
            self.health.append(
                f"{sum(b - a + 1 for a, b in gaps)} id(s) missing "
                f"({shown}{', ...' if len(gaps) > 10 else ''}): those events were published and "
                "never written -- the log fell behind or could not write them, and the shutdown "
                "report counted them."
            )
        types = [text(r.get("type")) for r in records]
        last = obj(records[-1].get("data"))
        if types[-1] != PREFIX + "session.state" or last.get("state") != "reported":
            self.health.append(
                "The record does not end with the shutdown report: the session is still "
                "running, or it ended without being shut down."
            )
        starts = Counter(
            text(r.get("subject")) for r, t in zip(records, types) if t == PREFIX + "agent.started"
        )
        if (started := max(starts.values(), default=0)) > 1:
            self.health.append(f"The record holds {started} starts of one agent: logs were joined.")
        if len(sources := {text(r.get("source")) for r in records}) > 1:
            self.health.append(f"The records name {len(sources)} sessions as their source.")
        if versions := {text(r.get("specversion")) for r in records} - {"1.0"}:
            self.health.append(f"Records have specversion {', '.join(sorted(versions))}.")
        self.facts["recorded as"] = ", ".join(sorted(sources))


def id_gaps(ids: list[int]) -> list[tuple[int, int]]:
    """The runs of ids from 1 up that `ids` does not hold, first and last of each."""
    gaps, expected = [], 1
    for n in sorted(set(ids)):
        if n > expected:
            gaps.append((expected, n - 1))
        expected = max(expected, n + 1)
    return gaps


# What `model.call`'s `left_out` and `history.imported`'s `omitted` give as a reason, said.
LEFT_OUT = {
    "unsigned": "reasoning no signature or ciphertext of this model's provider vouches for",
    "stale": "thinking a change before it made stale",
    "other-provider": "what a model of another provider style wrote",
    "other-model": "what another model wrote",
    "other-vendor": "what this model wrote through another provider",
    "other-row": "reasoning another model row's account encrypted",
    "other-session": "reasoning an earlier session encrypted",
    "not-replayed": "a provider item its provider does not take back",
    "unknown-kind": "a part this OutRig does not know",
    "unknown-origin": "reasoning whose writer is not known",
}


def items(message: dict) -> object:
    """A message's parts: OutRig's own `parts`, or, in a log written before OutRig had a form
    of its own, rig's `content`."""
    return message.get("parts", message.get("content"))


def turn_parts(messages: object, claim) -> list[Part]:
    """A turn's messages, in OutRig's own form: tagged by `role`, and each part by `type`. A log
    written before that holds rig's JSON, which this reads too: as of rig 0.45 each item tagged
    by `type`, and before it assistant items untagged, told apart by their fields."""
    # Results follow the assistant message. Read them first: a rejected call submitted no
    # source, and must not consume an execution belonging to a sibling with the same source.
    results = {
        key(item.get("call")): item
        for message in objs(messages)
        if message.get("role") == "user"
        for item in objs(items(message))
        if item.get("type") in ("tool_result", "toolresult") and item.get("call") is not None
    }
    parts: list[Part] = []
    for message in objs(messages):
        role = text(message.get("role"))
        content = items(message)
        if role == "system" and isinstance(content, list):
            parts.append(Part(role, "\n".join(text(obj(c).get("text")) for c in content), True))
            continue
        if role == "system" or not isinstance(content, list):
            parts.append(Part(role or "message", text(content), True))
            continue
        for item in content:
            item = obj(item)
            if role == "user":
                parts.append(user_part(item))
            elif role == "assistant":
                parts.append(assistant_part(item, claim, results.get(key(item.get("id")))))
            else:
                parts.append(Part(role or "message", text(item)))
    return parts


def user_part(item: dict) -> Part:
    kind = text(item.get("type"))
    if kind == "text":
        return Part("sent to the model", text(item.get("text")), True)
    if kind in ("tool_result", "toolresult"):
        body = "\n".join(result_block(obj(c)) for c in seq(item.get("content")))
        return Part("the tool result the model read", body)
    return Part(kind or "user content", text(item))


def result_block(block: dict) -> str:
    """One block of a tool result: its text, structured JSON as text, or its kind."""
    kind = text(block.get("type"))
    if kind == "text":
        return text(block.get("text"))
    if kind == "json":
        return json.dumps(block.get("value"), ensure_ascii=False)
    return f"[{kind}]"


def assistant_part(item: dict, claim, result: dict | None = None) -> Part:
    kind = text(item.get("type"))
    if kind in ("tool_call", "toolcall") or "function" in item:
        # OutRig's own form names the call's tool and arguments on the part, rig's in `function`.
        function = (
            {"name": item.get("name"), "arguments": item.get("arguments")}
            if kind == "tool_call"
            else obj(item.get("function"))
        )
        arguments = function.get("arguments")
        if isinstance(arguments, str):
            with contextlib.suppress(ValueError, RecursionError):
                arguments = json.loads(arguments)
        source = obj(arguments).get("source")
        if isinstance(source, str):
            # Code that ran returns a successful tool result, even if Python raised. Older
            # logs have no error flag, and keep the source-only matching they used before.
            rejected = obj(result).get("error") is True or obj(result).get("is_error") is True
            matched = claim(source, item.get("id"), allow_source=not rejected)
            if matched is not None:
                return matched
            if rejected:
                name = text(function.get("name"))
                body = "\n".join(result_block(c) for c in objs(result.get("content")))
                return Part(f"{name}, rejected before submission", body, True)
            name = text(function.get("name"))
            return Part(f"{name}, with no submission of this source recorded", source, True)
        return Part(f"call to {text(function.get('name'))}", text(arguments), True)
    if kind == "reasoning":
        body = text(item.get("text"))
        if not body and item.get("redacted"):
            body = "[reasoning the provider withheld]"
        return Part("reasoning", body)
    if kind == "text" or (not kind and isinstance(item.get("text"), str)):
        return Part("the model", text(item.get("text")), True)
    if kind == "image":
        return Part("an image the model produced", text(item.get("media_type")))
    if kind == "opaque" and "kind" in item:
        # OutRig's own: reasoning, typed by its provider style and kind, or a provider's item.
        sort = text(item.get("kind"))
        if sort.endswith("reasoning"):
            body = text(item.get("text"))
            if not body:
                withheld = sort == "redacted-reasoning"
                body = "[reasoning the provider withheld]" if withheld else f"[{sort}, unread]"
            return Part("reasoning", body)
        return Part("a provider item with no reading here", text(item.get("data")))
    if kind == "opaque":
        return Part("a provider item with no reading here", text(item.get("item")))
    if kind == "unsupported":
        return Part("content OutRig does not carry", text(item.get("what")))
    if isinstance(item.get("content"), list):
        body = []
        for block in objs(item["content"]):
            kind, inner = text(block.get("type")), block.get("content")
            if kind == "text":
                body.append(text(obj(inner).get("text")))
            elif kind == "summary":
                body.append(text(inner))
            else:
                body.append(f"[{kind} reasoning, not readable]")
        return Part("reasoning", "\n\n".join(body))
    return Part("assistant content", text(item))


def network_rows(records: list[dict]) -> list[list[str]]:
    """Each connection's cells, in `NETWORK_COLUMNS` order."""
    rows = []
    for r in records:
        ts = num(r.get("ts"))
        try:
            when = datetime.fromtimestamp(ts, UTC).isoformat(timespec="milliseconds") if ts else ""
        except (OverflowError, OSError, ValueError):
            when = text(r.get("ts"))
        host = text(r.get("outrig.host"))
        if host and r.get("outrig.host_source") is not None:
            host += f" ({text(r.get('outrig.host_source'))})"
        rows.append(
            [
                clock(when),
                host,
                f"{text(r.get('id.resp_h'))}:{text(r.get('id.resp_p'))}",
                f"{text(r.get('proto'))}/{text(r.get('service'))}",
                text(r.get("server_name")),
                text(r.get("outrig.action")),
                text(r.get("outrig.rule")),
                f"{tokens(r.get('orig_bytes'))} / {tokens(r.get('resp_bytes'))}",
                seconds(r.get("duration")),
            ]
        )
    return rows


# ---------------------------------------------------------------------------
# The page.


def agent_label(builder: Builder, subject: str) -> str:
    """How a round or a section names the agent it belongs to: `primary` for the main agent
    (`agent/primary`, or no subject at all) when the record has one, `session` for the same when
    it does not -- a session built with `no_primary` -- and the name its launch gave it
    otherwise."""
    if subject in MAIN:
        return "primary" if builder.has_primary else "session"
    return builder.label(subject) or "(no subject)"


def usage_text(usage: dict[str, int | float] | None) -> str:
    return "" if usage is None else f"{tokens(usage['input_tokens'])} in, {tokens(usage['output_tokens'])} out"


class CheckpointIndex:
    """Cache only checkpoint identities/roles, not notices or other sibling event contents.
    Each hosted reload stats the logs; changed, replaced and new logs are read again. A lock
    shares the cache across concurrent HTTP requests without duplicate scans or partial entries.
    """

    def __init__(self) -> None:
        self.entries: dict[Path, tuple[tuple[int, ...], list[tuple[str, str]]]] = {}
        self.lock = threading.Lock()

    @staticmethod
    def stamp(path: Path) -> tuple[int, ...]:
        st = path.stat()
        return st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns

    def matches(self, directory: Path) -> list[tuple[Path, list[tuple[str, str]]]]:
        with self.lock:
            return self.scan(directory)

    def scan(self, directory: Path) -> list[tuple[Path, list[tuple[str, str]]]]:
        matches = []
        retained = {}
        try:
            siblings = sorted(directory.absolute().parent.iterdir())
        except OSError:
            self.entries.clear()
            return matches
        for sibling in siblings:
            path = sibling / EVENTS
            try:
                if not sibling.is_dir() or sibling.samefile(directory) or not path.is_file():
                    continue
                stamp = self.stamp(path)
                cached = self.entries.get(path)
                if cached is not None and cached[0] == stamp:
                    found = cached[1]
                else:
                    records, _ = read_jsonl(path, kinds=(
                        PREFIX + "continuation.published", PREFIX + "continuation.resumed",
                    ))
                    found = []
                    for record in records:
                        data = obj(record.get("data"))
                        if record.get("type") == PREFIX + "continuation.published":
                            value, role = data.get("checkpoint"), "Publication recorded in"
                        else:
                            value = obj(data.get("outcome")).get("checkpoint")
                            role = "Resume recorded in"
                        target = checkpoint_anchor(value)
                        if target:
                            found.append((target, role))
                    found = list(dict.fromkeys(found))
                # If the writer changed the file during the read, use what was observed this
                # time but do not cache it. The next reload must read it again.
                if self.stamp(path) == stamp:
                    retained[path] = stamp, found
                matches.append((sibling, found))
            except OSError:
                # Do not keep cached matches for a deleted or newly unreadable log.
                continue
        self.entries = retained
        return matches


def report_checkpoints(path: Path) -> set[str]:
    """The checkpoint headings a generated report actually contains, read once per sibling.
    An old renderer's report, an unreadable report, or a stale one cannot supply a target."""
    try:
        if not path.is_file():
            return set()
        with path.open("rb") as f:
            return {
                match.decode("ascii") for line in f
                for match in re.findall(rb'<h3 id="(checkpoint-[a-f0-9]{64})">', line)
            }
    except OSError:
        return set()


def connect_checkpoints(
    directory: Path, checkpoints: dict[str, CheckpointView], output: Path | None,
    index: CheckpointIndex,
) -> None:
    """Find matching publication/resume records in sibling sessions, never paths from events.
    A hosted page describes the related reports but does not expose them over HTTP."""
    if not checkpoints:
        return
    for sibling, matches in index.matches(directory):
        relevant = [(target, role) for target, role in matches if target in checkpoints]
        if not relevant:
            continue
        report = sibling / REPORT
        anchors = report_checkpoints(report) if output is not None else set()
        for target, role in relevant:
            label = f"{role} {sibling.name}"
            if output is None:
                part = Part(
                    label, f"Related report: {report}; --host serves only this session.", open=True,
                )
            elif not report.is_file():
                part = Part(label, "report.html not generated; render this session first.", open=True)
            elif target not in anchors:
                part = Part(
                    label, "Checkpoint section unavailable in report.html; regenerate this report.",
                    open=True,
                )
            else:
                # Prefixing ./ prevents a colon or leading slash in a filename from making a
                # scheme or authority. Quote ?, #, %, backslashes and all markup characters.
                relative = Path(os.path.relpath(report, output.absolute().parent)).as_posix()
                href = "./" + quote_from_bytes(os.fsencode(relative), safe="/") + link(target)
                part = Part(label, href=href)
            checkpoints[target].links.append(part)


def build(
    directory: Path, *, output: Path | None = None, index: CheckpointIndex | None = None,
) -> dict:
    records, skipped = read_jsonl(directory / EVENTS)
    # Decided before the pass: a session-level event's section joins `agent/primary` only when
    # the record actually has one, the way `SessionBuilder::no_primary` says it might not.
    has_primary = any(text(r.get("subject")) == MAIN[0] for r in records)
    builder = Builder(has_primary)
    for record in records:
        builder.feed(record)
    builder.finish(records)
    connect_checkpoints(directory, builder.checkpoints, output, index or CheckpointIndex())

    for sec in builder.sections.values():
        sec.title = agent_label(builder, sec.subject)
    for block in builder.rounds:
        block.agent = agent_label(builder, block.subject)
        block.total_text = usage_text(block.total)
        block.descendants_text = (
            f"{len(block.descendants)} request(s)" if block.descendants else ""
        )

    session: dict = {}
    try:
        read = json.loads((directory / SESSION).read_text(encoding="utf-8"))
        if not isinstance(read, dict):
            raise ValueError("it is not a JSON object")
        session = read
    except FileNotFoundError:
        builder.health.append("There is no session.json.")
    # A `RecursionError` is how Python 3.12 and 3.13 refuse nesting too deep to parse.
    except (OSError, ValueError, RecursionError) as e:
        builder.health.append(f"session.json could not be read: {e}")
    container = text(session.get("container_name"))
    if container and builder.facts.get("container") and container != builder.facts["container"]:
        builder.health.append(
            f"session.json names the container {container}, and the agent ran in "
            f"{builder.facts['container']}."
        )

    network, network_skipped = None, []
    if (directory / NETWORK).is_file():
        records_, network_skipped = read_jsonl(directory / NETWORK)
        network = network_rows(records_)
    facts = {
        "session": text(session.get("id")),
        "started": text(session.get("started_at")),
        "ended": text(session.get("ended_at")),
        "exit code": text(session.get("exit_code")),
        "image": text(session.get("image_config_name")),
        "image tag": text(session.get("image_tag")),
        "working dir": text(session.get("working_dir")),
    } | builder.facts
    redacted_record = next(
        (r for r in records if obj(r.get("data")).get("redacted")), None
    )
    facts["event projection"] = (
        f"embedder (redacted fields recorded at id {text(redacted_record.get('id'))})"
        if redacted_record is not None
        else "operator / unspecified (no redacted fields recorded)"
    )

    rounds = builder.rounds
    session_row = Block(
        "",
        "session",
        calls=sum(r.calls for r in rounds),
        reported=sum(r.reported for r in rounds),
        usage=summed([r.usage for r in rounds if r.usage is not None]),
        peak=max((r.peak for r in rounds if r.peak is not None), default=None),
        estimate=max((r.estimate for r in rounds if r.estimate is not None), default=None),
    )
    agents: dict[str, list[Exec]] = {}
    for x in builder.execs.values():
        agents.setdefault(x.subject, []).append(x)
    return {
        "title": text(session.get("id")) or directory.name,
        "facts": {k: v for k, v in facts.items() if v},
        "instructions": builder.instructions,
        "health": builder.health,
        "skipped": skipped,
        "rounds": rounds,
        "session_row": session_row,
        "sections": list(builder.sections.values()),
        "continuation": builder.continuation,
        "checkpoints": list(builder.checkpoints.values()),
        "agents": agents,
        "waiting": builder.waiting,
        "messages": list(builder.messages.values()),
        "requests": list(builder.requests.values()),
        "network": network,
        "network_skipped": network_skipped,
        "events": len(records),
        # An event's agent is said on its row only when there is more than one to tell apart.
        "many_agents": len(builder.agents) > 1,
    }


def render(page: dict) -> str:
    # Autoescaping is off unless asked for. Every value below is hostile-shaped text.
    env = Environment(
        autoescape=True, undefined=StrictUndefined, trim_blocks=True, lstrip_blocks=True
    )
    env.filters["tokens"] = tokens
    env.filters["usage_text"] = usage_text
    env.globals.update(
        USAGE=USAGE,
        TOKEN_COLUMNS=TOKEN_COLUMNS,
        MESSAGE_COLUMNS=MESSAGE_COLUMNS,
        REQUEST_COLUMNS=REQUEST_COLUMNS,
        NETWORK_COLUMNS=NETWORK_COLUMNS,
    )
    return env.from_string(TEMPLATE).render(**page)


def write_private(path: Path, page: str) -> None:
    """Write `page` to `path`, owner-only, whatever was there: a fresh file replaces it, so an
    existing file's wider mode does not survive and a symlink there is replaced, not followed."""
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8", errors="replace") as f:
            f.write(page)
        os.replace(tmp, path)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp)
        raise


def fail(message: str) -> int:
    print(f"render-session: {message}", file=sys.stderr)
    return 1


# ---------------------------------------------------------------------------
# Serving. `--host` hands the page out over HTTP, built again for each request,
# so a reload follows a session still being written.


@dataclass(frozen=True)
class Address:
    """Where to bind: a host as typed -- a literal or a name -- and a port, 0 for one the kernel
    picks."""

    host: str
    port: int

    def url(self) -> str:
        """How to reach it, with an IPv6 literal bracketed as a URL wants it."""
        host = f"[{self.host}]" if ":" in self.host else self.host
        return f"http://{host}:{self.port}/"


def split_address(value: str) -> tuple[str, str]:
    """`--host`'s argument as a host and a port, either of which can be empty: `HOST:PORT`,
    `:PORT`, a bare `PORT`, a bare `HOST`, and an IPv6 literal bracketed -- `[::1]:9090` -- or,
    bare when it carries no port."""
    if value.startswith("["):
        host, closed, rest = value[1:].partition("]")
        if not closed or (rest and not rest.startswith(":")):
            raise argparse.ArgumentTypeError(f"{value}: expected [IPV6]:PORT")
        return host, rest[1:]
    if value.count(":") > 1:  # An unbracketed IPv6 literal, which leaves no room for a port.
        return value, ""
    host, _, port = value.partition(":")
    return ("", host) if port == "" and host.isdigit() else (host, port)


def address(value: str) -> Address:
    """`--host`'s argument as `argparse` takes it. A host left out is the loopback, since the
    page holds what the session's log holds; a port left out is 0, which the kernel picks. What
    does not parse raises `ArgumentTypeError`, which argparse reports as the usage error it
    is."""
    value = value.strip()
    if "/" in value:
        # `--host <session>`: argparse gives an optional argument the word after it, so the
        # session was taken for an address. No host holds a slash, so this is always that.
        raise argparse.ArgumentTypeError(
            f"{value} is a path, not an address; --host takes [HOST][:PORT], and the session "
            "goes before it: render-session.py <session> --host"
        )
    host, port = split_address(value)
    if port and not (port.isdigit() and int(port) <= 65535):
        raise argparse.ArgumentTypeError(f"{value}: {port} is not a port")
    # Brackets, and a host holding a colon without them, are IPv6 and nothing else; a host
    # without one is left as typed, for `getaddrinfo` to resolve or refuse.
    if (value.startswith("[") or ":" in host) and not valid_ipv6(host):
        raise argparse.ArgumentTypeError(f"{value}: {host} is not an IPv6 address")
    return Address(host or "127.0.0.1", int(port or 0))


def valid_ipv6(host: str) -> bool:
    """Whether `host` is an IPv6 literal -- `::1`, not `127.0.0.1` and not a name."""
    try:
        return ipaddress.ip_address(host).version == 6
    except ValueError:
        return False


def reachable_elsewhere(host: str) -> bool:
    """Whether what was bound can be reached from another machine: any address that is not a
    loopback one. A host that is not a literal is taken as wider rather than narrower."""
    try:
        return not ipaddress.ip_address(host).is_loopback
    except ValueError:
        return True


def handler(directory: Path) -> type[BaseHTTPRequestHandler]:
    """A handler answering `/` with `directory` built and rendered again, and anything else with
    404. Nothing from the request reaches the page: not the path, not a header, not a query."""

    index = CheckpointIndex()

    class Handler(BaseHTTPRequestHandler):
        server_version = "render-session"
        sys_version = ""
        protocol_version = "HTTP/1.1"

        def respond(self, status: int, body: bytes, kind: str) -> None:
            self.send_response(status)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Content-Security-Policy", CSP)
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            # The record is still being written, so a cached page is a stale one.
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def answer(self) -> None:
            if self.path.partition("?")[0] not in ("/", "/index.html"):
                self.respond(404, b"nothing here; the session is at /\n", TEXT)
                return
            try:
                page = render(build(directory, index=index)).encode()
            except Exception as e:  # noqa: BLE001 - one bad render ends the request, not the run
                self.log_error("rendering %s: %s", directory, e)
                self.respond(500, b"the session could not be rendered; see the terminal\n", TEXT)
                return
            self.respond(200, page, "text/html; charset=utf-8")

        do_GET = answer
        do_HEAD = answer

    return Handler


def serve(directory: Path, where: Address) -> int:
    """Serve `directory`'s page at `where` until Ctrl-C, printing first the URL that was bound --
    the port the kernel gave, not the 0 that asked for it, so `:0` names itself."""
    try:
        # The first answer, which is what a client connecting to the same host would reach
        # first; a name with both an IPv6 and an IPv4 address is bound on one of them, and
        # `--host` takes a literal when it has to be the other.
        family, _, _, _, sockaddr = socket.getaddrinfo(
            where.host, where.port, type=socket.SOCK_STREAM
        )[0]
    except OSError as e:
        return fail(f"{where.host} is not an address to bind: {e}")

    class Server(ThreadingHTTPServer):
        # Threaded so that one browser holding a keep-alive connection open does not keep the
        # next request waiting; the threads are daemons, which `ThreadingHTTPServer` sets.
        address_family = family

        def server_bind(self) -> None:
            # `HTTPServer`'s looks the bound address's name up, which is a reverse DNS query for
            # a name nothing here shows. `TCPServer`'s binds and stops.
            socketserver.TCPServer.server_bind(self)
            self.server_name, self.server_port = self.server_address[:2]

    try:
        server = Server(sockaddr, handler(directory))
    except OSError as e:
        return fail(f"binding {where.host}:{where.port}: {e}")
    with server:
        bound = Address(*server.server_address[:2])
        print(bound.url(), flush=True)
        if reachable_elsewhere(bound.host):
            print(
                f"render-session: {bound.host} is reachable from other machines, and the page "
                "holds what the log holds -- source, output, and message bodies",
                file=sys.stderr,
            )
        print(f"render-session: serving {directory}; Ctrl-C to stop", file=sys.stderr)
        with contextlib.suppress(KeyboardInterrupt):
            server.serve_forever()
    return 0


def session_root() -> Path:
    """Where sessions live, decided as `outrig` decides it: the `session-root` key of the repo
    config -- the nearest `.agents/outrig/config.toml` at or above the working directory -- else
    of the global config, else the platform's data directory. A config file that is there but
    cannot be read, or whose `session-root` is not a string, raises `ValueError` naming it."""
    cwd = Path.cwd()
    repo = next(filter(Path.is_file, (d / REPO_CONFIG for d in (cwd, *cwd.parents))), None)
    xdg = os.environ.get("XDG_CONFIG_HOME")
    user = (Path(xdg) / "outrig" if xdg else Path.home() / ".outrig") / "config.toml"
    for config in filter(Path.exists, [repo, user] if repo else [user]):
        try:
            root = tomllib.loads(config.read_text(encoding="utf-8")).get("session-root")
        except (OSError, ValueError) as e:
            raise ValueError(f"reading {config}: {e}") from e
        if isinstance(root, str):
            return Path(root)
        if root is not None:
            raise ValueError(f"reading {config}: session-root is not a string")
    if sys.platform == "darwin":
        return Path.home() / "Library" / "Application Support" / "outrig" / "sessions"
    if sys.platform == "win32":
        base = Path(os.environ.get("APPDATA") or Path.home() / "AppData" / "Roaming")
        return base / "outrig" / "data" / "sessions"
    data = os.environ.get("XDG_DATA_HOME")
    return (Path(data) if data else Path.home() / ".local" / "share") / "outrig" / "sessions"


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument(
        "session",
        help="a session directory, or a session id -- or enough of one to name a single "
        "session -- looked up under the session root",
    )
    parser.add_argument(
        "--session-root",
        type=Path,
        help="where sessions live (default: as outrig decides it, from the session-root key of "
        "the repo or global config, else <XDG_DATA_HOME>/outrig/sessions)",
    )
    parser.add_argument(
        "--out", type=Path, help=f"where to write the page (default: <session>/{REPORT})"
    )
    parser.add_argument(
        "--host",
        type=address,
        nargs="?",
        const=DEFAULT_ADDRESS,
        metavar="ADDRESS",
        help="serve the page until Ctrl-C instead of writing it, and print the URL bound: "
        f"[HOST][:PORT], default {DEFAULT_ADDRESS}, a host left out meaning the loopback and "
        "port 0 one the kernel picks (with --out, the page is written as well)",
    )
    args = parser.parse_args(argv)

    session: str = args.session
    directory = Path(session)
    if not directory.is_dir():
        if directory.name == EVENTS.name and directory.is_file():
            return fail(
                f"pass the session directory, {directory.parent.parent}, not the log itself"
            )
        if any(sep in session for sep in (os.sep, os.altsep) if sep):
            return fail(f"{session} is not a directory")
        try:
            root = args.session_root or session_root()
        except ValueError as e:
            return fail(str(e))
        if not root.is_dir():
            return fail(f"no session root at {root}")
        directory = root / session
        if not directory.is_dir():
            names = sorted(p.name for p in root.iterdir() if p.is_dir() and session in p.name)
            if not names:
                return fail(f'no session matching "{session}" under {root}')
            if len(names) > 1:
                listed = "".join(f"\n  {name}" for name in names)
                return fail(f'ambiguous session "{session}"; candidates:{listed}')
            directory = root / names[0]
    if not (directory / EVENTS).is_file():
        if (directory / EVENTS.name).is_file():
            return fail(
                f"{directory} looks like a logs directory; pass the session directory above it"
            )
        return fail(
            f"no {EVENTS} in {directory}. Only `outrig run-new` records one, and only when its "
            'config has [events] mode = "record"'
        )
    # Serving alone writes nothing: the page is held and handed out, never left behind.
    if args.host is not None and args.out is None:
        return serve(directory, args.host)

    out: Path = args.out or directory / REPORT
    inputs = [directory / EVENTS, directory / NETWORK, directory / SESSION]
    if any(out.resolve() == p.resolve() for p in inputs):
        return fail(f"refusing to write the page over {out}, which it reads")
    if out.is_dir():
        return fail(f"{out} is a directory")

    try:
        html = render(build(directory, output=out))
    except OSError as e:
        return fail(f"reading {directory}: {e}")
    try:
        write_private(out, html)
    except OSError as e:
        return fail(f"writing {out}: {e}; choose another place with --out")
    print(out)
    return serve(directory, args.host) if args.host is not None else 0


TEMPLATE = """\
<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy"
      content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>OutRig session {{ title }}</title>
<style>
:root { color-scheme: light dark;
        --muted: #6b7280; --rule: #d1d5db; --bad: #b91c1c; --code: #f3f4f6; }
@media (prefers-color-scheme: dark) {
  :root { --muted: #9ca3af; --rule: #374151; --bad: #f87171; --code: #1f2937; }
}
body { font: 15px/1.45 system-ui, sans-serif; max-width: 72rem; margin: 2rem auto;
       padding: 0 1rem; }
h1 { font-size: 1.4rem; }
h2 { font-size: 1.15rem; margin-top: 2.5rem; border-bottom: 1px solid var(--rule); }
h3 { font-size: 1rem; margin: 1.5rem 0 .5rem; }
table { border-collapse: collapse; margin: .5rem 0; }
th, td { padding: .2rem .6rem; text-align: left; vertical-align: top; }
tr + tr td, thead + tbody td { border-top: 1px solid var(--rule); }
.n { text-align: right; font-variant-numeric: tabular-nums; }
pre { background: var(--code); padding: .5rem .7rem; margin: .25rem 0 .5rem; font-size: 13px;
      white-space: pre-wrap; overflow-wrap: anywhere; }
details { margin: .2rem 0; }
summary { cursor: pointer; color: var(--muted); }
.time, .kind, .label { color: var(--muted); font-size: 13px; }
.time { font-variant-numeric: tabular-nums; }
.kind { font-family: ui-monospace, monospace; }
.bad { color: var(--bad); }
.row { margin: .35rem 0; }
.row > .parts { margin-left: 2rem; }
.exec { border-left: 3px solid var(--rule); padding-left: .8rem; margin: 1rem 0; }
nav a { margin-right: 1rem; }
</style>
</head>
<body>
{% macro part(p) %}
{% if p.href %}
<div class="label">{{ p.label }} -- <a href="{{ p.href }}">see it</a></div>
{% elif p.open %}
<div class="label">{{ p.label }}</div><pre>{{ p.body }}</pre>
{% else %}
<details><summary>{{ p.label }}</summary><pre>{{ p.body }}</pre></details>
{% endif %}
{% endmacro %}
{% macro row(i) %}
<div class="row"{% if i.anchor %} id="{{ i.anchor }}"{% endif %}>
<span class="time">{{ i.time }}</span>
{% if i.record_ids %}<span class="label">
{{- "records" if i.record_ids|length > 1 else "record" }} {{ i.record_ids|join(", ") }}</span>{% endif %}
{% if many_agents and i.subject %}<span class="label">{{ i.subject }}</span>{% endif %}
<span class="kind">{{ i.kind }}</span>
{% if i.href %}<a href="{{ i.href }}">{{ i.summary }}</a>{% else %}{{ i.summary }}{% endif %}
{% if i.parts %}<div class="parts">{% for p in i.parts %}{{ part(p) }}{% endfor %}</div>{% endif %}
</div>
{% endmacro %}
{% macro head(columns) %}
<thead><tr>{% for label, numeric in columns %}<th{% if numeric %} class="n"{% endif %}>
{{- label }}</th>{% endfor %}</tr></thead>
{% endmacro %}
{% macro usage(r) %}
<td class="n">{{ r.calls }}
{%- if r.reported != r.calls %} ({{ r.reported }} reported){% endif %}</td>
{% for name, _ in USAGE %}<td class="n">{{ (r.usage or {}).get(name)|tokens }}</td>
{% endfor %}
<td class="n">{{ r.peak|tokens }}</td><td class="n">{{ r.estimate|tokens }}</td>
<td class="n">{{ r.window }}</td>
<td>{{ r.total_text }}</td><td>{{ r.descendants_text }}</td>
{% endmacro %}
<h1>OutRig session {{ title }}</h1>
<nav>
<a href="#health">Record</a>{% if waiting %}<a href="#waiting">Waiting</a>{% endif %}{% if sections|selectattr("plans")|list %}<a href="#plans">Plans</a>{% endif %}
{% if continuation %}<a href="#continuation">Continuation</a>{% endif %}
<a href="#tokens">Tokens</a><a href="#timeline">Timeline</a>
<a href="#executions">Executions</a><a href="#messages">Messages</a>
<a href="#requests">Requests</a>
{% if network is not none %}<a href="#network">Network</a>{% endif %}
</nav>
<table>
{% for name, value in facts.items() %}<tr><th>{{ name }}</th><td>{{ value }}</td></tr>
{% endfor %}
</table>
{% if instructions %}
<h3>What each agent's model calls were sent besides the conversation</h3>
{% for heading, parts in instructions.values() %}
<h4 id="instructions-{{ loop.index0 }}">{{ heading }}</h4>
{% for p in parts %}{{ part(p) }}{% endfor %}
{% endfor %}
{% endif %}

<h2 id="health">The record</h2>
<p>{{ events }} event(s) read.</p>
{% if health or skipped or network_skipped %}
<ul>
{% for note in health %}<li>{{ note }}</li>
{% endfor %}
{% for s in skipped %}<li class="bad">events.jsonl line {{ s.line }} skipped: {{ s.why }}</li>
{% endfor %}
{% for s in network_skipped %}
<li class="bad">network.jsonl line {{ s.line }} skipped: {{ s.why }}</li>
{% endfor %}
</ul>
{% else %}
<p>No gaps in its ids, no skipped lines, and the session shut down.</p>
{% endif %}
<p>That is what this page can check. Every event the session published has an id, so one the log
did not get -- because it fell behind, or could not write it -- shows as a gap, unless it came
after the last one the log wrote, which leaves none. <code>outrig run-new</code> counts every such
loss in a warning as the session ends.</p>

{% if waiting %}
<h2 id="waiting">Waiting now</h2>
<p>What each agent's code was waiting on in <code>runtime.wait</code> when the record ended: a wait
recorded starting and not ending. On a page served from a running session, this is what each
agent is waiting on now.</p>
{% for agent, items in waiting.items() %}
<h3>{{ agent }}</h3>
{% for i in items %}{{ row(i) }}{% endfor %}
{% endfor %}
{% endif %}

{% if sections|selectattr("plans")|list %}
<h2 id="plans">Plans at the end of the record</h2>
<p>Each agent's last recorded lists, not a live query. Statuses and outputs are the agent's
own declarations; a released or stopped agent may still have open items.</p>
{% for sec in sections if sec.plans %}
<h3>{{ sec.title }}{% if sec.lifecycle %} -- {{ sec.lifecycle }}{% endif %}</h3>
{% for list_id, plan in sec.plans.items() %}
<div class="exec">
<h4>{{ plan.get('title') or list_id }} -- {{ plan.get('state') }}
(revision {{ sec.plan_revisions[list_id] }})</h4>
{% for item in plan.get('items', []) %}
<div class="row"><strong>{{ item.get('status', 'pending') }}</strong>
{{ item.get('text') }}
{% if item.get('description') %}<div class="label">Description</div><pre>{{ item.description }}</pre>{% endif %}
{% if item.get('reason') %}<div class="label">Reason</div><pre>{{ item.reason }}</pre>{% endif %}
{% for criterion in item.get('criteria', []) %}<div class="label">Criterion</div><pre>{{ criterion }}</pre>{% endfor %}
{% for output in item.get('expected', []) %}
<div class="label">Expected output</div><pre>{{ output.get('description') }}
{%- if output.get('location') %} -- {{ output.location }}{% endif %}</pre>
{% endfor %}
{% for output in item.get('reported', []) %}
<div class="label">Reported output{% if output.get('expected') is not none %}
 (expected #{{ output.expected }}){% endif %}</div>
<pre>{{ output.get('location') }}{% if output.get('note') %} -- {{ output.note }}{% endif %}</pre>
{% endfor %}
</div>
{% endfor %}
</div>
{% endfor %}
{% endfor %}
{% endif %}

<h2 id="tokens">Tokens</h2>
<p>What each round used, as its provider reported it. A round's total adds up every call it made,
so it says what the round cost, not how much context any one request carried. That is the
<em>largest request</em> column: the most input any single call reported, beside OutRig's own
estimate of its largest request and the context window that request was held to. Providers differ
on whether reported input counts cached input: Anthropic's does not, OpenAI's does.</p>
<table>
{{ head(TOKEN_COLUMNS) }}
<tbody>
{% for r in rounds %}
<tr><td><a href="#{{ r.anchor }}">{{ r.title }}</a></td><td>{{ r.agent }}</td>
<td>{{ r.outcome }}</td>
{{ usage(r) }}</tr>
{% endfor %}
<tr><th>{{ session_row.title }}</th><td></td><td></td>
{{ usage(session_row) }}</tr>
</tbody>
</table>

{% if continuation %}
<h2 id="continuation">Continuation</h2>
<p>Recorded diagnostics, not proof of durable storage. Repeated resume outcomes may update the
same restore. The bounded notice is the first-round opening; the outcome lists give the full details.</p>
{% for c in checkpoints %}
<h3 id="{{ c.anchor }}">{{ c.label }}</h3>
<details><summary>checkpoint identity and lineage</summary><pre>{{ c.body }}</pre></details>
{% for p in c.links %}{{ part(p) }}{% endfor %}
{% endfor %}
{% for i in continuation %}{{ row(i) }}{% endfor %}
{% endif %}

<h2 id="timeline">Timeline</h2>
{% for sec in sections %}
{% if sections|length > 1 %}<h3 id="{{ sec.anchor }}">{{ sec.title }}</h3>{% endif %}
{% for b in sec.blocks %}
<h4 id="{{ b.anchor }}">{{ b.title }}{% if b.outcome %} -- {{ b.outcome }}{% endif %}</h4>
{% for i in b.items %}{{ row(i) }}{% endfor %}
{% endfor %}
{% endfor %}

<h2 id="executions">Executions</h2>
{% for subject, execs in agents.items() %}
<h3>{{ subject }}</h3>
{% for x in execs %}
<div class="exec"{% if x.anchor %} id="{{ x.anchor }}"{% endif %}>
<div><strong>exec {{ x.id }}</strong>
<span class="{{ 'bad' if x.status not in ('ok', '') else '' }}">
{{- x.status or "no outcome recorded" }}</span>
{% if x.duration %}in {{ x.duration }} {% endif %}
<span class="label">
{%- if x.submitted %}submitted in {{ x.submitted }}{% endif %}
{%- if x.ended and x.ended != x.submitted %}, ended in {{ x.ended }}{% endif %}</span></div>
{% if x.source %}<pre>{{ x.source }}</pre>{% endif %}
{% if x.output %}<div class="label">output</div><pre>{{ x.output }}</pre>{% endif %}
{% if x.dropped %}
<div class="label">
{{- x.dropped|tokens }} more bytes of output past the bound were not recorded</div>
{% endif %}
{% if x.error %}<div class="label bad">error</div><pre>{{ x.error }}</pre>{% endif %}
{% for p in x.background %}{{ part(p) }}{% endfor %}
{% for i in x.notes %}{{ row(i) }}{% endfor %}
</div>
{% endfor %}
{% else %}
<p>No executions were recorded.</p>
{% endfor %}

<h2 id="messages">Messages</h2>
{% if messages %}
<table>
{{ head(MESSAGE_COLUMNS) }}
<tbody>
{% for m in messages %}
<tr{% if m.anchor %} id="{{ m.anchor }}"{% endif %}>
<td>{{ m.id }}</td><td>{{ m.channel }}</td><td>{{ m.sender }}</td><td>{{ m.to }}</td>
<td class="time">{{ "not recorded" if m.body is none else m.sent }}</td>
<td>{{ m.outcome }}
{%- if m.outcome_at %} <span class="time">{{ m.outcome_at }}</span>{% endif %}</td>
<td>{% if m.body is none %}<span class="label">its sending was not recorded</span>
{%- else %}<pre>{{ m.body }}</pre>{% endif %}</td></tr>
{% endfor %}
</tbody>
</table>
{% else %}
<p>No messages.</p>
{% endif %}

<h2 id="requests">Requests</h2>
{% if requests %}
<table>
{{ head(REQUEST_COLUMNS) }}
<tbody>
{% for r in requests %}
<tr id="{{ r.anchor }}">
<td>{{ r.id }}</td><td>{{ r.sender }}</td><td>{{ r.child }}</td>
<td>{{ r.call }}{% if r.digest %} ({{ r.digest }}){% endif %}</td>
<td>{% if r.channel %}on {{ r.channel }}{% else %}a submission{% endif %}: {{ r.body }}</td>
<td>{{ r.outcome }}
{%- if r.sent %} <span class="label">its send {{ r.sent }}</span>{% endif %}</td>
<td class="n">{{ r.attempts }}</td>
<td>{% if r.value %}<pre>{{ r.value }}</pre>{% endif %}</td>
<td>{{ r.usage|usage_text }}</td>
</tr>
{% endfor %}
</tbody>
</table>
{% else %}
<p>No requests.</p>
{% endif %}

{% if network is not none %}
<h2 id="network">Network</h2>
<table>
{{ head(NETWORK_COLUMNS) }}
<tbody>
{% for row in network %}
<tr>{% for cell in row %}<td{% if NETWORK_COLUMNS[loop.index0][1] %} class="n"{% endif %}>
{{- cell }}</td>{% endfor %}</tr>
{% endfor %}
</tbody>
</table>
{% endif %}
</body>
</html>
"""

if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
