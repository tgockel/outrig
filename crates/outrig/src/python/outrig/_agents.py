"""What agent code uses to launch child agents and give them work, beside `runtime.spawn`.

`agent` is the decorator that declares a typed `async def` as work for a child, and `Agent` the
base of an agent class, whose instance is one long-lived child answering requests on the methods
`agent` marks. The errors a child's work ends with are here, under `outrig.AgentError`, and so
are `Request`, which declares one of a request child's channels, `Status`, what a handle says of
its request without waiting, `Handle`, the handle itself, and `Section`, a titled part of an agent
class's instructions. They import on the host too, where a declaration is made as in a kernel and
a typed call raises; an agent class's instance there is a root child of a session the program
owns.

The rest is what the interpreter uses to check what one agent gives another before it goes: a
value given as an input is data -- `messages.md`'s serializable subset -- and the classes a child
binds by name must not share one. A program on the host describes its types as data, which a root
child's kernel makes into classes again (`described`, `rebuilt`).
"""

import abc
import asyncio
import builtins
import contextlib
import contextvars
import copy
import dataclasses
import functools
import hashlib
import inspect
import json
import keyword
import math
import operator
import os
import sys
import types
import typing

from . import schema

__all__ = [
    "Agent",
    "AgentError",
    "AgentLimitReached",
    "AgentReleased",
    "AgentRequestFailed",
    "BudgetExhausted",
    "ChannelClosed",
    "ChannelError",
    "CompletionRejected",
    "Facility",
    "Request",
    "RequestCancelled",
    "RequestEnded",
    "Section",
    "SendNotAccepted",
    "SendRefused",
    "SendUncertain",
    "SessionClosing",
    "SessionSuspended",
    "Status",
    "UnreadableDelivery",
    "agent",
    "facility",
]

# The longest preview of a value the session's events carry, in characters.
PREVIEW_MAX = 1024

# What an agent class's `__outrig_instructions__` may return, as UTF-8 text: a section's title in
# characters, one section's text in bytes, and every title and text together in bytes. The last
# is the repository instructions' bound.
SECTION_TITLE_MAX = 64
SECTION_TEXT_MAX = 16 * 1024
SECTIONS_MAX = 32 * 1024

# What only the interpreter has, bound as it loads the package: `_call(declaration, arguments)`
# makes a typed call from the calling kernel and returns its handle, and `_submitted_source(code)`
# is the source of the submission that compiled `code`, or `None` for code none did; on the host
# both stay `None`. `_launch(agent, inputs, model, session, facilities, model_requests, history)`
# attaches an agent class
# instance once its construction has finished, launching its child, and returns what the runtime
# keeps of the instance: the interpreter's from the calling kernel, or, bound by `outrig._host`, a
# program's on the host. `_resolve(kind, name)` is what the calling execution's kernel holds for a
# facility, and raises outside every execution; on the host it stays `None`.
# `_release_function(declaration)` releases that calling kernel's persistent function child;
# like `_call`, it is absent on the host.
_call = None
_release_function = None
_launch = None
_resolve = None
_submitted_source = None
# Where the agent class instance being constructed is constructed: `"owner"` while the session's
# owner asks the interpreter for a root, `"root"` inside that root's own class call -- its
# `__init__`, its hook, its attachment -- and `None` anywhere else, inside an agent constructed
# within it too. The interpreter sets `"owner"` around the one call it makes for the owner.
_SITE = contextvars.ContextVar("outrig_construction_site", default=None)


def _kind_of(name):
    """The kind of facility the session gives under `name`, which `facility(name)` makes a
    reference of: the interpreter replaces this with its own, which knows the session's
    services; anywhere else every name is a binding's."""
    return "binding"


# How a request whose state is one of these has ended.
_ENDED = ("accepted", "failed")

# Names a parameter, or any input, cannot take: the child's own runtime and what every kernel
# binds at boot.
RESERVED = frozenset({"runtime", "asyncio"})

_CALL_NOTE = (
    "A call sends this work to a new child agent and returns its handle at once, before the "
    "child exists: await the handle for the result, or keep it for its status, progress and "
    "cancel(). The body is never run."
)

_REQUEST_NOTE = (
    "A call sends its arguments as a request to the instance's child agent and returns the "
    "request's handle at once: await the handle for the reply, or keep it for its status and "
    "cancel(). The body is never run. In that child, where the instance is `self`, a call "
    "raises `TypeError`."
)


class AgentError(Exception):
    """The base of every error OutRig's child agents end work with.

    `except outrig.AgentError` around `await handle` catches the child's failure -- rejected,
    failed, cancelled, released, out of budget, the session closing or suspending, a limit -- and
    lets the caller's own errors through: what a typed call's `validate=` raised, say, or the
    `ValueError` of a model that is not configured.
    """


class CompletionRejected(AgentError):
    """The child's answers failed their check past the request's attempt limit.

    `value` is the last value it answered with and `problems` what was wrong with it, each a
    `outrig.schema.Problem`.
    """

    def __init__(self, message, value=None, problems=()):
        super().__init__(message)
        self.value = value
        self.problems = tuple(problems)


class AgentReleased(AgentError):
    """The child, or an agent above it, was released before it answered."""


class AgentRequestFailed(AgentError):
    """The child failed the request on purpose, with `await delivery.fail(message)`, or a work
    child its submission, with `await runtime.fail(message)`; `message` is why."""

    def __init__(self, message):
        super().__init__(message)
        self.message = message


class RequestCancelled(AgentError):
    """The request was cancelled: with `handle.cancel()`, or by the host, when the child's rounds
    left it unanswered after one that warned it would be. The message says which. In the child, an
    answer to it raises this.

    When the host cancelled a submission and a model call of the child's had failed and ended one
    of its rounds -- the provider refused a reply, say -- the child did not stop of its own accord,
    and `__cause__` is an `AgentRequestFailed` whose message says how the call failed. It is `None`
    otherwise.
    """


class RequestEnded(AgentError):
    """An answer to a request that had already ended -- answered, rejected, failed, released, or
    closed -- refused. `ended` says how it had ended."""

    def __init__(self, message, ended):
        super().__init__(message)
        self.ended = ended


class AgentLimitReached(AgentError):
    """A limit the session holds every agent to refused at once, rather than waiting: the depth
    agents may nest to, the children a session holds, or the requests one child holds. Or the
    child's model-request limit: at it, the child ends what it holds with this, and what is sent
    to it, until the session's owner resets its count or raises its limit."""


class BudgetExhausted(AgentError):
    """The session's token budget was spent before the child answered: no model call is made
    from then on."""


class SessionClosing(AgentError):
    """The session closed to new work before the child answered, or before this could start."""


class SessionSuspended(AgentError):
    """The request ended at a sleep cut before the session closed.

    A durable external request may resume under its logical id in a new session; this handle
    or delivery has ended and does not resume with it.
    """


class ChannelError(Exception):
    """The base of what an external channel's `send` and `receive` raise: a channel whose far
    end is the session owner's own messaging, not an agent's. `reason` says why, in the far end's
    words where it gave any."""

    def __init__(self, message, reason=None):
        super().__init__(message)
        self.reason = reason


class ChannelClosed(ChannelError):
    """The channel's far end closed it -- its peer is gone -- saying why in `reason`. A `send`
    raises this; a `receive` takes what was already waiting, then raises it rather than waiting;
    `runtime.wait` raises it once."""


class SendRefused(ChannelError):
    """The message was refused before anything was sent, so nothing was: `reason` says why."""


class SendNotAccepted(ChannelError):
    """The channel's far end said it did not take the message, so sending it again is safe:
    `reason` is what it said."""


class SendUncertain(ChannelError):
    """Whether the message was taken is not known: it may have been, and the far end, asked once
    already, could not say. `item` is the id OutRig gave it, which the far end knows it by:
    `await runtime.channels[name].resolve(item)` asks again, and sending it again may deliver it
    twice. `reason` says what went wrong."""

    def __init__(self, message, item, reason):
        super().__init__(message, reason)
        self.item = item


