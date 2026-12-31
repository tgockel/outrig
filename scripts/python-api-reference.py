#!/usr/bin/env python3
"""Python API reference rendering.

Renders `doc/reference/python.md` from the docstrings of the `outrig` Python package in
`crates/outrig/src/python/outrig/`: each name a program on the host uses, with its declaration
and its docstring, which is what `help()` shows. The source is read, never imported: the package
needs a live connection to an engine.

  Check -- the default. Renders in memory and diffs against the committed page; writes nothing.
  Write -- `--write`. Writes the page. This is the command to run after a docstring changes.

Either mode fails, naming what is wrong, when a name `outrig/__init__.py` exports is not on the
page, when the page shows a name it no longer exports, when a public method has no docstring,
and when a line of the page is longer than 100 characters.

Exit code 0 on success, 1 on any failure, with the reason on stderr. Standard library only.
"""

import argparse
import ast
import difflib
import sys
import textwrap
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
PACKAGE = REPO_ROOT / "crates" / "outrig" / "src" / "python" / "outrig"
PAGE = "doc/reference/python.md"
MAX_WIDTH = 100
DIFF_MAX = 60  # the diff lines a failed check prints

LEAD = (
    "The names of the `outrig` package a program `outrig run-new <script.py>` runs on the host "
    "uses, each with its declaration and its docstring, which is what `help()` shows; the last "
    "section lists those only agent code uses. [Host programs](../usage/host-programs.md) says how "
    "such a program runs, and [Python Runtime](../concepts/python-runtime.md) describes the agents "
    "it drives. Generated from the package's source by `scripts/python-api-reference.py`: change a "
    "docstring, then run it with `--write`."
)

