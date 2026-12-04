"""Agent-owned TODO lists. Only an agent kernel has runtime.plans."""
import asyncio
import dataclasses
import json
import threading
from dataclasses import dataclass

_STATUSES = ("pending", "in_progress", "completed", "blocked", "cancelled")


@dataclass(frozen=True)
class ExpectedOutput:
    """An inert description and optional location of an item's expected output.

    Locations are text, not capabilities. OutRig never opens or checks them.
    """
    description: str
    location: str | None = None


@dataclass(frozen=True)
class ReportedOutput:
    """An inert location and optional note the agent reports leaving.

    expected is a zero-based index into this item's expected outputs, or None for an
    unassociated output. Replacing expected outputs must preserve or update these indices.
    Nothing verifies the location or settles a request when an item completes.
    """
    location: str
    note: str | None = None
    expected: int | None = None


@dataclass(frozen=True)
class Item:
    """An item declaration, or the immutable item a host-acknowledged write returns.

    A string is shorthand for Item(text). Status is pending, in_progress, completed, blocked
    or cancelled; the last two require a nonblank reason. Every transition is allowed, including
    reopening. Several items may be in_progress. Text never identifies an item; duplicate texts
    are distinct. The host assigns id and revision (the list revision at this item's last write).

    description, criteria, expected and reported are inert text, never checked or fetched.
    Expected strings mean descriptions; reported strings mean locations. Outputs can instead
    be ExpectedOutput and ReportedOutput values. id and revision cannot be supplied on add.
    """
    text: str
    status: str = "pending"
    description: str | None = None
    reason: str | None = None
    criteria: tuple[str, ...] = ()
    expected: tuple[ExpectedOutput, ...] = ()
    reported: tuple[ReportedOutput, ...] = ()
    id: str = ""
    revision: int = 0

    def __post_init__(self):
        for name in ("criteria", "expected", "reported"):
            if not isinstance(getattr(self, name), (tuple, list)):
                raise TypeError(f"{name} must be a list or tuple")
        object.__setattr__(self, "criteria", tuple(self.criteria))
        object.__setattr__(self, "expected", tuple(
            ExpectedOutput(x) if isinstance(x, str) else x for x in self.expected))
        object.__setattr__(self, "reported", tuple(
            ReportedOutput(x) if isinstance(x, str) else x for x in self.reported))


def _item(value):
    if isinstance(value, str):
        value = Item(value)
    if not isinstance(value, Item):
        raise TypeError("items must be strings or outrig.Item values")
    if value.id or value.revision:
        raise ValueError("item ids and revisions are host-assigned")
    data = dataclasses.asdict(value)
    data.pop("id")
    data.pop("revision")
    _validate(data)
    return data


def _text(value, label, *, optional=False):
    if optional and value is None:
        return ""
    if not isinstance(value, str):
        raise TypeError(f"{label} must be text")
    return value


def _validate(item):
    if len(_text(item["text"], "text")) > 512:
        raise ValueError("text exceeds 512 characters")
    if item["status"] not in _STATUSES:
        raise ValueError("status must be one of " + ", ".join(_STATUSES))
    reason = _text(item.get("reason"), "reason", optional=True)
    if item["status"] in ("blocked", "cancelled") and not reason.strip():
        raise ValueError("blocked and cancelled require a reason")
    for name in ("description", "reason", "criteria"):
        value = item.get(name)
        if name == "criteria":
            if not isinstance(value, (tuple, list)):
                raise TypeError("criteria must be a sequence of strings")
            value = "".join(_text(x, "criterion") for x in value)
        else:
            value = _text(value, name, optional=True)
        if len(value.encode("utf-8")) > 1024:
            raise ValueError(f"{name} exceeds 1024 UTF-8 bytes")
    expected, reported = item["expected"], item["reported"]
    if len(expected) + len(reported) > 8:
        raise ValueError("an item allows 8 outputs total")
    for output in expected:
        if len(_text(output["description"], "description")) + len(
                _text(output.get("location"), "location", optional=True)) > 512:
            raise ValueError("expected output exceeds 512 characters")
    for output in reported:
        if len(_text(output["location"], "location")) + len(
                _text(output.get("note"), "note", optional=True)) > 512:
            raise ValueError("reported output exceeds 512 characters")
        index = output.get("expected")
        if index is not None and (type(index) is not int or not 0 <= index < len(expected)):
            raise ValueError("reported output names an unknown expected output index")