@dataclasses.dataclass(frozen=True)
class Resolution:
    """What a channel's far end said became of a send, or of a request's withdrawal, whose outcome
    was not known: what `await runtime.channels[name].resolve(...)` returns.

    `outcome` is, for a send, `accepted` -- it was taken, under the far end's `reference` -- or
    `not_accepted`, so sending it again is safe; for a withdrawal, `withdrawn`, `replied` or
    `failed`, which its handle then settles with; and `uncertain` when the far end still cannot
    tell, for `reason`. A request's handle has moved as the outcome says before this returns.
    """

    outcome: str
    reference: object = None
    reason: object = None


class UnreadableDelivery(ChannelError):
    """A message taken from a channel whose body checked against the channel's type when it
    arrived, and then could not be built as it: the type's own code raised. The message is taken,
    and no later receive sees it. `delivery` is its id, `body` the JSON it arrived as, and
    `__cause__` why."""

    def __init__(self, message, delivery, body):
        super().__init__(message)
        self.delivery = delivery
        self.body = body


class Request:
    """One request channel of a child `runtime.spawn(..., requests={name: Request(...)})` makes.

    A request on it carries `request_type`, and the child's reply `reply_type`; both are declared
    with `outrig.schema`, so each must be one it takes. `doc` describes the channel in the child's
    instructions. A bare `(request_type, reply_type)` tuple is the same without a description.
    """

    __slots__ = ("request_type", "reply_type", "doc")

    def __init__(self, request_type, reply_type, *, doc=None):
        if doc is not None and type(doc) is not str:
            raise TypeError(f"a request channel's doc is a str, not {type(doc).__name__}")
        self.request_type = request_type
        self.reply_type = reply_type
        self.doc = doc

    def __repr__(self):
        return (
            f"Request({schema._describe(self.request_type)}, "
            f"{schema._describe(self.reply_type)}, doc={self.doc!r})"
        )


@dataclasses.dataclass(frozen=True)
class Status:
    """What a handle's request is doing, read without waiting.

    `state` is `queued` or `running` for a submission, `waiting` or `received` for a request on a
    channel, and `accepted` or `failed` once it has ended; a request on a channel of the
    session's owner is `sending` until the channel's far end has taken it, then `waiting`, or
    `uncertain` while it is not known whether it took it or what became of a `cancel()`. `reason`
    says why a failed one failed -- `rejected`, `failed`, `cancelled`, `released`, `budget`,
    `closed`, `suspended`, `terminated`, or `limit` for a typed call whose child a limit refused,
    or a request its child's model-request limit ended -- and is `None` otherwise. `child` is its
    child's state: `running`, `idle`, `limit-reached`, `wedged` or `released`; `None` for a request on a
    channel of the session's owner, which no child answers. Fixed once the request has ended.
    """

    state: str
    reason: object
    child: str

    def __str__(self):
        state = self.state if self.reason is None else f"{self.state}: {self.reason}"
        return state if self.child is None else f"{state} (child {self.child})"


@dataclasses.dataclass(frozen=True)
class Section:
    """One titled part of an agent's instructions, which its class's `__outrig_instructions__`
    returns: `Section("Task", f"Review {self._task.title}")`.

    OutRig puts `text` in the instructions as it is, under `title`, after the class's docstring
    and in the order returned; nothing is formatted into it. A title is 1 to 64 characters, a
    text at most 16 KiB, and every title and text together at most 32 KiB, in UTF-8: past a bound
    the agent's construction raises `ValueError`.
    """

    title: str
    text: str


class Handle:
    """One submission or request an agent made of a child: what `child.submit(...)` and
    `child.channels[name].request(...)` return, at once, the work already sent, and what a typed
    call or an agent class's request returns.

    `await handle` gives the accepted answer, an instance of the declared type, or raises how the
    request ended -- an `outrig.AgentError` when the child's work or the session ended it -- and
    awaiting again gives the same. A typed call or an agent class's request can also end on the
    caller's side, raising what is not an `outrig.AgentError`: what the call's `validate=` raised,
    or `ValueError` for a model that is not configured or work too long to send. Cancelling the
    code awaiting it cancels that wait and never the request; `handle.cancel()` cancels the
    request: one the child has not received never reaches it, and one it has ends so that its
    answer raises `outrig.RequestCancelled`. `done()` and `result()` answer without waiting, as a
    future's do, and `status` says what it is doing (see `help(outrig.Status)`). `future` is a
    view `asyncio.wait` takes; `runtime.wait` and `asyncio.gather` take the handle itself. A
    submission's `progress` is an endpoint of what the child reports while it works on it.
    """

    __slots__ = ("_work", "_future")

    def __init__(self, work):
        self._work = work
        self._future = None

    def __del__(self):
        # An agent class's request whose handle goes while it is open goes on, and is evented:
        # from the instance's loop, since this runs on whatever thread dropped the handle,
        # perhaps inside a protocol write.
        work = self._work
        agent = work.instance
        if agent is not None and work.state not in _ENDED:
            with contextlib.suppress(RuntimeError):
                agent._outrig.loop.call_soon_threadsafe(agent._outrig.dropped, work)

    @property
    def id(self):
        """The request's id: what the child's delivery of it, and the session's events, name. In a
        program on the host, `None` until the session has the request."""
        return self._work.id

    def __await__(self):
        return _view(self._work.future, getattr(self._work, "observed", None)).__await__()

    @property
    def future(self):
        """A future that settles as the request ends; cancelling it cancels nothing else."""
        future = self._future
        if future is None or future.cancelled():
            future = self._future = _view(self._work.future, getattr(self._work, "observed", None))
        return future

    def done(self):
        """Whether the request has ended."""
        return self._work.state in _ENDED

    def result(self):
        """The accepted answer, or the exception the request ended with, raised; raises
        `asyncio.InvalidStateError` while it has not ended."""
        work = self._work
        with work.lock:
            state, value, error = work.state, work.value, work.error
        if state not in _ENDED:
            raise asyncio.InvalidStateError(f"{work} has not ended")
        observed = getattr(work, "observed", None)
        if observed is not None:
            observed()
        if error is not None:
            raise error
        return value

    def cancel(self):
        """Cancel the request; whether this ended it. Not the child, which takes more work. A
        request on a channel of the session's owner is not ended here: its far end is asked, once,
        to withdraw it, and the handle settles on the answer, or reads `uncertain` with none; this
        says whether it has been asked."""
        return self._work.cancel()

    @property
    def status(self):
        """What the request is doing, and its child: see `help(outrig.Status)`."""
        return self._work.status()

    @property
    def progress(self):
        """An endpoint of what the child reports on its `progress` channel while it works on this
        submission: `await receive()` takes the next, as a `Delivery`. Only a submission has one."""
        if self._work.progress is None:
            raise AttributeError("a request on a channel has no progress; a submission's handle does")
        return self._work.progress

    def __repr__(self):
        return f"<handle of {self._work}: {self._work.status()}>"


class _ObservedView(asyncio.Future):
    """Only retrieval observes a result; completion, copying and cancellation do not."""

    def __init__(self, loop, observed):
        super().__init__(loop=loop)
        self._observed = observed

    def result(self):
        try:
            return super().result()
        finally:
            if self.done() and not self.cancelled():
                self._observed()

    def __await__(self):
        # Task wakeup calls result() even when a racing cancellation wins. It
        # must read a plain transfer future, not this observing subclass.
        waiting = asyncio.Future(loop=self.get_loop())
        def transfer(source):
            _copy_future_result(source, waiting)
        if self.done():
            transfer(self)
        else:
            self.add_done_callback(transfer)
        try:
            value = yield from waiting.__await__()
        except asyncio.CancelledError:
            raise
        except BaseException:
            self._observed()
            raise
        else:
            self._observed()
            return value
        finally:
            self.remove_done_callback(transfer)