# Each section: its title, its intro, the file its names are defined in, and the names, each as a
# program writes it -- `outrig.<name>` for one the package exports, the bare name for a class a
# program meets only as a value. A public module's section opens with the module's docstring.
SECTIONS = [
    (
        "`outrig`",
        "The package's own docstring, which `help(outrig)` shows: what each part of the package "
        "is for, and where it runs.",
        "__init__.py",
        [],
    ),
    (
        "Configuration",
        "`outrig.config()` returns the configuration `outrig run-new` loaded, a `Config`, whose "
        "parts are the classes after it. A program meets these classes only as values: none is a "
        "name in `outrig`.",
        "_host.py",
        ["outrig.config", "Config", "Model", "Alias", "Provider", "Events"],
    ),
    (
        "Sessions",
        "A program runs agents in a session it owns: an `outrig.Session`, entered with `async "
        "with`, which `outrig.current_session()` returns inside the block. An `outrig.Mount` is a "
        "directory its container sees, an `outrig.Application` the code its agent classes are "
        "in, and its `events()` yields an `outrig.Event` for each record, with an "
        "`outrig.Missed` where records were lost. See [Host "
        "programs](../usage/host-programs.md#sessions).",
        "_host.py",
        [
            "outrig.Session",
            "outrig.Producer",
            "outrig.Mount",
            "outrig.MountCapture",
            "outrig.MountCaptureRequest",
            "outrig.SnapshotGuarantee",
            "outrig.SnapshotWriter",
            "outrig.Application",
            "outrig.current_session",
            "outrig.Event",
            "outrig.Missed",
        ],
    ),
    (
        "Questions",
        "Agents ask the session owner with `runtime.ask(outrig.Question(...))`, returning a "
        "request handle immediately. See [Questions to the session owner]"
        "(../concepts/python-runtime.md#questions-to-the-session-owner).",
        "_questions.py",
        ["outrig.Question", "outrig.Choice", "outrig.QuestionContext", "outrig.QuestionReference", "outrig.Answer"],
    ),
    (
        "Questions from children",
        "A child asks its parent with `runtime.ask`. Every agent receives its children's "
        "questions on `runtime.questions`, a `QuestionEndpoint`; taking one returns a "
        "`QuestionDelivery`. These are agent-kernel values, not host-program APIs.",
        "_interpreter.py",
        ["QuestionEndpoint", "QuestionDelivery"],
    ),
    (
        "Agent plans",
        "Agent-owned TODO lists, available as `runtime.plans` only in kernels.",
        "_plans.py",
        ["outrig.Item", "outrig.ExpectedOutput", "outrig.ReportedOutput",
         "Plans", "Plan", "PlanView", "PlansView", "PlanSnapshot"],
    ),
    (
        "Answering questions",
        "A host program reads `session.questions` independently of its events and explicitly "
        "answers, declines, or cancels each question. A normal message never answers one.",
        "_host.py",
        ["OpenQuestion"],
    ),
    (
        "MCP services",
        "A session places the MCP servers a program declares with `outrig.Session(mcp=[...])` -- "
        "an `outrig.McpCommand`, an `outrig.McpSidecar`, an `outrig.McpPrimaryView` or an "
        "`outrig.McpUrl` each -- "
        "beside those the configuration declares, and starts them as an `outrig.McpPolicy` says. "
        "After entry, `session.mcp` maps each name to an `McpOutcome`, with an `McpCause` for one "
        "that did not start, met only as values. See "
        "[MCP Servers](../concepts/mcp-servers.md#in-a-session-mcp-services).",
        "_host.py",
        [
            "outrig.McpCommand",
            "outrig.McpSidecar",
            "outrig.McpPrimaryView",
            "outrig.McpUrl",
            "outrig.McpPolicy",
            "McpOutcome",
            "McpCause",
        ],
    ),
    (
        "Shutdown",
        "Leaving a session's `async with` block shuts it down and sets its `shutdown_report`, an "
        "`outrig.ShutdownReport`, whose fields hold the classes after it, met only as values. "
        "When the engine cannot prove that everything the session started stopped, leaving raises "
        "`outrig.ShutdownException`.",
        "_host.py",
        [
            "outrig.ShutdownReport",
            "ClosedBy",
            "Stopped",
            "ExecutionOutcome",
            "HostedCall",
            "ServiceCall",
            "McpServiceStop",
            "McpUncertainCall",
            "RequestOutcome",
            "BindingStop",
            "EventDelivery",
            "LogLoss",
            "outrig.ShutdownException",
        ],
    ),
    (
        "Agents",
        "A program's agents are instances of `outrig.Agent` subclasses, each a child agent in a "
        "session the program owns, whose methods marked `@outrig.agent` are its request channels. "
        "A call of one returns a `Handle` at once, whose `status` is an `outrig.Status`; a program "
        "never constructs a `Handle`. A class adds to its child's instructions by returning "
        "`outrig.Section`s from `__outrig_instructions__`. See "
        "[Host programs](../usage/host-programs.md#agent-classes).",
        "_agents.py",
        ["outrig.Agent", "outrig.agent", "Handle", "outrig.Status", "outrig.Section"],
    ),
    (
        "Errors",
        "A request that ends without an accepted answer raises one of these from `await handle`, "
        "unless it failed on the caller's side: a typed call whose `validate=` raised raises that "
        "exception, and a model that is not configured, or work too long to send, raises "
        "`ValueError`. Each of these is an `outrig.AgentError`, so `except outrig.AgentError` "
        "catches them all and lets the caller's errors through.",
        "_agents.py",
        [
            "outrig.AgentError",
            "outrig.CompletionRejected",
            "outrig.AgentRequestFailed",
            "outrig.RequestCancelled",
            "outrig.AgentReleased",
            "outrig.AgentLimitReached",
            "outrig.BudgetExhausted",
            "outrig.SessionClosing",
            "outrig.SessionSuspended",
            "outrig.RequestEnded",
        ],
    ),
    (
        "`outrig.code`",
        "Code navigation works both in a kernel and in a host program, on that program's files.",
        "code.py",
        ["outrig.code.lines", "outrig.code.grep", "outrig.code.block", "outrig.code.symbols",
         "outrig.code.Span", "outrig.code.Match", "outrig.code.Symbol", "outrig.code.LIMIT"],
    ),
    (
        "`outrig.schema`",
        "The types an agent class's requests and replies carry are ones `outrig.schema` takes. Its "
        "docstring, which `help(outrig.schema)` shows, says which.",
        "schema.py",
        [
            "outrig.schema.declare",
            "outrig.schema.Schema",
            "outrig.schema.doc",
            "outrig.schema.alias",
            "outrig.schema.DecodeError",
            "outrig.schema.Problem",
            "outrig.schema.PROBLEMS_MAX",
        ],
    ),
]