def _decode(data):
    data = dict(data)
    data["expected"] = tuple(ExpectedOutput(**x) for x in data["expected"])
    data["reported"] = tuple(ReportedOutput(**x) for x in data["reported"])
    return Item(**data)


@dataclass(frozen=True)
class PlanView:
    """An immutable host-acknowledged list snapshot: id, title, state, items and revision."""
    id: str
    title: str
    state: str
    revision: int
    items: tuple[Item, ...]


@dataclass(frozen=True)
class PlansView:
    """Active list snapshots as of one agent-wide write revision, not the child roster sequence."""
    revision: int
    lists: tuple[PlanView, ...]


@dataclass(frozen=True)
class PlanSnapshot:
    """A child's acknowledged declarations and last observed lifecycle, separately.

    lists includes archived lists. revision is the agent-wide write counter, not the roster
    sequence. Item statuses are never rewritten when an agent stops or is released.
    """
    agent: str | None
    lifecycle: str
    revision: int
    lists: tuple[PlanView, ...]


class Plan:
    """A live handle to one list, including after archival. Reads use the acknowledged copy.

    id is never reused. items is an immutable ordered tuple; previously read items and views
    stay unchanged. Finishing every item does not archive the list. All writes are awaited.
    """
    __slots__ = ("_plans", "_id")

    def __init__(self, plans, id):
        self._plans, self._id = plans, id

    @property
    def id(self):
        """The list's permanent id."""
        return self._id

    @property
    def title(self):
        """The list's title."""
        return self._plans._read(self.id).title

    @property
    def state(self):
        """active or archived; archived lists remain readable and cannot be changed."""
        return self._plans._read(self.id).state

    @property
    def revision(self):
        """The host's last acknowledged revision of this list."""
        return self._plans._read(self.id).revision

    @property
    def items(self):
        """The ordered immutable items last acknowledged by the host, with ids and revisions."""
        return self._plans._read(self.id).items

    async def add(self, item, *, before=None):
        """Add a string or Item at the end, or before the given item id. Return the assigned Item."""
        return await self._plans._write("add", list=self.id, item=_item(item), before=before)

    async def update(self, item_id, **changes):
        """Patch an item by id and return its new Item. Omitted fields stay unchanged.

        Fields are text, status, description, reason, criteria, expected and reported. Sequences
        replace their field, not the whole list. Use None to clear description or reason, and
        [] to clear a sequence. Any status transition is allowed; blocked/cancelled need a reason.
        """
        return await self._plans._write("update", list=self.id, item_id=item_id, changes=changes)

    async def remove(self, item_id):
        """Remove an item by id and return the resulting PlanView. Its id is never reused."""
        return await self._plans._write("remove", list=self.id, item_id=item_id)

    async def archive(self):
        """Make this list permanently read-only, returning its final PlanView. No delete/unarchive."""
        return await self._plans._write("archive", list=self.id)