def _copy_future_result(source, target):
    """Copy without invoking a subclass's public observation hooks."""
    if target.done():
        return
    if asyncio.Future.cancelled(source):
        target.cancel()
        return
    error = asyncio.Future.exception(source)
    if error is None:
        target.set_result(asyncio.Future.result(source))
    else:
        target.set_exception(error)
        asyncio.Future.exception(target)


def _view(future, observed=None):
    """A future of `future`'s loop that settles as `future` does, and whose cancelling cancels
    nothing else."""
    view = (future.get_loop().create_future() if observed is None else
            _ObservedView(future.get_loop(), observed))

    def settle(future):
        _copy_future_result(future, view)

    if future.done():
        settle(future)
    else:
        future.add_done_callback(settle)
    return view


# ---------------------------------------------------------------------------- inputs


def preview(value):
    """`value`, a JSON value, as text cut to `PREVIEW_MAX` characters: what an event shows."""
    return cut(json.dumps(value, ensure_ascii=False))


def cut(text):
    """`text` cut to `PREVIEW_MAX` characters, saying how many more it had."""
    if len(text) <= PREVIEW_MAX:
        return text
    return text[:PREVIEW_MAX] + f"... [{len(text) - PREVIEW_MAX} more characters]"


def walk(value, path, foreign=None):
    """`(json, shape, classes)` for `value`, an input one agent gives another.

    It must be data: `None`, a `str`, `int`, `bool` or finite `float`, a `list` or a `dict` with
    `str` keys of the same, or an instance of a dataclass `outrig.schema` takes, checked against
    its fields' types. `json` is its JSON form, `shape` its type as text -- `list[Row]` -- and
    `classes` the dataclasses in it. Anything else raises `TypeError` naming where it is;
    `foreign(value)` may say what the value is, for the message.
    """
    kind = type(value)
    if value is None:
        return None, "None", set()
    if kind in (str, int, bool):
        return value, kind.__name__, set()
    if kind is float:
        if not math.isfinite(value):
            raise TypeError(f"{path} is {value!r}, and a float that is not finite has no JSON form")
        return value, "float", set()
    if kind is list or kind is dict:
        out = [] if kind is list else {}
        shapes, classes = [], set()
        items = enumerate(value) if kind is list else value.items()
        for key, item in items:
            if kind is dict and type(key) is not str:
                raise TypeError(f"{path} has the key {key!r}; a dict given as data is keyed by str")
            step = f"{path}[{key!r}]" if kind is dict else f"{path}[{key}]"
            encoded, shape, found = walk(item, step, foreign)
            if kind is list:
                out.append(encoded)
            else:
                out[key] = encoded
            if shape not in shapes:
                shapes.append(shape)
            classes |= found
        inner = " | ".join(shapes)
        if kind is list:
            return out, f"list[{inner}]" if inner else "list", classes
        return out, f"dict[str, {inner}]" if inner else "dict", classes
    if isinstance(kind, type) and dataclasses.is_dataclass(kind):
        declared, used = declared_with_classes(kind, f"{path} is a")
        try:
            encoded = declared.encode(value)
        except TypeError as e:
            raise TypeError(f"{path} is not data its class declares: {e}") from None
        return encoded, kind.__name__, set(used)
    what = foreign(value) if foreign is not None else None
    if what is None:
        what = f"a {schema._type_qualname(kind)}"
    raise TypeError(
        f"{path} is {what}, outside the serializable subset an input must be in: "
        f"{schema._SUBSET}"
    )


def declared_with_classes(t, where):
    """`(Schema, classes)`: `t` declared, as `outrig.schema.declare` declares it with `where`
    beginning any error, and every dataclass it uses."""
    compiler = schema._Compiler(where)
    node = compiler.node(t, "")
    return schema.Schema(node), list(compiler.classes)


def variable_name(name):
    """Whether `name` can name a variable one agent gives another's namespace: an input, a
    parameter's argument, a facility."""
    return (
        type(name) is str
        and name.isidentifier()
        and not keyword.iskeyword(name)
        and not name.startswith("__")
        and name not in RESERVED
    )


def one_name_each(classes, names=(), named="an input"):
    """Raise `TypeError` if a class's `__name__` cannot name a variable in the child, two classes
    share a name, or one shares a name in `names`, each what `named` says it is: each is bound
    under its name in a child's namespace, where one name holds one thing."""
    seen = {name: None for name in names}
    for cls in classes:
        name = cls.__name__
        if not variable_name(name):
            raise TypeError(
                f"class {schema._type_qualname(cls)}: "
                f"{name!r} cannot name a variable in the child"
            )
        if name in seen:
            other = seen[name]
            if other is cls:
                continue
            if other is None:
                raise TypeError(
                    f"class {schema._type_qualname(cls)} would be bound in the child under "
                    f"{name!r}, which {named} is named"
                )
            raise TypeError(
                f"classes {schema._type_qualname(other)} and {schema._type_qualname(cls)} would "
                f"both be bound in the child under {name!r}; one name holds one class"
            )
        seen[name] = cls


# ---------------------------------------------------------------------------- types as data
#
# A program on the host sends its root child no code: each type crosses as JSON -- a scalar's
# name, or an object whose key says what it is: `list`, `dict`, `union`, `literal`, `annotated`
# with its `doc` and `alias`, or `class` -- and each dataclass, by name, as its fields, each with
# its type, its `kw_only` and its default, the value it gives, as `tagged` gives it. The child's
# kernel makes each class again with `make_dataclass` under its name; the program keeps its own.

_SCALARS = {"None": type(None), "str": str, "int": int, "float": float, "bool": bool}
_SCALAR_NAMES = {t: name for name, t in _SCALARS.items()}


def described(t, classes):
    """`t`, a type `outrig.schema` takes, as JSON, each dataclass it uses described in `classes`
    under its name. A default crosses as its value, `tagged`, and a `default_factory` as the value
    it makes, called now; one that is not of its field's type raises `TypeError`."""
    if t is None:
        t = type(None)
    if isinstance(t, type) and t in _SCALAR_NAMES:
        return _SCALAR_NAMES[t]
    origin, args = typing.get_origin(t), typing.get_args(t)
    if origin is typing.Annotated:
        base, texts, aliases = schema._markers(t)
        if not texts and not aliases:
            return described(base, classes)
        return {"annotated": described(base, classes), "doc": texts[0] if texts else None,
                "alias": aliases[0].name if aliases else None}
    if origin is typing.Literal:
        return {"literal": list(args)}
    if origin in schema._UNIONS:
        return {"union": [described(member, classes) for member in args]}
    if origin is list:
        return {"list": described(args[0], classes)}
    if origin is dict:
        return {"dict": described(args[1], classes)}
    if t.__name__ not in classes:
        classes[t.__name__] = None  # claimed first, so a class that refers to itself ends here
        hints, fields = typing.get_type_hints(t, include_extras=True), []
        for f in dataclasses.fields(t):
            hint = hints[f.name]
            field = {"name": f.name, "type": described(hint, classes), "kw_only": f.kw_only}
            if f.default is not dataclasses.MISSING or f.default_factory is not dataclasses.MISSING:
                where = f"field {f.name!r} of {t.__module__}.{t.__qualname__}"
                try:
                    value = (f.default if f.default is not dataclasses.MISSING
                             else f.default_factory())
                except Exception as e:
                    raise TypeError(f"the default_factory of {where} raised {type(e).__name__}: "
                                    f"{e}") from None
                try:
                    schema.declare(schema._markers(hint)[0]).encode(value)
                except TypeError as e:
                    raise TypeError(f"the default of {where} cannot cross to a child as data: "
                                    f"{e}") from None
                field["default"] = tagged(value)
            fields.append(field)
        classes[t.__name__] = {"qualname": t.__qualname__, "fields": fields,
                               "frozen": t.__dataclass_params__.frozen}
    return {"class": t.__name__}


