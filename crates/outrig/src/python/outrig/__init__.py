"""OutRig's own package, imported by agent code in a kernel and by a program on the host.

`outrig.schema` declares types, decodes JSON into them strictly, and renders their JSON Schema:
see `help(outrig.schema)`.
`outrig.code` prints bounded, line-numbered code views: see `help(outrig.code)`.

In an agent's kernel, `outrig.runtime` is the runtime of the execution reading it -- what the
`runtime` global is, reachable from a module's code too -- and `outrig.bindings[name]` is that
execution's own proxy of a binding, whatever the kernel's globals now hold under its name.
`outrig.facility(name)` is a reference to the binding `name` that resolves the same way wherever
it is used, which is how one agent gives another a binding: see `help(outrig.Facility)`.

In a program `outrig run-new <script.py>` runs on the host, `outrig.config()` is a read-only view of
the configuration it loaded, and `outrig.Session` enters a session the engine starts for it: see
`help(outrig.config)` and `help(outrig.Session)`. An `outrig.Agent` subclass constructed there is
a child of the session, its replies decoded into the program's own classes; construct it, and
leave its `async with`, inside the session's. The explicit `runtime.spawn` has no counterpart
there.

Agent code launches a child agent with `runtime.spawn`, and the work it gives one ends with a
value or with an `outrig.AgentError`: see `help(outrig.AgentError)` and `help(outrig.Request)`.
`@outrig.agent` declares such work as a typed `async def`, each call of which runs in a child of
its own: see `help(outrig.agent)`. A subclass of `outrig.Agent` declares a long-lived child
instead, whose methods marked `@outrig.agent` are its request channels: see `help(outrig.Agent)`.

A channel the session's owner declares ends in the owner's own messaging rather than at an agent:
its `send` raises an `outrig.ChannelError` when the message was not taken, or may not have been,
and its `receive` when the channel was closed: see `help(outrig.ChannelError)`.

Each service the session's owner serves from Rust is an `outrig.Service`, its methods calls to
the host by value; a call that returns no result raises `outrig.ServiceError`: see
`help(outrig.Service)`. Each MCP server the session places is an `outrig.McpService`, a method per
tool by the tool's exact name, whose calls return an `outrig.McpResult` -- content blocks in
order, structured content -- and raise `outrig.ToolError` for a result the server marked an
error, and an `outrig.McpError` saying whether a call that failed reached the server --
`NotDispatched`, `MayHaveDispatched` or `ResponseReceived`: see `help(outrig.McpService)`,
`help(outrig.McpResult)` and `help(outrig.McpError)`.

An agent records TODO lists with `runtime.plans`; `outrig.Item`, `outrig.ExpectedOutput` and
`outrig.ReportedOutput` declare their items and inert deliverables. See `help(runtime.plans)`;
these records assert progress without checking files, criteria, or request completion.

`outrig.skills` reaches the session's skills, whose code imports as `outrig_skills.<name>`: see
`help(outrig.skills)`.
"""

from . import code, schema, skills
from ._plans import Item, ExpectedOutput, ReportedOutput
from ._questions import Question, Choice, Answer, QuestionContext, QuestionReference
from ._agents import (
    Agent,
    AgentError,
    AgentLimitReached,
    AgentReleased,
    AgentRequestFailed,
    BudgetExhausted,
    ChannelClosed,
    ChannelError,
    CompletionRejected,
    Facility,
    Request,
    RequestCancelled,
    RequestEnded,
    Resolution,
    Section,
    SendNotAccepted,
    SendRefused,
    SendUncertain,
    SessionClosing,
    SessionSuspended,
    Status,
    UnreadableDelivery,
    agent,
    facility,
)
from ._mcp import (
    AdmissionClosed,
    InvalidArguments,
    MayHaveDispatched,
    McpAudio,
    McpBlock,
    McpError,
    McpImage,
    McpOther,
    McpRelisted,
    McpResource,
    McpResourceLink,
    McpResult,
    McpService,
    McpText,
    McpTool,
    NotDispatched,
    Paused,
    ProtocolError,
    ResponseReceived,
    ServiceUnavailable,
    ToolError,
    UnknownTool,
)
from ._services import Service, ServiceError, ServiceMethod

__all__ = [
    "Item", "ExpectedOutput", "ReportedOutput",
    "Question", "Choice", "Answer", "QuestionContext", "QuestionReference",
    "code",
    "schema",
    "skills",
    "AdmissionClosed",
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
    "InvalidArguments",
    "MayHaveDispatched",
    "McpAudio",
    "McpBlock",
    "McpError",
    "McpImage",
    "McpOther",
    "McpRelisted",
    "McpResource",
    "McpResourceLink",
    "McpResult",
    "McpService",
    "McpText",
    "McpTool",
    "NotDispatched",
    "Paused",
    "ProtocolError",
    "Request",
    "RequestCancelled",
    "RequestEnded",
    "Resolution",
    "ResponseReceived",
    "Section",
    "SendNotAccepted",
    "SendRefused",
    "SendUncertain",
    "Service",
    "ServiceError",
    "ServiceMethod",
    "ServiceUnavailable",
    "SessionClosing",
    "SessionSuspended",
    "Status",
    "ToolError",
    "UnknownTool",
    "UnreadableDelivery",
    "agent",
    "facility",
]

# What only a kernel has. `outrig._kernel` binds each as the interpreter starts; anywhere else,
# asking for one says why there is none.
_KERNEL_ONLY = frozenset({"runtime", "bindings"})
# What only a program on the host has, bound by `outrig._host`. Absent anywhere else, so that
# `hasattr` answers rather than raises.
_HOST_ONLY = frozenset(
    {
        "config",
        "Session",
        "Mount",
        "MountCapture",
        "MountCaptureRequest",
        "SnapshotGuarantee",
        "SnapshotWriter",
        "Application",
        "McpCommand",
        "McpSidecar",
        "McpPrimaryView",
        "McpUrl",
        "McpPolicy",
        "Event",
        "Producer",
        "Missed",
        "ShutdownReport",
        "ShutdownException",
        "current_session",
    }
)


def __getattr__(name):
    if name in _KERNEL_ONLY:
        raise RuntimeError(
            f"outrig.{name} exists only in an agent's kernel, where OutRig runs agent code, and "
            "this Python is not one"
        )
    if name in _HOST_ONLY:
        raise AttributeError(
            f"outrig.{name} exists only in a program `outrig run-new` runs on the host, and this "
            "Python is not one"
        )
    raise AttributeError(f"module 'outrig' has no attribute {name!r}")
