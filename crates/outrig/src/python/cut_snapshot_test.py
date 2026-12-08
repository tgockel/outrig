"""Offline protocol tests for cut snapshots; run with python3 cut_snapshot_test.py."""
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import unittest


class Interpreter:
    def __init__(self):
        package = Path(__file__).resolve().parent
        self.home = tempfile.TemporaryDirectory(prefix="outrig-cut-")
        self.diagnostics = tempfile.TemporaryFile()
        self.process = subprocess.Popen(
            [sys.executable, "-I", str(package / "outrig" / "_interpreter.py"), str(package)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.diagnostics,
            env={**os.environ, "HOME": self.home.name},
        )
        self.replies = queue.Queue()
        def read():
            for line in self.process.stdout:
                self.replies.put(json.loads(line))
        self.reader = threading.Thread(target=read, daemon=True)
        self.reader.start()
        self.number = 100
        assert self.receive()["t"] == "ready"

    def close(self):
        self.process.kill()
        self.process.wait(timeout=10)
        self.reader.join(timeout=10)
        self.process.stdin.close()
        self.process.stdout.close()
        self.diagnostics.close()
        self.home.cleanup()

    def receive(self):
        try:
            return self.replies.get(timeout=10)
        except queue.Empty:
            self.diagnostics.seek(0)
            raise AssertionError(self.diagnostics.read().decode()) from None

    def send(self, **message):
        self.process.stdin.write((json.dumps(message) + "\n").encode())
        self.process.stdin.flush()

    def request(self, kind, **fields):
        self.number += 1
        self.send(t=kind, id=self.number, **fields)
        return self.receive()

    def open(self):
        self.send(t="open", agent="primary", main=True)
        assert self.receive()["t"] == "ready"

    def execute(self, source):
        result = self.request("exec", agent="primary", src=source)
        assert result["t"] == "result" and result["status"] == "ok", result
        return result["output"]

    def snapshot(self):
        reply = self.request("continuation.snapshot")
        assert reply["t"] == "cutsnapshot", reply
        return reply


# Work is fabricated only to avoid a model/backend in these protocol tests. The registry,
# handle, endpoint, snapshot, restoration, and observation machinery are the real interpreter's.
WORK_FIXTURE = """
import gc, outrig
G = type(runtime.continuation)._restore.__globals__
def accepted(value):
    child = G['_Child']('child', 'child', 'work', G['_primary'], {}, 16)
    work = G['_Work'](child, G['_primary'], 'submission', None, None,
                      G['_schema'].declare(str), 3)
    work.state, work.value = 'accepted', value
    work._cut_result = work._cache_result(value)
    work._record_result()
    work.future.set_result(value)
    return G['_agents'].Handle(work)
held = accepted('answer')
"""


class CutSnapshotTests(unittest.TestCase):
    def setUp(self):
        self.interpreter = Interpreter()
        self.addCleanup(self.interpreter.close)

    def test_user_messages_restored_before_or_after_primary_open(self):
        original = self.interpreter
        original.open()
        for number, body in [(41, "first"), (42, "second")]:
            original.send(t="msg", agent="primary", id=number, channel="user", body=body)
            self.assertEqual(original.receive()["t"], "msg")
        snapshot = original.snapshot()["snapshot"]
        self.assertEqual([item["id"] for item in snapshot["user_messages"]], [41, 42])
        self.assertEqual([item["body"] for item in snapshot["user_messages"]], ["first", "second"])
        snapshot["user_messages"][0]["skill"] = "test-skill"
        for open_first in [False, True]:
            with self.subTest(open_first=open_first):
                resumed = Interpreter()
                self.addCleanup(resumed.close)
                if open_first:
                    resumed.open()
                result = resumed.request("continuation.restore", agent="primary", data={},
                    manifest={"saved": {"obligations": snapshot}})
                self.assertEqual(result["t"], "restored")
                if not open_first:
                    resumed.open()
                pending = resumed.request("pending", agent="primary")["channels"]["user"]
                self.assertEqual(pending, {"pending": 2, "delivered": 2})
                self.assertEqual(resumed.snapshot()["snapshot"], snapshot)
                output = resumed.execute("""
a = await runtime.channels['user'].receive()
b = await runtime.channels['user'].receive()
print(a.id, a.body, a.skill, b.id, b.body, runtime.channels['user'].pending())
""")
                self.assertEqual(output, "41 first test-skill 42 second 0\n")

    def test_accepted_results_readiness_observation_and_discard(self):
        p = self.interpreter
        p.open()
        p.execute(WORK_FIXTURE + "print(held.done(), held.status.state)\n")
        results = p.snapshot()["snapshot"]["accepted_results"]
        self.assertEqual(len(results), 1)
        self.assertEqual(results[0]["agent"], "primary")
        self.assertEqual(results[0]["value"], "answer")
        p.execute("held.result()")
        self.assertEqual(p.snapshot()["snapshot"]["accepted_results"], [])
        p.execute("held = accepted('next'); del held; gc.collect()")
        self.assertEqual([item["value"] for item in p.snapshot()["snapshot"]["accepted_results"]],
                         ["next"])

    def test_discarded_handles_keep_serialized_answers_not_live_work(self):
        p = self.interpreter
        p.open()
        p.execute(WORK_FIXTURE)
        expected = p.snapshot()["snapshot"]["accepted_results"]
        self.assertEqual(len(expected), 1)
        p.execute("""
import weakref
reference = weakref.ref(held._work)
del held
gc.collect()
assert reference() is None
assert all(type(encoded) is bytes and error is None
           for encoded, error in G['_primary']._accepted_results.values())
""")
        self.assertEqual(p.snapshot()["snapshot"]["accepted_results"], expected)

    def test_serialized_ledger_does_not_keep_live_dataclass_values(self):
        p = self.interpreter
        p.open()
        p.execute("""
from dataclasses import dataclass
import weakref, gc
G = type(runtime.continuation)._restore.__globals__
@dataclass
class Reply:
    text: str
child = G['_Child']('child', 'child', 'work', G['_primary'], {}, 16)
work = G['_Work'](child, G['_primary'], 'submission', None, None,
                  G['_schema'].declare(Reply), 3)
value = Reply('retained JSON only')
work.state, work.value = 'accepted', value
work._cut_result = work._cache_result(value)
work._record_result()
work.future.set_result(value)
held = G['_agents'].Handle(work)
work_ref, value_ref = weakref.ref(work), weakref.ref(value)
del held, work, value, child
gc.collect()
assert work_ref() is None and value_ref() is None
""")
        self.assertEqual([item["value"] for item in p.snapshot()["snapshot"]["accepted_results"]],
                         [{"text": "retained JSON only"}])

    def test_ledger_allocation_failure_does_not_publish_acceptance(self):
        p = self.interpreter
        p.open()
        p.execute(WORK_FIXTURE + """
class Full(dict):
    def __setitem__(self, key, value):
        raise MemoryError('injected ledger allocation failure')
child = G['_Child']('child', 'child', 'work', G['_primary'], {}, 16)
work = G['_Work'](child, G['_primary'], 'submission', None, None,
                  G['_schema'].declare(str), 3)
ledger = G['_primary']._accepted_results
G['_primary']._accepted_results = Full()
try:
    try:
        work.end(None, value='cannot publish')
    except MemoryError:
        pass
    else:
        raise AssertionError('acceptance ignored missing recovery storage')
    assert work.state == 'queued'
    assert work.value is None and not work.future.done()
finally:
    G['_primary']._accepted_results = ledger
""")
        self.assertEqual([item["value"] for item in p.snapshot()["snapshot"]["accepted_results"]],
                         ["answer"])

    def test_aggregate_ledger_overflow_refuses_without_eviction(self):
        p = self.interpreter
        p.open()
        p.execute(WORK_FIXTURE + """
held.result()
first = accepted('a' * (600 << 10))
second = accepted('b' * (600 << 10))
""")
        self.assertIn("error", p.snapshot())
        p.execute("first.result()")
        snapshot = p.snapshot()
        self.assertNotIn("error", snapshot)
        self.assertEqual([item["value"] for item in snapshot["snapshot"]["accepted_results"]],
                         ["b" * (600 << 10)])
        p.execute("del second; gc.collect()")
        self.assertEqual(p.snapshot()["snapshot"], snapshot["snapshot"])

    def test_await_observes_result(self):
        p = self.interpreter
        p.open()
        p.execute(WORK_FIXTURE)
        p.execute("answer = await held")
        self.assertEqual(p.snapshot()["snapshot"]["accepted_results"], [])

    def test_future_result_observes_but_wait_does_not(self):
        p = self.interpreter
        p.open()
        p.execute(WORK_FIXTURE)
        p.execute("done, pending = await asyncio.wait([held.future])")
        self.assertEqual(len(p.snapshot()["snapshot"]["accepted_results"]), 1)
        p.execute("held.future.result()")
        self.assertEqual(p.snapshot()["snapshot"]["accepted_results"], [])

    def test_typed_call_observation_uses_call_not_internal_submission(self):
        p = self.interpreter
        p.open()
        p.send(t="exec", agent="primary", id=59, src="""
from types import SimpleNamespace
G = type(runtime.continuation)._restore.__globals__
child = G['_Child']('child', 'child', 'work', G['_primary'], {}, 16)
declaration = SimpleNamespace(schema=G['_schema'].declare(str), name='typed',
                              result_type='str', validate=None)
call = G['_Call'](declaration, {}, G['_primary'])
work = G['_submit'](child, G['_primary'], {}, str, 3, call)
call.work = work
work.state, work.value = 'accepted', 'typed answer'
work._cut_result = work._cache_result(work.value)
call.end(None, value=work.value)
call.future.set_result(call.value)
held = G['_agents'].Handle(call)
""")
        self.assertEqual(p.receive()["t"], "agent.request")
        self.assertEqual(p.receive()["status"], "ok")
        self.assertEqual(len(p.snapshot()["snapshot"]["accepted_results"]), 1)
        p.execute("held.result()")
        self.assertEqual(p.snapshot()["snapshot"]["accepted_results"], [])

    def test_cancelled_wait_does_not_observe_later_acceptance(self):
        p = self.interpreter
        p.open()
        p.execute(WORK_FIXTURE + """
work = held._work
work.state = 'waiting'
work.future = G['_primary'].loop.create_future()
try:
    held.result()
except asyncio.InvalidStateError:
    pass
async def waiting():
    return await held
waiter = asyncio.create_task(waiting())
await asyncio.sleep(0)
waiter.cancel()
try:
    await waiter
except asyncio.CancelledError:
    pass
work.state = 'accepted'
work.future.set_result(work.value)
""")
        self.assertEqual(len(p.snapshot()["snapshot"]["accepted_results"]), 1)

    def test_cancel_after_completion_before_wakeup_keeps_uncollected_result(self):
        for expression in ("held", "held.future"):
            with self.subTest(expression=expression):
                p = Interpreter()
                self.addCleanup(p.close)
                p.open()
                p.execute(WORK_FIXTURE + f"""
work = held._work
work.state = 'waiting'
work.future = G['_primary'].loop.create_future()
received = []
async def waiting():
    received.append(await {expression})
waiter = asyncio.create_task(waiting())
await asyncio.sleep(0)
# Transfer was registered by the suspended await. Cancel after that callback
# completes the view but before the task's wakeup gets to deliver the value.
work.future.add_done_callback(lambda _: waiter.cancel())
work.state = 'accepted'
work.future.set_result(work.value)
try:
    await waiter
except asyncio.CancelledError:
    pass
else:
    raise AssertionError('the scheduled cancellation must win')
assert not received and not work.collected
""")
                self.assertEqual([r["value"] for r in p.snapshot()["snapshot"]["accepted_results"]],
                                 ["answer"])
                p.execute("assert held.future.result() == 'answer'")
                self.assertEqual(p.snapshot()["snapshot"]["accepted_results"], [])

    def test_observing_future_cancellation_preserves_failure_and_observes_real_reads(self):
        p = self.interpreter
        p.open()
        p.execute("""
G = type(runtime.continuation)._restore.__globals__
for failed in (False, True):
    for cancelled in (False, True):
        reads = []
        source = asyncio.get_running_loop().create_future()
        view = G['_agents']._view(source, lambda: reads.append('observed'))
        async def waiting():
            return await view
        waiter = asyncio.create_task(waiting())
        await asyncio.sleep(0)
        if cancelled:
            source.add_done_callback(lambda _: waiter.cancel())
        if failed:
            source.set_exception(ValueError('terminal failure'))
        else:
            source.set_result('answer')
        try:
            value = await waiter
        except asyncio.CancelledError:
            assert cancelled
        except ValueError:
            assert failed and not cancelled
        else:
            assert value == 'answer' and not failed and not cancelled
        assert reads == ([] if cancelled else ['observed']), reads
        before = list(reads)
        assert view.exception() is source.exception()
        assert reads == before
        try:
            value = view.result()
        except ValueError:
            assert failed
        else:
            assert value == 'answer' and not failed
        assert reads == before + ['observed']
""")

    def test_oversize_and_invalid_results_refuse_instead_of_truncate(self):
        p = self.interpreter
        p.open()
        p.execute(WORK_FIXTURE)
        for value in ["'x' * (1 << 20)", "object()", "'\\ud800'"]:
            with self.subTest(value=value):
                p.execute("held = accepted(" + value + ")")
                reply = p.snapshot()
                self.assertIn("error", reply)
                self.assertEqual(reply["snapshot"], {"user_messages": [], "accepted_results": []})

    def outbound_fixture(self, contract="str", setup=""):
        p = self.interpreter
        p.open()
        return int(p.execute(f"""
import outrig
G = type(runtime.continuation)._restore.__globals__
{setup}
endpoint = G['_Outbound']('asks', {contract}, str, 16, 'wake', None)
endpoint._kernel = G['_primary']
endpoint._claimant = 'primary'
work = G['_Sent'](endpoint, G['_primary'])
endpoint._open[work.id] = work
G['_works'][work.id] = work
held = G['_agents'].Handle(work)
print(work.id)
"""))

    def test_outbound_suspension_ack_follows_terminal_and_raises(self):
        p = self.interpreter
        request = self.outbound_fixture()
        p.send(t="channel.suspend", agent="primary", id=55, request=request, outcome="suspended")
        end, ack = p.receive(), p.receive()
        self.assertEqual((end["t"], end["outcome"]), ("channel.ended", "suspended"))
        self.assertEqual((ack["t"], ack["id"]), ("restored", 55))
        self.assertNotIn("error", ack)
        self.assertEqual(p.execute("""
try:
    await held
except outrig.SessionSuspended as error:
    print(isinstance(error, outrig.AgentError), held.status.reason)
"""), "True suspended\n")

    def test_backend_accepted_reply_decodes_on_holder_loop_before_ack(self):
        p = self.interpreter
        request = self.outbound_fixture("Reply", """
from dataclasses import dataclass
import threading
@dataclass
class Reply:
    text: str
    def __post_init__(self):
        assert threading.current_thread().name != 'reader'
""")
        p.send(t="channel.suspend", agent="primary", id=56, request=request,
               outcome="accepted", value={"text": "recorded"})
        end, ack = p.receive(), p.receive()
        self.assertEqual((end["t"], end["outcome"]), ("channel.ended", "accepted"))
        self.assertEqual((ack["t"], ack["id"]), ("restored", 56))
        self.assertNotIn("error", ack)
        self.assertEqual(p.snapshot()["snapshot"]["accepted_results"],
                         [{"id": request, "agent": "primary", "value": {"text": "recorded"}}])

    def test_late_reply_to_suspended_work_raises_session_suspended(self):
        p = self.interpreter
        p.open()
        request = int(p.execute(WORK_FIXTURE + """
work = held._work
work.state, work.value = 'running', None
work.future = G['_primary'].loop.create_future()
work.child.unsettled = 1
G['_works'][work.id] = work
print(work.id)
"""))
        p.send(t="channel.suspend", agent="primary", id=57, request=request, outcome="suspended")
        self.assertEqual(p.receive()["outcome"], "suspended")
        self.assertEqual(p.receive()["t"], "restored")
        p.send(t="exec", agent="primary", id=58, src="""
try:
    await work.answer('too late')
except outrig.SessionSuspended as error:
    print(isinstance(error, outrig.AgentError))
""")
        self.assertEqual(p.receive()["t"], "agent.refused")
        result = p.receive()
        self.assertEqual(result["status"], "ok")
        self.assertEqual(result["output"], "True\n")

    def test_restored_accepted_results_survive_another_save_until_mapping_read(self):
        p = self.interpreter
        records = [
            {"id": 1000, "agent": "old-root", "value": {"answer": [42]}},
            {"id": 1001, "agent": "old-root", "value": "second"},
            {"id": 2000, "agent": "record-only-child", "value": "omit"},
        ]
        data = {str(item["id"]): item["value"] for item in records}
        data["01000"] = "unrelated designated data"
        manifest = {"root_id": "old-root", "saved": {"obligations": {"accepted_results": records}}}
        self.assertEqual(p.request("continuation.restore", data=data, manifest=manifest)["t"], "restored")
        p.open()
        expected = [{**item, "agent": "primary"} for item in records[:2]]
        self.assertEqual(p.snapshot()["snapshot"]["accepted_results"], expected)
        p.execute("""
r = runtime.continuation.restored
assert '1000' in r
assert len(r) == 4
assert list(r.keys()) == list(iter(r))
assert r['01000'] == 'unrelated designated data'
""")
        self.assertEqual(p.snapshot()["snapshot"]["accepted_results"], expected)
        # A second resume retains the obligation, reattributed to the root of that session.
        second = Interpreter()
        self.addCleanup(second.close)
        second.request("continuation.restore", data=data,
            manifest={"root_id": "primary", "saved": {"obligations": {"accepted_results": expected}}})
        second.send(t="open", agent="replacement_root", main=False)
        self.assertEqual(second.receive()["t"], "ready")
        self.assertEqual(second.snapshot()["snapshot"]["accepted_results"],
                         [{**item, "agent": "replacement_root"} for item in expected])
        for expression in ["r['1000']", "r.get('1000')", "list(r.items())", "list(r.values())"]:
            with self.subTest(expression=expression):
                p.request("continuation.restore", data=data, manifest=manifest)
                p.execute("r = runtime.continuation.restored; ignored = " + expression)
                # Constructed roots replace their runtime wrapper. That must not resurrect reads.
                p.execute("runtime.continuation._restore(initializing=True)")
                remaining = p.snapshot()["snapshot"]["accepted_results"]
                self.assertNotIn(1000, [item["id"] for item in remaining])
                self.assertEqual(len(remaining), 0 if "list(" in expression else 1)
        # New interpreter-generated ids must not collide with any saved request's identity.
        p.execute(WORK_FIXTURE)
        self.assertGreater(int(p.execute("print(held.id)")), 2000)

    def test_snapshot_never_encodes_live_dataclass_on_reader(self):
        p = self.interpreter
        request = self.outbound_fixture("Reply", """
from dataclasses import dataclass
import threading
@dataclass
class Reply:
    text: str
    def __getattribute__(self, name):
        if name == 'text' and threading.current_thread().name == 'reader':
            raise AssertionError('user attribute access ran on reader')
        return object.__getattribute__(self, name)
""")
        p.send(t="channel.suspend", agent="primary", id=60, request=request,
               outcome="accepted", value={"text": "at acceptance"})
        self.assertEqual(p.receive()["outcome"], "accepted")
        self.assertEqual(p.receive()["t"], "restored")
        # Bypass the handle to simulate an alias mutating an accepted object before collection.
        p.execute("work.value.text = 'changed after acceptance'")
        reply = p.snapshot()
        self.assertNotIn("error", reply)
        self.assertEqual(reply["snapshot"]["accepted_results"],
                         [{"id": request, "agent": "primary", "value": {"text": "at acceptance"}}])

    def test_snapshot_answers_while_primary_loop_is_held(self):
        p = self.interpreter
        p.open()
        with tempfile.TemporaryDirectory() as directory:
            entered, release = [Path(directory) / name for name in ("entered", "release")]
            p.send(t="exec", agent="primary", id=7, src=f"""
import pathlib, time
pathlib.Path({str(entered)!r}).touch()
while not pathlib.Path({str(release)!r}).exists():
    time.sleep(0.01)
""")
            import time
            deadline = time.monotonic() + 10
            while not entered.exists():
                if time.monotonic() > deadline:
                    self.fail("primary never reached the gate")
                time.sleep(0.01)
            try:
                self.assertNotIn("error", p.snapshot())
            finally:
                release.touch()
            self.assertEqual(p.receive()["status"], "ok")


if __name__ == "__main__":
    unittest.main()