def typed(t, made):
    """`t`, a type as `described` gives it, a type again, each dataclass the one `made` holds."""
    if type(t) is str:
        return _SCALARS[t]
    if "class" in t:
        return made[t["class"]]
    if "list" in t:
        return list[typed(t["list"], made)]
    if "dict" in t:
        return dict[str, typed(t["dict"], made)]
    if "literal" in t:
        return typing.Literal[tuple(t["literal"])]
    if "union" in t:
        return typing.Union[tuple(typed(member, made) for member in t["union"])]
    marks = [schema.doc(t["doc"])] if t["doc"] is not None else []
    marks += [schema.alias(t["alias"])] if t["alias"] is not None else []
    return typing.Annotated[(typed(t["annotated"], made), *marks)]


def tagged(value):
    """`value`, data -- an input, or a default -- as JSON in which each list, dict and dataclass
    instance says which it is, an instance's fields too, so that a root child's kernel makes each
    instance again of its own class: its JSON form alone, read against a union whose members share
    their fields, could not say which."""
    if type(value) is list:
        return {"list": [tagged(item) for item in value]}
    if type(value) is dict:
        return {"dict": {key: tagged(item) for key, item in value.items()}}
    if dataclasses.is_dataclass(type(value)):
        fields = {f.name: getattr(value, f.name) for f in dataclasses.fields(value)}
        return {"class": type(value).__name__, "fields": tagged(fields)}
    return value


def _untagged(value, made):
    if type(value) is not dict:
        return value
    if "list" in value:
        return [_untagged(item, made) for item in value["list"]]
    if "dict" in value:
        return {key: _untagged(item, made) for key, item in value["dict"].items()}
    return made[value["class"]](**_untagged(value["fields"], made))


def rebuilt(root, module):
    """`(classes, channels, inputs)` for a root child, from what its program on the host
    described: each class made again with `make_dataclass` under its name, in `module`; each
    channel's `(request_type, reply_type, doc)`; and each input, as `tagged` gave it, made again."""
    made = {}
    for name, spec in root["classes"].items():
        fields = [
            (f["name"], object, dataclasses.field(
                kw_only=f["kw_only"],
                # A factory, so each instance's default is its own, made once every class exists.
                default_factory=functools.partial(_untagged, f["default"], made)
                if "default" in f else dataclasses.MISSING))
            for f in spec["fields"]
        ]
        made[name] = dataclasses.make_dataclass(name, fields, frozen=spec["frozen"], module=module)
        made[name].__qualname__ = spec["qualname"]
    # Typed once every class exists: a field may use a class made after its own, or its own.
    for name, spec in root["classes"].items():
        for f, field in zip(spec["fields"], dataclasses.fields(made[name])):
            field.type = made[name].__annotations__[f["name"]] = typed(f["type"], made)
    channels = {name: (typed(c["request"], made), typed(c["reply"], made), c["doc"])
                for name, c in root["channels"].items()}
    inputs = {name: _untagged(value, made) for name, value in root["inputs"].items()}
    return list(made.values()), channels, inputs


# ---------------------------------------------------------------------------- declarations


@dataclasses.dataclass(frozen=True)
class Declaration:
    """What `@outrig.agent` read from a function, kept as the wrapper's `__outrig_agent__`."""

    fn: object
    module: str
    qualname: str
    doc: str  # the docstring, cleaned: the child's instructions
    parameters: dict  # each parameter's name to the Schema of its type
    result: object  # the return annotation
    schema: object  # the result's Schema
    validate: object
    model: object
    digest: object  # SHA-256 hex digest of the source that declared `fn`, or None
    signature: str  # the call as the child is told it: `name(p: T, ...) -> R`
    result_type: str  # the result's type as named, without its `doc()` text: `R`
    persistent: bool = False

    @property
    def name(self):
        return f"{self.module}.{self.qualname}"


def agent(fn=None, *, validate=None, model=None, persistent=False):
    """Declare `fn`, an `async def`, as work for a child agent: `@outrig.agent`, or
    `@outrig.agent(validate=..., model=..., persistent=True)`.

    Its parameters are the child's inputs, its docstring the child's instructions, and its return
    annotation the result's type; each type is one `outrig.schema` takes. The body is never run.
    Calling the declaration checks each argument against its parameter's type and copies it,
    sends the work to a child agent, and returns the handle at once: `await` it for the
    result, checked against the return type. By default each call gets a fresh child, released
    once the call settles, awaited or not. Only agent code, in an agent's kernel, can call a
    declaration: called anywhere else, a host program included, it raises `RuntimeError`.
    A host program gives a child work through an `outrig.Agent` subclass instead.

    `validate(result, **arguments)` runs on each answer the child gives, with the arguments as
    they were at the call, and returns a list of problems, empty to accept; the child corrects
    what it lists, within the attempt limit, reading the first 20, each cut to 1,024 characters.
    It must be pure -- no hosted calls, writes or model calls -- since it runs again on every
    attempt. One that raises ends the call, counting no attempt, and the handle raises what it
    raised. `model` names a configured model or alias for the child; without it, the caller's.
    A name that is not configured ends the call, and the handle raises `ValueError` naming the
    configured ones. What a declaration cannot take -- a missing docstring, an unannotated
    parameter, a type outside the subset -- raises `TypeError` at decoration, naming the function.

    With `persistent=True`, calls from one agent share one child, launched on the first call.
    Submissions run in order, keeping the child's namespace and history. A failed or cancelled
    call does not release it. `await fn.release()` releases it (and ends outstanding calls);
    the next call starts a fresh lifetime. `async with fn:` releases on exit. The session always
    releases it; there is no idle eviction. Only a bool is accepted, not a pool size.

    On a method of an `outrig.Agent` subclass it marks a request channel instead, and takes
    no options: see `help(outrig.Agent)`.
    """
    if type(persistent) is not bool:
        raise TypeError("persistent is a bool, not a pool size")
    if fn is None:
        return functools.partial(agent, validate=validate, model=model, persistent=persistent)
    owner = fn.__qualname__.rpartition(".")[0] if type(fn) is types.FunctionType else ""
    if owner and not owner.endswith("<locals>"):
        # Defined in a class body: the class reads the mark as it is made.
        if persistent:
            raise TypeError("persistent is for agent functions, not agent-class methods")
        return _Marked(fn, validate, model)
    declaration = dataclasses.replace(_declare(fn, validate, model), persistent=persistent)
    signature = inspect.signature(fn)

    @functools.wraps(fn)
    def wrapper(*args, **kwargs):
        bound = signature.bind(*args, **kwargs)
        bound.apply_defaults()
        wrong = []
        for name, value in bound.arguments.items():
            _, problems = declaration.parameters[name]._encoding(value)
            wrong += [f"  {name}{p.path[1:]}: {p.message}" for p in problems.found]
        if wrong:
            raise TypeError(
                f"{declaration.name}() was given arguments outside their declared types:\n"
                + "\n".join(wrong)
            )
        if _call is None:
            raise RuntimeError(
                f"a call to {declaration.name} runs in an agent's kernel, where OutRig runs agent "
                "code, and this Python is not one"
            )
        return _call(declaration, bound.arguments)

    wrapper.__doc__ = f"{declaration.doc}\n\n{_CALL_NOTE}"
    wrapper.__outrig_agent__ = declaration
    return _PersistentFunction(wrapper) if persistent else wrapper


class _PersistentFunction:
    """A callable declaration with an explicitly managed, per-calling-agent lifetime."""

    def __init__(self, wrapper):
        functools.update_wrapper(self, wrapper)
        self._wrapper = wrapper
        self.__doc__ = (self.__outrig_agent__.doc + "\n\n"
                        "A call returns its handle at once and queues work on this agent's one "
                        "resident child. The body is never run. await fn.release() releases the "
                        "child; async with fn releases on exit. The next call starts fresh.")

    def __call__(self, *args, **kwargs):
        return self._wrapper(*args, **kwargs)

    async def release(self):
        """Release this calling agent's child and outstanding calls; safe to repeat.

        Calls during release fail with AgentReleased. Cancelling this wait does not stop release.
        After release returns the next call starts a new child. Release before any call is a no-op.
        """
        if _release_function is None:
            raise RuntimeError("a persistent function's release runs in an agent's kernel")
        await _release_function(self.__outrig_agent__)

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc):
        await self.release()