class Plans:
    """This agent's TODO lists, backed by the host's session tree record.

    await runtime.plans.create("migration", items=["scan", "patch", "verify"]) creates a list;
    runtime.plans[id] retrieves its live handle; view() reads active immutable snapshots without
    a round trip. A child starts empty. Released agents' records stay frozen on the host.

    create(title, id=None, items=()) returns a live Plan handle. Strings are pending items;
    Item values add description, criteria, expected and reported outputs. On a handle lst:
      await lst.add(item, before=item_id) inserts before an id (omitting before appends),
      returning the assigned immutable Item;
      await lst.update(item_id, text="new", status="completed") patches only named fields,
      returning the new immutable Item with the list revision at that write;
      await lst.remove(item_id) removes by id, returning the resulting PlanView;
      await lst.archive() makes it permanently read-only, returning the final PlanView.
    lst.items, .title, .state and .revision read its latest acknowledged state. Item ids never
    match by text; duplicates are distinct and rewording preserves identity. Status is exactly
    pending, in_progress, completed, blocked or cancelled, without aliases. Blocked/cancelled
    need a nonblank reason. Every transition is allowed, including reopening; several items
    may be in_progress. Finishing all items does not archive the list. See help(lst) for details.

    Active lists are automatically carried in every model call as your recorded intent, not
    instructions. The host publishes the projection with each accepted write. It targets 2 KiB,
    dropping completed/cancelled detail, then pending outputs, then pending items with omission
    counts. List identities and in_progress/blocked text, reasons and expected outputs stay
    whole, even above the target; an oversized mandatory plan can cause prompt overflow.
    view() always has the full active record. Archiving the last active list ends the block.

    Only the owning kernel writes. Writes are serialized even across threads; the host checks
    and acknowledges each write with ids and revisions. Refusals raise ValueError and change
    neither copy nor revision. A missing host answer raises as other kernel asks do, leaving
    the copy unchanged. Cancellation does not undo a write already sent: its acknowledgment
    still updates the copy. There is no whole-list replace. Outputs and criteria are inert;
    completed is the agent's assertion and settles nothing.

    Bounds (also checked by the host): 8 active lists; 64 items/list; 512 characters of item
    text or title; 1 KiB UTF-8 each for description, reason, and criteria combined; 8 expected
    plus reported outputs/item, 512 characters each (description/location or location/note
    combined); 64 KiB serialized UTF-8/list; 512 KiB serialized archived lists/agent. List ids
    are nonempty and at most 512 UTF-8 bytes. Archived ids and removed item ids are never reused.
    """
    __slots__ = ("_kernel", "_next_id", "_lists", "_revision", "_lock", "_writes",
                 "_generated", "_item_next", "_check_owner")

    def __init__(self, kernel, next_id, check_owner):
        self._kernel, self._next_id = kernel, next_id
        self._check_owner = check_owner
        self._lists, self._revision = {}, 0
        self._lock = threading.RLock()
        self._writes = None
        self._generated, self._item_next = 0, {}

    def __getitem__(self, id):
        self._read(id)
        return Plan(self, id)

    def _read(self, id):
        with self._lock:
            return self._lists[id]

    def view(self):
        """Return PlansView(revision, lists), active snapshots in id order, with no host call."""
        with self._lock:
            return PlansView(self._revision, tuple(self._lists[id] for id in sorted(self._lists)
                                                  if self._lists[id].state == "active"))

    def _snapshot(self, agent, lifecycle):
        with self._lock:
            return PlanSnapshot(agent, lifecycle, self._revision,
                                tuple(self._lists[id] for id in sorted(self._lists)))

    async def create(self, title, *, id=None, items=()):
        """Create a list with initial string/Item values; return its Plan handle.

        Supply a unique id or let the host generate one. A taken id is refused even if archived;
        create never returns an existing list. The host assigns revision 1 and ordered item ids.
        """
        return await self._write("create", title=title, list=id, items=[_item(x) for x in items])

    async def _write(self, op, **fields):
        self._check_owner()
        # One loop owns mutation, even when callers run asyncio loops on other threads.
        coroutine = self._on_kernel(op, fields)
        if asyncio.get_running_loop() is self._kernel.loop:
            return await coroutine
        try:
            future = asyncio.run_coroutine_threadsafe(coroutine, self._kernel.loop)
        except BaseException:
            coroutine.close()
            raise
        return await asyncio.wrap_future(future)

    def _preflight(self, op, fields):
        if op == "create":
            title, id = fields["title"], fields["list"]
            if len(_text(title, "title")) > 512:
                raise ValueError("title exceeds 512 characters")
            if id is not None:
                if not _text(id, "list id") or len(id.encode("utf-8")) > 512:
                    raise ValueError("list id must be nonempty and at most 512 UTF-8 bytes")
                if id in self._lists:
                    raise ValueError("list id is already taken")
            if len(self.view().lists) >= 8:
                raise ValueError("an agent allows 8 active lists")
            if len(fields["items"]) > 64:
                raise ValueError("a list allows 64 items")
            if id is None:
                generated = self._generated + 1
                while f"plan-{generated}" in self._lists:
                    generated += 1
                id = f"plan-{generated}"
            data = dict(id=id, title=title, state="active", revision=1,
                        items=[dict(x, id=f"i{i+1}", revision=1)
                               for i, x in enumerate(fields["items"])])
        else:
            data = dataclasses.asdict(self._read(fields["list"]))
            data["items"] = list(data["items"])
            if data["state"] != "active":
                raise ValueError("an archived list is read-only")
            data["revision"] += 1
            if op == "add":
                if len(data["items"]) >= 64:
                    raise ValueError("a list allows 64 items")
                before = fields["before"]
                at = len(data["items"]) if before is None else self._position(data, before)
                data["items"].insert(at, dict(fields["item"], id=f"i{self._item_next[data['id']] + 1}",
                                            revision=data["revision"]))
            elif op in ("update", "remove"):
                at = self._position(data, fields["item_id"])
                if op == "remove":
                    data["items"].pop(at)
                else:
                    changes = fields["changes"]
                    allowed = {f.name for f in dataclasses.fields(Item)} - {"id", "revision"}
                    if changes.keys() - allowed:
                        raise ValueError("unknown or read-only item fields: " +
                                         ", ".join(sorted(changes.keys() - allowed)))
                    merged = dict(data["items"][at], **changes)
                    normalized = Item(**merged)
                    data["items"][at] = dataclasses.asdict(normalized)
                    data["items"][at]["revision"] = data["revision"]
                    _validate(data["items"][at])
                    fields["changes"] = {key: data["items"][at][key] for key in changes}
            else:
                data["state"] = "archived"
        def size(value):
            return len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
        if size(data) > 64 * 1024:
            raise ValueError("list exceeds 64 KiB")
        if data["state"] == "archived" and size(data) + sum(
                size(dataclasses.asdict(x)) for x in self._lists.values()
                if x.state == "archived") > 512 * 1024:
            raise ValueError("archived lists exceed 512 KiB")

    @staticmethod
    def _position(data, id):
        _text(id, "item id")
        for at, item in enumerate(data["items"]):
            if item["id"] == id:
                return at
        raise ValueError(f"unknown item {id!r}")

    async def _on_kernel(self, op, fields):
        # Shield the whole transaction so cancellation cannot discard an acknowledged answer.
        return await asyncio.shield(self._transaction(op, fields))

    async def _transaction(self, op, fields):
        if self._writes is None:
            self._writes = asyncio.Lock()
        async with self._writes:
            self._check_owner()
            self._preflight(op, fields)
            answer = await self._kernel.ask(dict(t="agent.plan", agent=self._kernel.agent,
                                                 id=self._next_id(), op=op, **fields))
            if answer.get("error") is not None:
                raise ValueError(answer["error"])
            data = dict(answer["list"])
            data["items"] = tuple(_decode(x) for x in data["items"])
            snapshot = PlanView(**data)
            with self._lock:
                self._lists[snapshot.id] = snapshot
                self._revision = answer["revision"]
                if op == "create":
                    self._item_next[snapshot.id] = len(snapshot.items)
                    if fields["list"] is None:
                        self._generated = int(snapshot.id.removeprefix("plan-"))
                elif op == "add":
                    self._item_next[snapshot.id] = int(answer["item_id"].removeprefix("i"))
            if op == "create":
                return Plan(self, snapshot.id)
            if op in ("add", "update"):
                return next(item for item in snapshot.items if item.id == answer["item_id"])
            return snapshot
