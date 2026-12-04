//! Plans through the actual Python/kernel/host/session path, without podman.
use super::agent_tests::round;
use super::children_tests::{child_runs, of_agent, primary_runs, printed, tree};
use super::mock_http::{scripted, system_text};
use serde_json::{Value, json};

#[tokio::test]
async fn plans_writes_are_acknowledged_ordered_and_retained_after_release() {
    let mut tree = tree("OUTRIG_TEST_PLANS", "", vec![
        ("ROLE planner", scripted(child_runs("c1", r#"
            assert runtime.plans.view().revision == 0
            assert runtime.plans.view().lists == ()
            own = await runtime.plans.create("child", id="migration", items=["child only"])
            await own.update(own.items[0].id, status="completed")
            await runtime.complete("child done")
        "#))),
        ("", primary_runs(r#"
            import asyncio, dataclasses, json, outrig
            assert runtime.plans.view().revision == 0
            lst = await runtime.plans.create("migration", id="migration", items=["scan", "scan"])
            scan, patch = lst.items
            assert scan.id != patch.id
            first = runtime.plans.view()
            assert first.revision == 1 and lst.revision == 1
            assert runtime.plans["migration"].items == lst.items
            await lst.update(scan.id, text="inspect", status="completed")
            assert lst.items[0].id == scan.id and first.lists[0].items[0].text == "scan"
            for status in ("blocked", "cancelled", "done"):
                before = runtime.plans.view()
                try:
                    await lst.update(patch.id, status=status)
                    assert False, "invalid status accepted"
                except ValueError as error:
                    assert "reason" in str(error) or "pending, in_progress" in str(error)
                assert runtime.plans.view() == before
            await lst.update(patch.id, status="blocked", reason="needs staging token")
            await lst.update(patch.id, status="in_progress", reason=None)
            report = await lst.add(outrig.Item("report", criteria=["clear findings"],
                expected=[outrig.ExpectedOutput("review findings", "reports/findings.md")]), before=patch.id)
            report = await lst.update(report.id, status="completed",
                reported=[outrig.ReportedOutput("reports/findings.md", expected=0), "unrelated.txt"])
            assert report.reported[0].expected == 0 and report.reported[1].expected is None
            assert report.revision == lst.revision
            await lst.remove(scan.id)
            added = await lst.add("inspect")
            assert added.id != scan.id
            def update_in_thread(text):
                async def write():
                    item = await lst.update(patch.id, text=text)
                    return item.revision
                return asyncio.run(write())
            revisions = await asyncio.gather(asyncio.to_thread(update_in_thread, "first"),
                                               asyncio.to_thread(update_in_thread, "second"))
            assert abs(revisions[0] - revisions[1]) == 1
            assert max(revisions) == lst.revision
            snapshot = await lst.archive()
            assert snapshot.state == "archived" and runtime.plans.view().lists == ()
            assert runtime.plans["migration"].items == snapshot.items
            for operation in (lambda: lst.add("refused"), lambda: lst.archive(),
                              lambda: runtime.plans.create("duplicate", id="migration")):
                before = runtime.plans.view()
                try:
                    await operation()
                    assert False, "archived write accepted"
                except ValueError:
                    pass
                assert runtime.plans.view() == before
            new = await runtime.plans.create("active", items=["next"])
            assert new.id != "migration" and new.revision == 1
            # The host must reject forged writes too, independently of Python's preflight.
            before = runtime.plans.view()
            answer = await runtime._kernel.ask(dict(t="agent.plan", agent=runtime._kernel.agent,
                id=987654, op="update", list=new.id, item_id=new.items[0].id,
                changes={"status":"blocked"}))
            assert "reason" in answer["error"] and runtime.plans.view() == before
            print("RECORD " + json.dumps({"revision": before.revision,
                "lists": sorted([dataclasses.asdict(snapshot), dataclasses.asdict(before.lists[0])],
                                key=lambda x: x["id"])}))
            child = await runtime.spawn("planner", prompt="ROLE planner")
            assert await child.submit({}, result=str) == "child done"
            await runtime.release([child])
            assert runtime.plans.view() == before
        "#)),
    ]).await;
    assert_eq!(round(&mut tree.session, "go").await, "done");
    let children = tree.session.children();
    let (_, _, requests) = tree.end().await;
    let output = printed(&requests, "p1");
    assert!(output.starts_with("RECORD "), "{output}");
    let primary = children.plan_record("primary");
    let child = children.plan_record("c1");
    assert_eq!(child["revision"], 2);
    assert_eq!(child["lists"][0]["items"][0]["text"], "child only");
    assert_eq!(child["lists"][0]["items"][0]["status"], "completed");
    assert_eq!(child["lists"][0]["revision"], 2);
    let record: Value =
        serde_json::from_str(output.strip_prefix("RECORD ").expect(&output).trim()).unwrap();
    assert_eq!(record, primary);
    assert!(primary["revision"].as_u64().unwrap() > 10);
    assert_eq!(primary["lists"].as_array().unwrap().len(), 2);
    assert_eq!(primary["lists"][0]["state"], json!("archived"));
    let child_requests = of_agent(&requests, "ROLE planner");
    assert!(system_text(&child_requests[0].body).contains("`runtime.plans`"));
    assert_eq!(
        children.plan_record("c1"),
        child,
        "session close retains the released record"
    );
}