def _declare(fn, validate, model):
    """`fn` read as a `Declaration`, or `TypeError` naming it and what is wrong."""
    if type(fn) is not types.FunctionType or not inspect.iscoroutinefunction(fn):
        raise TypeError(f"@outrig.agent declares an `async def` function, not {fn!r}")
    name = f"{fn.__module__}.{fn.__qualname__}"
    if not fn.__doc__ or not fn.__doc__.strip():
        raise TypeError(f"{name} has no docstring, which is what a declaration tells its child")
    signature = inspect.signature(fn)
    for p in signature.parameters.values():
        if p.kind in (p.VAR_POSITIONAL, p.VAR_KEYWORD):
            raise TypeError(
                f"{name} takes {'*' if p.kind is p.VAR_POSITIONAL else '**'}{p.name}; a "
                "declaration's parameters are named, each one input of the child"
            )
        if p.annotation is p.empty:
            raise TypeError(f"{name}: parameter {p.name!r} has no type annotation")
        if p.name in RESERVED or keyword.iskeyword(p.name) or p.name.startswith("__"):
            raise TypeError(f"{name}: parameter {p.name!r} cannot name a variable in the child")
    if signature.return_annotation is signature.empty:
        raise TypeError(f"{name} has no return annotation, which is the result's type")
    try:
        hints = typing.get_type_hints(fn, include_extras=True)
    except Exception as e:
        raise TypeError(
            f"{name}: its annotations cannot be resolved: {schema._type_name(type(e))}: {e}"
        ) from None
    parameters, classes = {}, []
    for p in signature.parameters.values():
        parameters[p.name], used = declared_with_classes(
            hints[p.name], f"{name}: parameter {p.name!r} cannot be"
        )
        classes += used
        if p.default is not p.empty:
            _, problems = parameters[p.name]._encoding(p.default)
            if problems:
                raise TypeError(
                    f"{name}: the default of parameter {p.name!r} is not of its type:\n"
                    f"{problems.listing()}"
                )
    result = hints["return"]
    declared, used = declared_with_classes(result, f"{name}: the result cannot be")
    try:
        one_name_each(list(dict.fromkeys(classes + used)), list(signature.parameters))
    except TypeError as e:
        raise TypeError(f"{name}: {e}") from None
    if validate is not None:
        if not callable(validate):
            raise TypeError(f"{name}: validate is not callable: {validate!r}")
        try:
            taking = inspect.signature(validate)
        except (TypeError, ValueError):
            taking = None
        if taking is not None:
            try:
                taking.bind(None, **dict.fromkeys(signature.parameters))
            except TypeError as e:
                raise TypeError(
                    f"{name}: validate cannot be called as validate(result, "
                    f"{', '.join(f'{p}=...' for p in signature.parameters)}): {e}"
                ) from None
    if model is not None and type(model) is not str:
        raise TypeError(
            f"{name}: model names a configured model, a str, not "
            f"{schema._type_qualname(type(model))}"
        )
    # Named without what `doc()` adds, which the schema carries once.
    bare = typing.get_type_hints(fn)
    taken = ", ".join(f"{p}: {schema._describe(bare[p])}" for p in signature.parameters)
    result_type = schema._describe(bare["return"])
    return Declaration(
        fn, fn.__module__, fn.__qualname__, inspect.cleandoc(fn.__doc__), parameters, result,
        declared, validate, model, _digest(fn),
        f"{fn.__name__}({taken}) -> {result_type}", result_type,
    )


def _digest(fn):
    """The SHA-256 hex digest of the source that declared `fn`, a function or a class: the
    submission's for a function compiled in a submission, whichever execution runs the declaring;
    its module's file otherwise, or what the module's loader gives; `None` when none can be
    read."""
    module = sys.modules.get(fn.__module__)
    code = None if isinstance(fn, type) else fn.__code__
    filename = code.co_filename if code else getattr(module, "__file__", None) or ""
    try:
        if filename == "<execution>":
            source = None if _submitted_source is None else _submitted_source(code)
        elif os.path.isabs(filename):
            with open(filename, "rb") as f:
                source = f.read()
        else:
            loader = getattr(module, "__loader__", None)
            source = loader.get_source(fn.__module__) if hasattr(loader, "get_source") else None
    except Exception:
        source = None
    if source is None:
        return None
    return hashlib.sha256(source.encode() if type(source) is str else source).hexdigest()


# ---------------------------------------------------------------------------- facilities


class Facility:
    """A reference to a facility -- an object an agent is given to act through -- which
    `outrig.facility(name)` makes for one of the session's bindings or services, and which an
    agent's `facilities` mapping holds in place of the binding or service it was given.

    Every operation on it -- an attribute read, a call, an item access, iteration, `len`,
    `repr`, a comparison -- is the same operation on what the calling agent's kernel holds for
    the facility, decided at each use: for a binding, that kernel's own proxy of it; for a
    service, that kernel's own object of it. So a child given a reference reaches the facility
    as itself, and its calls are its own.
    Outside every execution it raises `RuntimeError`, as `outrig.bindings` does. In a program on
    the host it is data to give an agent, and raises on use.
    """

    __module__ = "outrig"
    __slots__ = ("_kind", "_name")

    def __new__(cls, *args, **kwargs):
        raise TypeError("a facility reference is made by outrig.facility(name)")

    def __repr__(self):
        try:
            target = _target(self)
        except RuntimeError as e:
            kind, name = _identity(self)
            return f"<outrig.Facility, {kind} {name!r}, unresolved: {e}>"
        return repr(target)

    def __enter__(self):
        target = _target(self)
        enter = getattr(type(target), "__enter__", None)
        if enter is None:
            raise TypeError(f"'{schema._type_qualname(type(target))}' object does not support "
                            "the context manager protocol")
        return enter(target)

    def __exit__(self, *exc_info):
        target = _target(self)
        return type(target).__exit__(target, *exc_info)


def _reference(kind, name):
    """A reference to the facility of `kind` named `name`."""
    ref = object.__new__(Facility)
    object.__setattr__(ref, "_kind", kind)
    object.__setattr__(ref, "_name", name)
    return ref


def _identity(ref):
    """`(kind, name)` of `ref`, a `Facility`, read without resolving it."""
    return object.__getattribute__(ref, "_kind"), object.__getattribute__(ref, "_name")


def _target(ref):
    """What the calling execution's kernel holds for `ref`'s facility."""
    kind, name = _identity(ref)
    if _resolve is None:
        raise RuntimeError(
            f"a reference to {kind} {name!r} resolves in an agent's kernel, where OutRig runs agent "
            "code, and this Python is not one: here it is data to give an agent"
        )
    return _resolve(kind, name)


def _on_target(operation, reflected=False):
    """A method of `Facility`: `operation` applied to its target and the method's arguments, the
    target second for a reflected operator and for `isinstance`."""

    def method(self, *args, **kwargs):
        target = _target(self)
        if reflected:
            return operation(args[0], target, *args[1:])
        return operation(target, *args, **kwargs)

    return method


# Every other special method of `Facility`, each the same operation on its target, as
# `HostedRoot`'s are on its root.
_BINARY = "add sub mul truediv floordiv mod lshift rshift and or xor".split()
Facility.__getattribute__ = _on_target(getattr)
for _name in "setattr delattr iter next len bool hash str format dir int float abs".split():
    setattr(Facility, f"__{_name}__", _on_target(getattr(builtins, _name)))
for _name in [
    *"call getitem setitem delitem contains eq ne lt le gt ge index neg pos invert".split(),
    *_BINARY,
    *(f"i{op}" for op in [*_BINARY, "pow"]),
]:
    setattr(Facility, f"__{_name}__", _on_target(getattr(operator, f"__{_name}__")))