KERNEL_INTRO = (
    "Agent code in an agent's kernel uses these names, as [Python "
    "Runtime](../concepts/python-runtime.md) describes; a program on the host has no use for them. "
    "What a program meets if it reads one:"
)
# The names only an agent's kernel uses, with what a program on the host meets if it reads one.
KERNEL_ONLY = {
    "runtime": "reading it raises `RuntimeError`.",
    "bindings": "reading it raises `RuntimeError`.",
    "skills": "each of its functions raises `RuntimeError`.",
    "Request": "declares a channel for `runtime.spawn`, which a program does not have.",
    "facility": "makes a reference, which `facilities=` refuses on the host.",
    "Facility": "what `outrig.facility` makes; each use of one raises `RuntimeError`.",
    "Service": "the class of a service's object, which only a kernel holds.",
    "ServiceError": "what a call of a service's method raises, which only a kernel makes.",
    "ServiceMethod": "what a service's object lists of its methods, which only a kernel holds.",
    "McpService": "the class of an MCP service's object, which only a kernel holds.",
    "McpTool": "what an MCP service's `tool` returns, which only a kernel holds.",
    "McpRelisted": "what an MCP service's `relist` returns, which only a kernel holds.",
    "McpResult": "what a call of an MCP service's tool returns, which only a kernel makes.",
    "McpBlock": "the base of an `McpResult`'s content blocks, which only a kernel makes.",
    "McpText": "an `McpResult`'s text block, which only a kernel makes.",
    "McpImage": "an `McpResult`'s image block, which only a kernel makes.",
    "McpAudio": "an `McpResult`'s audio block, which only a kernel makes.",
    "McpResource": "an `McpResult`'s embedded resource block, which only a kernel makes.",
    "McpResourceLink": "an `McpResult`'s resource link block, which only a kernel makes.",
    "McpOther": "an `McpResult`'s block of a kind not modeled, which only a kernel makes.",
    "McpError": "what a call of an MCP service's tool raises, which only a kernel makes.",
    "NotDispatched": "an `McpError` of a call its server never got, which only a kernel makes.",
    "MayHaveDispatched": "an `McpError` of a call its server may have done, only in a kernel.",
    "ResponseReceived": "an `McpError` of a call its server answered, only in a kernel.",
    "UnknownTool": "a `NotDispatched` for a tool not in the listing, only in a kernel.",
    "InvalidArguments": "a `NotDispatched` for arguments the schema refused, only in a kernel.",
    "ServiceUnavailable": "a `NotDispatched` for a server not connected, only in a kernel.",
    "AdmissionClosed": "a `NotDispatched` for a call made as the session closed, in a kernel.",
    "Paused": "a `NotDispatched` for a call of a paused MCP service, only in a kernel.",
    "ProtocolError": "a `ResponseReceived` for an error its server answered, only in a kernel.",
    "ToolError": "what a call raises for a result its MCP server marked an error, in a kernel.",
    "ChannelError": "the base of what an external channel raises, which only a kernel holds.",
    "ChannelClosed": "what an external channel raises once closed, which only a kernel holds.",
    "SendRefused": "what an external channel's `send` raises, which only a kernel holds.",
    "SendNotAccepted": "what an external channel's `send` raises, which only a kernel holds.",
    "SendUncertain": "what an external channel's `send` raises, which only a kernel holds.",
    "Resolution": "what an external channel's `resolve` returns, which only a kernel holds.",
    "UnreadableDelivery": "what an external channel's `receive` may raise, only in a kernel.",
}

# Never constructed by a program; their constructors take internals.
HIDDEN_CONSTRUCTORS = {"Plans", "Plan", "Handle", "Schema"}

FUNCTIONS = (ast.FunctionDef, ast.AsyncFunctionDef)


def fail(message):
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def fill(text):
    return textwrap.fill(text, MAX_WIDTH, break_long_words=False, break_on_hyphens=False)


def parse(name):
    return ast.parse((PACKAGE / name).read_text(encoding="utf-8"))


def defined(tree):
    """Each def, class and assignment at `tree`'s top level, by the name it binds."""
    return {
        getattr(node, "name", None) or ast.unparse(node.targets[0]): node
        for node in tree.body
        if isinstance(node, (ast.ClassDef, ast.Assign, *FUNCTIONS))
    }