for _name in _BINARY:
    setattr(Facility, f"__r{_name}__", _on_target(getattr(operator, f"__{_name}__"), True))
Facility.__divmod__, Facility.__rdivmod__ = _on_target(divmod), _on_target(divmod, True)
Facility.__pow__, Facility.__rpow__ = _on_target(pow), _on_target(pow, True)
Facility.__instancecheck__ = _on_target(isinstance, True)
Facility.__length_hint__ = _on_target(operator.length_hint)
del _BINARY, _name


def facility(name):
    """A reference to the session's binding or service `name`, to give an agent in its
    `facilities=` dict: see `help(outrig.Facility)`. Making one asks nothing of the binding or the
    service, and a name the session has not bound is refused when the agent is constructed."""
    if type(name) is not str or not name:
        raise TypeError(f"a binding or service is named by a non-empty str, not {name!r}")
    return _reference(_kind_of(name), name)


# ---------------------------------------------------------------------------- agent classes


class _Marked:
    """A method `@outrig.agent` marked in a class body: a request channel, which the
    `outrig.Agent` subclass it is in reads as it is made. Any other class refuses it."""

    def __init__(self, fn, validate, model):
        self.fn, self.validate, self.model = fn, validate, model

    def __set_name__(self, owner, name):
        if not issubclass(owner, Agent):
            raise TypeError(
                f"{owner.__module__}.{owner.__qualname__}.{name}: @outrig.agent on a method marks "
                f"a request channel of an outrig.Agent subclass, and {owner.__qualname__} is not "
                "one; declare typed work for a child as a function instead"
            )


@dataclasses.dataclass(frozen=True)
class RequestMethod:
    """What a method of an `outrig.Agent` subclass marked `@outrig.agent` declares: one request
    channel, kept as its sender's `__outrig_channel__`."""

    doc: str  # the docstring, cleaned: the channel's description
    parameters: dict  # each parameter's name, after `self`, to the Schema of its type
    request_type: object  # None, the one parameter's type, or the generated message dataclass
    reply_type: object  # the return annotation
    request: object  # the request type's Schema
    reply: object  # the reply type's Schema
    classes: tuple  # every dataclass the two use
    key: object  # what a subclass restating the channel must declare alike


class _Attaching(abc.ABCMeta):
    """`outrig.Agent`'s metaclass, whose call constructs an instance and then attaches it: see
    `help(outrig.Agent)`."""

    def __call__(cls, *args, **kwargs):
        # Only the call the owner asked for is the root's: one made inside it is a child's.
        site = _SITE.set("root" if _SITE.get() == "owner" else None)
        try:
            agent = super().__call__(*args, **kwargs)
            given = vars(agent).pop("_outrig_given", None)
            if given is None:
                raise TypeError(f"{cls.__module__}.{cls.__qualname__}.__init__ did not call "
                                "super().__init__(**inputs, model=...), which gives outrig.Agent "
                                "what to launch the child with; nothing was launched")
            cls.__outrig_attach__(agent)
            agent._outrig = _launch(agent, *given)
        finally:
            _SITE.reset(site)
        return agent


class Agent(metaclass=_Attaching):
    """The base of an agent class: each instance is one long-lived child agent, and each method
    marked `@outrig.agent` is one of its request channels.

        class Reviewer(outrig.Agent):
            \"\"\"You review the repository in /workspace.\"\"\"

            @outrig.agent
            async def review(self, path: str) -> Verdict:
                \"\"\"Review the file at `path`.\"\"\"

        reviewer = Reviewer()
        verdict = await reviewer.review("src/main.py")

    The class's docstring starts the child's instructions. Marked methods are `async def`s with
    channel docstrings and parameter/return annotations that `outrig.schema` takes. A
    call checks its arguments and sends them as one request -- none as `None`, one as itself,
    several as a frozen dataclass the class holds, `<Class><Method>Message` -- and returns the
    request's handle at once: await it for the reply, of the return type. The body is never run.
    Generated names starting with `__` get an `Agent` prefix; name collisions are refused.
    Methods not marked are ordinary ones. Invalid method declarations raise `TypeError` when
    the class is made; unsafe dataclass names are refused when an instance is constructed,
    before its child launches.

    `Reviewer(**inputs, model=None)` runs the class's `__init__` to its end, then its
    `__outrig_attach__`, and only then attaches the instance: binds each input, which must be data,
    in the child as a variable, launches the child in the background -- on `model`, or on yours --
    and returns at once; a request made before the child exists waits for it. The child's first
    round is its own, to get ready in: `await reviewer.ready()` returns once it has ended, and
    raises what the launch met instead. `await reviewer.release()` ends the child and every request
    still open on it; `async with Reviewer() as reviewer:` waits for `ready()` on entry and releases
    on leaving. `model_requests=n`, or `(n, warnings)`, is the child's own model-request limit.

    In the child, the instance is `self`: the same object, not a copy, so `self._task` there is what
    `__init__` stored, and an ordinary method runs in whichever agent calls it. A request method
    called on `self` there raises `TypeError`: requests are how its maker asks. The two agents share
    `self` from two threads: one attribute read or write is atomic, a compound update is not. A
    module's globals are shared by every agent that imports it; keep per-agent state on `self`. The
    child holds `self`, so nothing collects an instance while its child lives: it ends as it is
    released, as the agent that made it is, or as the session ends. A session's owner can construct
    one as a root, in a kernel of its own, where it is `self` and needs no marked method.

    `Reviewer(**inputs, facilities={"files": files})` gives the child, beside its data, the objects
    it acts through, by name, kept as `reviewer.facilities`; a name is a variable's, not `outrig`,
    `self`, an input's name or a bound class's. A binding's proxy becomes a reference to that
    binding (`help(outrig.Facility)`); a proxy of an object a binding returned, a coroutine and a
    generator are refused, naming the entry; anything else is the object itself, shared. The child
    is told of these and of no other binding -- in its instructions, as globals where the name is
    free, by `outrig.bindings` and `runtime.facilities` -- and without `facilities=` sees what this
    agent sees. The mapping decides what an agent is told, not what it may reach, which is the
    session's either way.

    A subclass's `__init__` passes the base its keywords with `super().__init__(**inputs,
    model=...)`, which launches nothing; one that does not raises `TypeError` once it returns.
    Define `__outrig_attach__(self)` to finish what `__init__` cannot -- state a mixin's `__init__`
    sets after the subclass's own, say: OutRig calls it on the class, so it needs no `super()`, and
    ignores what it returns. Define `__outrig_instructions__(self)` to return the `outrig.Section`s
    -- say, the task the constructor stored -- that the child's instructions carry after the
    docstring: OutRig calls it once, after attachment's checks, so `self.facilities` reads as the
    child's will. It should call no model and make no hosted call; nothing else of the instance is
    read. A request method called before the instance is attached -- in `__init__` or either hook --
    raises `TypeError`. A constructor or hook that raises, a return that is not `Section`s or a
    section past its bound launches nothing, and the exception is the constructor call's; what it
    did to your own objects stands, since OutRig rolls nothing back. An agent constructed inside one
    is attached at once, and its child runs on if the constructor then raises, until its maker is
    released or the session ends. The metaclass derives from `abc.ABCMeta`, so abstract mixins work;
    a mixin whose metaclass is another raises `TypeError` as the class is made.

    In a host program, `Reviewer(session=...)` starts a root child of that session (or the current
    session), on `model` or `default-model`. Its types cross as data, and replies are decoded in
    the program. The instance stays on the host, so its child has no `self`. Construct it inside
    the session's `async with`; releasing either ends the child. `session=` and `history=` are
    host-only; `facilities=` is a kernel's.
    """

    # What the runtime keeps of the instance, once it is attached; and the request channels its
    # class declares, each by name its sender.
    _outrig = None
    _outrig_channels = {}

    def __init_subclass__(cls, **kwargs):
        """Check the subclass's declaration as it is made."""
        super().__init_subclass__(**kwargs)
        _declare_class(cls)

    def __init__(self, *, model=None, model_requests=None, session=None, facilities=None,
                 history=None, **inputs):
        """See `help(outrig.Agent)`."""
        name = f"{type(self).__module__}.{type(self).__qualname__}"
        # A root its session's owner constructs is given work by its channels and its task; a
        # child's one way to be given work is a request.
        if not type(self)._outrig_channels and _SITE.get() != "root":
            raise TypeError(f"{name} declares no request channel -- no method marked "
                            "@outrig.agent -- so an instance of it would answer nothing")
        if model is not None and type(model) is not str:
            raise TypeError(f"model names a configured model, a str, not "
                            f"{schema._type_qualname(type(model))}")
        if facilities is not None and type(facilities) is not dict:
            raise TypeError(f"facilities is a dict of names to facilities, not "
                            f"{schema._type_qualname(type(facilities))}")
        if history is not None and type(history) is not dict:
            raise TypeError(f"history is a conversation Session.export_history returned, a dict, "
                            f"not {schema._type_qualname(type(history))}")
        limited = model_requests_line(model_requests, f"{type(self).__qualname__}()")
        if _launch is None:
            raise RuntimeError(f"an instance of {name} runs in an agent's kernel, where OutRig "
                               "runs agent code, or in a program `outrig run-new` runs, and this "
                               "Python is neither")
        # The agent's own mapping, a copy, from here on; and what the metaclass attaches the
        # instance with, once its construction has finished.
        self._outrig_facilities = None if facilities is None else dict(facilities)
        self._outrig_given = (inputs, model, session, self._outrig_facilities, limited, history)

    def assess(self):
        """Optional application assessment context: serializable data or None. May be async.
        Repeated calls must not prepare or save work.
        """
        return None

    @property
    def facilities(self):
        """This agent's mutable facilities dict, a copy of facilities=; the attribute is read-only.

        After attachment, binding proxies become outrig.Facility references. Without facilities=,
        a copy of its maker's mapping at attachment, or None when its maker sees all bindings.
        """
        return self.__dict__.get("_outrig_facilities")

    @property
    def plans(self):
        """The child's acknowledged intent before any reply, without a message, host call or round.

        Includes archived lists; survives release. Agent parents only. Before launch, agent is None.
        """
        runs = _runs(self)
        record = getattr(runs, "record", None)
        if record is None:
            raise RuntimeError("plans are read by an agent parent; Python host reads are not available")
        return record.plan_snapshot()

    def __outrig_attach__(self):
        # No docstring: `help(outrig.Agent)` has no room for one, and says what this hook is. This
        # one does nothing.
        pass

    def __outrig_instructions__(self):
        # No docstring: `help(outrig.Agent)` has no room for one, and says what this is.
        return ()

    async def ready(self):
        """Return once the child has ended its first round, which is its own, to get ready in.

        Raises what the launch met instead -- `ValueError` for an unknown model,
        `outrig.AgentLimitReached`, `outrig.SessionClosing` -- or `outrig.BudgetExhausted` or
        `outrig.AgentRequestFailed` when the child cannot have that round, or
        `outrig.AgentReleased` when the instance was released first. Awaiting it again answers
        the same.
        """
        await _runs(self).ready()

    async def release(self):
        """End the child, and every request still open on it with `outrig.AgentReleased`, which
        each call raises from now on. Returns once it has ended; a second call, once the first
        has."""
        await _runs(self).release("explicit")

    async def __aenter__(self):
        try:
            await self.ready()
        except BaseException:
            await _runs(self).release("async_with")
            raise
        return self

    async def __aexit__(self, *exc_info):
        await _runs(self).release("async_with")


# The largest count a model-request limit or warning may be: what the engine counts in.
MODEL_REQUESTS_MAX = 2**32 - 1


def model_request_count(value, what, optional=False):
    """`value`, checked as a count of model requests: an int of at least 1, or `None` when
    `optional`."""
    if value is None and optional:
        return None
    if type(value) is not int or not 1 <= value <= MODEL_REQUESTS_MAX:
        raise (ValueError if type(value) is int else TypeError)(
            f"{what} is a count of model requests, an int of at least 1, not {value!r}"
        )
    return value


def model_requests_line(value, what):
    """What `model_requests=`, given to `what`, says to the engine: `None` for the session's
    limit and warnings; an int, the limit, with the session's warnings; or a `(limit, warnings)`
    pair, `warnings` a list of the counts remaining at which the child's model is warned."""
    if value is None:
        return None
    if type(value) is int:
        return {"limit": model_request_count(value, f"{what}: model_requests"), "warnings": None}
    if type(value) is tuple and len(value) == 2 and isinstance(value[1], (list, tuple)):
        limit, warnings = value
        return {
            "limit": model_request_count(limit, f"{what}: model_requests' limit"),
            "warnings": [model_request_count(w, f"{what}: a model_requests warning")
                         for w in warnings],
        }
    raise TypeError(f"{what}: model_requests is an int, the limit, or a (limit, warnings) pair, "
                    f"not {value!r}")


def _runs(agent):
    """What the runtime keeps of `agent`, an agent class's instance, once it is attached."""
    if agent._outrig is None:
        raise TypeError(f"this {type(agent).__qualname__} is not attached yet: its child launches "
                        "once its construction -- __init__, __outrig_attach__, then "
                        "__outrig_instructions__ -- has finished")
    return agent._outrig


def contributions(agent):
    """The sections `agent`'s class's `__outrig_instructions__` returns, checked, each as the
    `{"title", "text"}` its child's instructions are composed from.

    `TypeError` for what is not an iterable of `Section` with a `str` title and text, and
    `ValueError`, naming the section, for one past a bound. Each title and text is added to the
    total as it is read, so a hook that never stops is refused at the bound. An exception the
    hook raises is the caller's.
    """
    cls = type(agent)
    hook = f"{cls.__module__}.{cls.__qualname__}.__outrig_instructions__"
    returned = cls.__outrig_instructions__(agent)
    refusal = (f"{hook} returns an iterable of outrig.Section, not "
               f"{schema._type_qualname(type(returned))}")
    if isinstance(returned, (str, bytes)):
        raise TypeError(refusal)
    try:
        # As `for` reads it: `__iter__`, else `__getitem__` from 0 up to an `IndexError`.
        items = iter(returned)
    except TypeError as error:
        raise TypeError(refusal) from error
    sections, total = [], 0
    for number, section in enumerate(items, 1):
        if not isinstance(section, Section):
            raise TypeError(f"{hook} returns an iterable of outrig.Section, and item {number} is "
                            f"{schema._type_qualname(type(section))}")
        title, text = section.title, section.text
        if type(title) is not str or type(text) is not str:
            raise TypeError(f"{hook} returns a Section whose title and text are each a str, not "
                            f"{schema._type_qualname(type(title))} and "
                            f"{schema._type_qualname(type(text))}")
        # What is sent: a lone surrogate becomes the escape the protocol line carries.
        size = len(text.encode("utf-8", "backslashreplace"))
        total += len(title.encode("utf-8", "backslashreplace")) + size
        where = f"{hook}: section {number}, {title[:SECTION_TITLE_MAX]!r},"
        if not 1 <= len(title) <= SECTION_TITLE_MAX:
            raise ValueError(f"{where} has a title of {len(title)} characters; a title is 1 to "
                             f"{SECTION_TITLE_MAX}")
        if size > SECTION_TEXT_MAX:
            raise ValueError(f"{where} has {size} bytes of text; a section's text is at most "
                             f"{SECTION_TEXT_MAX}")
        if total > SECTIONS_MAX:
            raise ValueError(f"{where} brings the sections to {total} bytes; together they are "
                             f"at most {SECTIONS_MAX}")
        sections.append({"title": title, "text": text})
    return sections