def declaration(node, indent=0):
    """`node` as a stub declares it, to be shown `indent` columns in: a function's decorators and
    `def` line, wrapped after the parenthesis where it would pass the page's width; a class's
    decorators, `class` line, fields and constructor; or an assignment."""
    if isinstance(node, (ast.Assign, ast.AnnAssign)):
        return ast.unparse(node)
    lines = [f"@{ast.unparse(d)}" for d in node.decorator_list]
    if isinstance(node, FUNCTIONS):
        kind = "async def" if isinstance(node, ast.AsyncFunctionDef) else "def"
        returns = f" -> {ast.unparse(node.returns)}" if node.returns else ""
        opening = f"{kind} {node.name}("
        signature = f"{opening}{ast.unparse(node.args)}){returns}: ..."
        if indent + len(signature) > MAX_WIDTH:
            # The close stays with the last parameter: a no-break space, which `textwrap` does not
            # break at, holds `: ...` to it until the wrap is done.
            signature = textwrap.fill(
                signature.removesuffix(" ...") + "\N{NO-BREAK SPACE}...",
                MAX_WIDTH - indent,
                subsequent_indent=" " * len(opening),
                break_long_words=False,
                break_on_hyphens=False,
            ).replace("\N{NO-BREAK SPACE}", " ")
        return "\n".join(lines + [signature])
    body = [
        textwrap.indent(declaration(m, indent + 4), "    ")
        for m in node.body
        if (isinstance(m, ast.AnnAssign) and not ast.unparse(m.target).startswith("_"))
        or getattr(m, "name", "") == "__init__" and node.name not in HIDDEN_CONSTRUCTORS
    ]
    bases = f"({', '.join(map(ast.unparse, node.bases))})" if node.bases else ""
    return "\n".join(lines + [f"class {node.name}{bases}:" + ("" if body else " ...")] + body)


def entry(title, node, level=3):
    """The blocks documenting `node` as `title`: its heading, declaration and docstring, then each
    public method's and property's, a heading level down."""
    blocks = [f"{'#' * level} `{title}`", f"```python\n{declaration(node)}\n```"]
    if isinstance(node, ast.Assign):  # a constant, which has no docstring
        return blocks
    blocks.append(ast.get_docstring(node) or fail(f"{title} has no docstring"))
    for member in node.body if isinstance(node, ast.ClassDef) else []:
        if isinstance(member, FUNCTIONS) and not member.name.startswith("_"):
            blocks += entry(f"{title}.{member.name}", member, level + 1)
    return blocks


def render():
    """The page, failing on a name it would leave out or show wrongly, or on a line too long."""
    blocks = ["# Python API Reference", fill(LEAD)]
    for title, intro, file, names in SECTIONS:
        tree = parse(file)
        blocks += [f"## {title}", fill(intro)]
        if file in ("__init__.py", "schema.py", "code.py"):
            blocks.append(ast.get_docstring(tree) or fail(f"{file} has no docstring"))
        defs = defined(tree)
        for name in names:
            bare = name.rpartition(".")[2]
            blocks += entry(name, defs.get(bare) or fail(f"{file} defines no {bare}"))
    blocks += ["## Kernel-only names", fill(KERNEL_INTRO)]
    blocks.append("\n".join(f"- `outrig.{name}` -- {what}" for name, what in KERNEL_ONLY.items()))
    page = "\n\n".join(blocks) + "\n"

    init = defined(parse("__init__.py"))
    exported = {
        const.value
        for name in ("__all__", "_HOST_ONLY", "_KERNEL_ONLY")
        for const in ast.walk(init.get(name) or fail(f"outrig/__init__.py assigns no {name}"))
        if isinstance(const, ast.Constant) and isinstance(const.value, str)
    }
    shown = {n.split(".")[1] for *_, names in SECTIONS for n in names if n.startswith("outrig.")}
    shown |= set(KERNEL_ONLY)
    if exported != shown:
        fail(
            "the page and what outrig/__init__.py exports disagree"
            + "".join(f"\n  not on the page: outrig.{n}" for n in sorted(exported - shown))
            + "".join(f"\n  no longer exported: outrig.{n}" for n in sorted(shown - exported))
        )

    long = [
        f"\n  line {number}, {len(line)} characters: {line}"
        for number, line in enumerate(page.splitlines(), 1)
        if len(line) > MAX_WIDTH
    ]
    if long:
        fail(f"{PAGE} would have lines longer than {MAX_WIDTH} characters" + "".join(long))
    return page


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--write", action="store_true", help="write the page instead of diffing it")
    args = parser.parse_args()

    page = render()
    path = REPO_ROOT / PAGE
    if args.write:
        path.write_text(page, encoding="utf-8")
        print(f"{PAGE}: written")
        return 0

    committed = path.read_text(encoding="utf-8") if path.exists() else ""
    diff = list(
        difflib.unified_diff(
            committed.splitlines(),
            page.splitlines(),
            f"{PAGE} (committed)",
            f"{PAGE} (generated)",
            lineterm="",
        )
    )
    if not diff:
        print(f"{PAGE}: OK")
        return 0
    more = f"\n... {len(diff) - DIFF_MAX} more diff lines" if len(diff) > DIFF_MAX else ""
    fail(
        f"{PAGE} is not what the docstrings render. Regenerate it with\n"
        "    python3 scripts/python-api-reference.py --write\n" + "\n".join(diff[:DIFF_MAX]) + more
    )


if __name__ == "__main__":
    sys.exit(main())