def _declare_class(cls):
    """Check `cls`, an `Agent` subclass being made, and make each method it marks
    `@outrig.agent` the sender of its request channel; `TypeError` naming what is wrong."""
    where = f"{cls.__module__}.{cls.__qualname__}"
    if not cls.__doc__ or not cls.__doc__.strip():
        raise TypeError(f"{where} has no docstring, which is the first part of its child's "
                        "instructions")
    senders, own = {}, []
    for base in reversed(cls.__mro__[1:]):
        senders.update(vars(base).get("_outrig_channels", {}))
    for member, value in list(vars(cls).items()):
        if type(value) in (staticmethod, classmethod) and type(value.__func__) is _Marked:
            wrap = f"@{type(value).__name__}"
            raise TypeError(f"{where}.{member}: a request channel is a method of the instance, "
                            f"which {wrap} would make it not; remove {wrap}")
        if type(value) is _Marked:
            name = f"{where}.{member}"
            if member == "__child_questions":
                raise TypeError(f"{name}: __child_questions is reserved for runtime.questions")
            if member == "user" or any(member in vars(c) for c in Agent.__mro__):
                taken = "the user channel's" if member == "user" else "a member of outrig.Agent"
                raise TypeError(f"{name}: a request channel cannot be named {member!r}, which is "
                                f"{taken}")
            base = senders.get(member)
            if base is None and any(member in vars(b) for b in cls.__mro__[1:]):
                raise TypeError(f"{name} would make a base class's ordinary member a request "
                                "channel; name the channel otherwise")
            method = _method(cls, member, value, base and base.__outrig_channel__)
            senders[member] = _sender(member, method, value.fn)
            setattr(cls, member, senders[member])
            value = value.fn
        if type(value) is types.FunctionType:
            own.append(value)
    for member, sender in senders.items():
        if inspect.getattr_static(cls, member, None) is not sender:
            raise TypeError(f"{where}.{member} replaces request channel {member!r} with an "
                            "ordinary member; restate it marked @outrig.agent with the same "
                            "signature, or name the member otherwise")
    seen = {}
    for member, sender in senders.items():
        for c in sender.__outrig_channel__.classes:
            other, by = seen.setdefault(c.__name__, (c, member))
            if other is not c:
                raise TypeError(
                    f"{where}.{by} and {where}.{member} use two classes named {c.__name__!r}, "
                    f"{schema._type_qualname(other)} and {schema._type_qualname(c)}; each is "
                    "bound in the child under its name, where one name holds one class"
                )
    cls._outrig_channels = senders
    # Its module's file; or, for a class a submission declared, that submission's source, which
    # any function its body defined -- not one bound there from elsewhere -- was compiled from.
    own = [fn for fn in own if fn.__code__.co_qualname.startswith(f"{cls.__qualname__}.")]
    cls._outrig_digest = _digest(own[0] if own else cls)


def _method(cls, member, marked, base):
    """What `marked`, `cls`'s method `member`, declares, or `TypeError` naming it and what is
    wrong. Restating `base`, a base class's channel, it must declare the same, and keeps that
    channel's types."""
    fn, name = marked.fn, f"{cls.__module__}.{cls.__qualname__}.{member}"
    if marked.model is not None:
        raise TypeError(f"{name}: a request method takes no model=; an instance's child runs on "
                        f"one model, which the constructor's model= names: "
                        f"{cls.__name__}(model=...)")
    if marked.validate is not None:
        raise TypeError(f"{name}: a request method takes no validate=; its reply is checked "
                        "against its type")
    if not inspect.iscoroutinefunction(fn):
        raise TypeError(f"{name}: @outrig.agent marks an `async def` method, not {fn!r}")
    if not fn.__doc__ or not fn.__doc__.strip():
        raise TypeError(f"{name} has no docstring, which describes its channel to the child")
    signature = inspect.signature(fn)
    parameters = list(signature.parameters.values())
    if not parameters or parameters[0].name != "self":
        raise TypeError(f"{name}: a request method's first parameter is self")
    parameters = parameters[1:]
    for p in parameters:
        if p.kind in (p.VAR_POSITIONAL, p.VAR_KEYWORD):
            raise TypeError(
                f"{name} takes {'*' if p.kind is p.VAR_POSITIONAL else '**'}{p.name}; a request "
                "has one fixed shape, each parameter one part of it"
            )
        if p.annotation is p.empty:
            raise TypeError(f"{name}: parameter {p.name!r} has no type annotation")
    if signature.return_annotation is signature.empty:
        raise TypeError(f"{name} has no return annotation, which is the reply's type")
    try:
        hints = typing.get_type_hints(fn, include_extras=True)
    except Exception as e:
        raise TypeError(
            f"{name}: its annotations cannot be resolved: {schema._type_name(type(e))}: {e}"
        ) from None
    schemas = {}
    for p in parameters:
        schemas[p.name], _ = declared_with_classes(
            hints[p.name], f"{name}: parameter {p.name!r} cannot be"
        )
        if p.default is not p.empty:
            _, problems = schemas[p.name]._encoding(p.default)
            if problems:
                raise TypeError(
                    f"{name}: the default of parameter {p.name!r} is not of its type:\n"
                    f"{problems.listing()}"
                )
    reply, used = declared_with_classes(hints["return"], f"{name}: the reply cannot be")
    key = ([(p.name, p.kind, p.default, schemas[p.name].text()) for p in parameters], reply.text())
    doc = inspect.cleandoc(fn.__doc__)
    if base is not None:
        if key != base.key:
            raise TypeError(f"{name} restates a base class's request channel with another "
                            "signature, which code written against the base would not send; "
                            "restate it alike, or name it otherwise")
        return dataclasses.replace(base, doc=doc)
    if len(parameters) > 1:
        title = cls.__name__ + "".join(part[:1].upper() + part[1:] for part in member.split("_"))
        # A private agent class is allowed, but its generated dataclass is bound as a child
        # global. Keep the original name intact after a safe prefix, then check collisions.
        if title.startswith("__"):
            title = "Agent" + title
        if title + "Message" in vars(cls):
            raise TypeError(f"{name}: its request is the dataclass {title}Message, a name "
                            f"{cls.__qualname__} already gives a member of its own")
        fields = []
        for p in parameters:
            field = {"kw_only": p.kind is p.KEYWORD_ONLY}
            # A default the dataclass could share between messages is made afresh for each.
            if p.default is not p.empty and type(p.default).__hash__ is None:
                field["default_factory"] = functools.partial(copy.deepcopy, p.default)
            elif p.default is not p.empty:
                field["default"] = p.default
            fields.append((p.name, hints[p.name], dataclasses.field(**field)))
        request_type = dataclasses.make_dataclass(
            title + "Message", fields, frozen=True, module=cls.__module__
        )
        setattr(cls, request_type.__name__, request_type)
    else:
        request_type = hints[parameters[0].name] if parameters else None
    request, also = declared_with_classes(request_type, f"{name}: the request cannot be")
    return RequestMethod(doc, schemas, request_type, hints["return"], request, reply,
                         tuple(dict.fromkeys(also + used)), key)


def _sender(member, method, fn):
    """The method a channel's mark becomes: a call binds its arguments to `fn`'s signature,
    checks each against its type, and sends the request they make, returning its handle."""
    signature = inspect.signature(fn)

    @functools.wraps(fn)
    def send(self, *args, **kwargs):
        bound = signature.bind(self, *args, **kwargs)
        bound.apply_defaults()
        arguments = dict(list(bound.arguments.items())[1:])
        wrong = []
        for name, value in arguments.items():
            _, problems = method.parameters[name]._encoding(value)
            wrong += [f"  {name}{p.path[1:]}: {p.message}" for p in problems.found]
        if wrong:
            raise TypeError(
                f"{type(self).__qualname__}.{member}() was given arguments outside their "
                "declared types:\n" + "\n".join(wrong)
            )
        if len(arguments) > 1:
            message = method.request_type(**arguments)
        else:
            message = next(iter(arguments.values()), None)
        return _runs(self).request(self, member, message)

    send.__doc__ = f"{method.doc}\n\n{_REQUEST_NOTE}"
    send.__outrig_channel__ = method
    return send
