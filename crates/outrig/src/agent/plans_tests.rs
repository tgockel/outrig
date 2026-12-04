//! Plans through the actual Python/kernel/host/session path, without podman.
use super::agent_tests::round;
use super::children_tests::{Watch, child_runs, of_agent, primary_runs, printed, tree_watched};
use super::mock_http::{scripted, system_text};
use crate::harness::event::{Payload, Received};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[tokio::test]
async fn plans_writes_are_acknowledged_ordered_and_retained_after_release() {
    let mut stream = crate::events::StreamBuilder::default();
    let mut stalled = stream.subscribe(1);
    let mut complete = stream.subscribe(4096);
    let mut tree = tree_watched("OUTRIG_TEST_PLANS", "", super::mock_http::routed(vec![
        ("ROLE planner", scripted(vec![
            super::mock_http::submit("c1", &crate::python::testing::py(r#"
                assert runtime.plans.view().revision == 0
                assert runtime.plans.view().lists == ()
                own = await runtime.plans.create("child", id="migration", items=["child only"])
                await own.update(own.items[0].id, status="completed")
            "#)),
            super::mock_http::submit("c2", "await runtime.complete('child done')"),
        ])),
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
            snapshot = child.plans
            assert snapshot.agent == child.id and snapshot.revision == 2
            assert snapshot.lists[0].items[0].status == "completed"
            await runtime.release([child])
            assert child.plans.lifecycle == "released"
            assert child.plans.revision == snapshot.revision
            assert child.plans.lists == snapshot.lists
            assert snapshot.lifecycle != "released"
            assert runtime.plans.view() == before
        "#)),
    ], None).await, Watch::Unwatched, |builder| builder.events(stream.build())).await;
    let reader = tree.session.reader();
    assert_eq!(round(&mut tree.session, "go").await, "done");
    assert_eq!(reader.plans(), tree.session.plans());
    assert_eq!(reader.roster(), tree.session.roster());
    assert_eq!(
        reader
            .plans()
            .iter()
            .find(|p| p.agent == "c1")
            .unwrap()
            .name
            .as_deref(),
        Some("planner")
    );
    let children = tree.session.children();
    assert!(matches!(stalled.recv().await, Some(Received::Missed(_))));
    assert!(tree.session.plan("unknown").is_none());
    let snapshots = tree.session.plans();
    assert_eq!(snapshots.len(), 2);
    for snapshot in &snapshots {
        assert_eq!(tree.session.plan(&snapshot.agent).as_ref(), Some(snapshot));
        assert_eq!(
            serde_json::to_value(&snapshot.lists).unwrap(),
            children.plan_record(&snapshot.agent)["lists"]
        );
        assert_eq!(
            snapshot.revision,
            children.plan_record(&snapshot.agent)["revision"]
        );
    }
    assert_eq!(
        tree.session.plan("c1").unwrap().lifecycle.as_deref(),
        Some("released")
    );
    let (report, _, requests) = tree.end().await;
    let mut events = Vec::new();
    while let Some(received) = complete.recv().await {
        match received {
            Received::Event(event) => events.push(event),
            Received::Missed(n) => panic!("complete subscriber lost {n} events"),
        }
    }
    // An observer that lost nothing and one rebuilding after Missed hold identical lists.
    let mut recovered = BTreeMap::new();
    let mut counters = BTreeMap::new();
    let mut revisions = BTreeMap::new();
    for event in &events {
        if let Payload::PlanChanged {
            list_id,
            revision,
            plan_revision,
            list,
        } = &event.payload
        {
            let agent = event
                .subject
                .as_ref()
                .unwrap()
                .as_str()
                .strip_prefix("agent/")
                .unwrap()
                .to_string();
            let counter = counters.entry(agent.clone()).or_insert(0);
            assert_eq!(*plan_revision, *counter + 1);
            *counter = *plan_revision;
            let key = (agent, list_id.clone());
            let previous = revisions.entry(key.clone()).or_insert(0);
            assert_eq!(*revision, *previous + 1);
            *previous = *revision;
            assert_eq!(*revision, list.revision);
            recovered.insert(key, serde_json::to_value(list).unwrap());
        }
    }
    let mut rebuilt = BTreeMap::new();
    for snapshot in &snapshots {
        assert_eq!(
            counters[&snapshot.agent], snapshot.revision,
            "one event per accepted write"
        );
        for list in &snapshot.lists {
            rebuilt.insert(
                (snapshot.agent.clone(), list.id.clone()),
                serde_json::to_value(list).unwrap(),
            );
        }
    }
    assert_eq!(recovered, rebuilt);
    assert_eq!(report.plans.len(), 2);
    let child_summary = report.plans.iter().find(|row| row.agent == "c1").unwrap();
    assert_eq!(child_summary.lists[0].id, "migration");
    assert_eq!(child_summary.lists[0].revision, 2);
    assert_eq!(child_summary.lists[0].counts["completed"], 1);
    assert_eq!(child_summary.lists[0].counts["pending"], 0);
    let output = printed(&requests, "p1");
    assert!(output.starts_with("RECORD "), "{output}");
    let primary = children.plan_record("primary");
    let child = children.plan_record("c1");
    assert_eq!(child["revision"], 2);
    assert_eq!(child["lists"][0]["items"][0]["text"], "child only");
    assert_eq!(child["lists"][0]["items"][0]["status"], "completed");
    assert_eq!(child["lists"][0]["revision"], 2);
    let record: Value = serde_json::from_str(
        output
            .lines()
            .next()
            .unwrap()
            .strip_prefix("RECORD ")
            .expect(&output)
            .trim(),
    )
    .unwrap();
    assert_eq!(record, primary);
    assert!(primary["revision"].as_u64().unwrap() > 10);
    assert_eq!(primary["lists"].as_array().unwrap().len(), 2);
    assert_eq!(primary["lists"][0]["state"], json!("archived"));
    let child_requests = of_agent(&requests, "ROLE planner");
    assert!(system_text(&child_requests[0].body).contains("`runtime.plans`"));
    assert!(!child_requests[0].body.to_string().contains("planner/lists"));
    let child_call = child_requests.last().unwrap().body.to_string();
    assert!(child_call.contains("planner/lists") && child_call.contains("child only"));
    assert!(!child_call.contains("staging token"));

    assert_eq!(
        children.plan_record("c1"),
        child,
        "session close retains the released record"
    );
}

/// A parent needs no child round even when the child's first execution has not ended.
#[tokio::test]
async fn parent_reads_plans_during_execution_on_children_and_instances() {
    use super::children_tests::{Watch, tree_watched};
    use super::mock_http;
    for (watch, instance) in Watch::ALL
        .into_iter()
        .flat_map(|watch| [(watch, false), (watch, true)])
    {
        let routes = vec![
            (
                "ROLE live-plans",
                scripted(child_runs(
                    "c1",
                    r#"
                import asyncio
                lst = await runtime.plans.create("working", items=["still open"])
                await lst.archive()
                await runtime.plans.create("active", items=["next"])
                assert runtime.plans.view().revision == 3
                assert len(runtime.plans.view().lists) == 1
                await asyncio.Event().wait()
            "#,
                )),
            ),
            (
                "",
                primary_runs(
                    &r#"
                import asyncio, dataclasses, outrig
                class Planner(outrig.Agent):
                    """ROLE live-plans"""
                    @outrig.agent
                    async def work(self) -> str:
                        """Do work."""
                PLANNER_LAUNCH
                async with asyncio.timeout(10):
                    while planner.plans.revision < 3:
                        await asyncio.sleep(0.01)
                first = planner.plans
                assert first.agent == "c1" and first.lifecycle == "running"
                assert len(first.lists) == 2
                assert first.lists[0].state == "archived"
                try:
                    first.revision = 0
                    assert False, "snapshot must be frozen"
                except dataclasses.FrozenInstanceError:
                    pass
                for _ in range(100):
                    assert planner.plans == first
                PLANNER_RELEASE
                assert planner.plans.revision == 3
                assert planner.plans.lifecycle == "released"
                assert planner.plans.lists == first.lists
                assert first.lists[0].items[0].status == "pending"
            "#.replace("PLANNER_LAUNCH", if instance { "planner = Planner()" } else {
                "planner = await runtime.spawn(\"planner\", prompt=\"ROLE live-plans\")\n                handle = planner.submit({}, result=str)"
            }).replace("PLANNER_RELEASE", if instance { "await planner.release()" } else {
                "await runtime.release([planner])"
            }),
                ),
            ),
        ];
        let mock = mock_http::routed(routes, None).await;
        let mut tree = tree_watched("OUTRIG_TEST_LIVE_PLANS", "", mock, watch, |b| b).await;
        assert!(tree.session.plan("primary").unwrap().lists.is_empty());
        assert_eq!(round(&mut tree.session, "go").await, "done");
        let snapshot = tree.session.plan("c1").unwrap();
        assert_eq!(snapshot.revision, 3);
        assert_eq!(snapshot.lifecycle.as_deref(), Some("released"));
        assert_eq!(snapshot.lists[0].items[0].status, "pending");
        let (report, events, requests) = tree.end().await;
        assert_eq!(report.plans[0].lists[0].counts["pending"], 1);
        assert_eq!(
            of_agent(&requests, "ROLE live-plans").len(),
            1,
            "reads cause no model call or turn"
        );
        if matches!(watch, Watch::Gathered) {
            for kind in ["round.started", "exec.submitted"] {
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| e.kind() == kind
                            && e.subject.as_ref().is_some_and(|s| s.as_str() == "agent/c1"))
                        .count(),
                    1
                );
            }
        }
    }
}

/// A reader must not borrow the Session or wait for the running Python. A lossy
/// subscription can recover without the agent doing another write.
#[tokio::test]
async fn a_reader_recovers_plans_while_the_round_is_still_running() {
    let mut stream = crate::events::StreamBuilder::default();
    let mut stalled = stream.subscribe(1);
    let mut tree = tree_watched(
        "OUTRIG_TEST_PLAN_READER",
        "",
        super::mock_http::routed(
            vec![(
                "",
                primary_runs(
                    r#"
        import asyncio, outrig
        channel = runtime.channels['user']
        await channel.receive()
        lst = await runtime.plans.create("live", items=["first"])
        for i in range(5):
            await lst.update(lst.items[0].id, text="latest", status="in_progress")
        await channel.send("written")
        await channel.receive()
    "#,
                ),
            )],
            None,
        )
        .await,
        Watch::Unwatched,
        |b| b.events(stream.build()),
    )
    .await;
    let reader = tree.session.reader();
    let user = tree.session.user_channel().unwrap();
    {
        let running = round(&mut tree.session, "go");
        tokio::pin!(running);
        tokio::select! {
            ended = &mut running => panic!("round ended before release: {ended}"),
            message = user.receive() => assert_eq!(message.as_deref(), Some("written")),
        }
        assert!(matches!(stalled.recv().await, Some(Received::Missed(_))));
        let executions = reader.executions();
        assert_eq!(executions.running.len(), 1);
        assert_eq!(executions.running[0].0, "primary");
        assert!(executions.running[0].1.get() <= executions.through);
        let plans = reader.plans();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].revision, 6);
        assert_eq!(plans[0].lists[0].items[0].text, "latest");
        assert_eq!(plans[0].lists[0].items[0].status, "in_progress");
        assert_eq!(reader.roster().agents[0].id, "primary");
        user.send("continue").await.unwrap();
        assert_eq!(running.await, "done");
    }
    assert!(reader.executions().running.is_empty());
    tree.end().await;
}

/// Exercise the producer through Python and inspect exactly what the HTTP mock saw.
#[tokio::test]
async fn active_plans_outlive_their_creation_turn_and_updates_preserve_request_prefixes() {
    use super::mock_http::{self, submit, text_reply};
    use crate::python::testing::py;
    let mut replies = vec![
        text_reply("idle"),
        text_reply("idle"),
        submit(
            "create",
            &py(r#"
        await runtime.plans.create("migration", id="work", items=["inspect source"])
    "#),
        ),
        text_reply("created"),
    ];
    replies.extend((0..9).map(|_| text_reply("idle")));
    replies.extend([
        submit(
            "update",
            &py(r#"
            lst = runtime.plans["work"]
            await lst.update("i1", text="patch source", status="blocked", reason="needs token")
        "#),
        ),
        submit("read", "print('another call')"),
        text_reply("updated"),
        submit("archive", "await runtime.plans['work'].archive()"),
        submit("after_archive", "print('archived')"),
        text_reply("archived"),
    ]);
    replies.extend((0..9).map(|_| text_reply("idle")));
    let mut tree = tree_watched(
        "OUTRIG_TEST_PLAN_PROJECTION",
        "",
        mock_http::routed(vec![("", scripted(replies))], None).await,
        Watch::Gathered,
        |b| b,
    )
    .await;
    assert_eq!(round(&mut tree.session, "go").await, "idle");
    assert_eq!(round(&mut tree.session, "go").await, "idle");
    assert_eq!(round(&mut tree.session, "go").await, "created");
    for _ in 0..9 {
        assert_eq!(round(&mut tree.session, "go").await, "idle");
    }
    assert_eq!(round(&mut tree.session, "go").await, "updated");
    assert_eq!(round(&mut tree.session, "go").await, "archived");
    for _ in 0..9 {
        assert_eq!(round(&mut tree.session, "go").await, "idle");
    }
    let (_, events, requests) = tree.end().await;
    assert_eq!(requests.len(), 28);
    assert!(!requests[0].body.to_string().contains("planner/lists"));
    // The creation round (round 3, not one of the two always-carried rounds)
    // has left the first/recent window. Only retained state carries its intent.
    let late = requests[12].body.to_string();
    assert!(!late.contains("await runtime.plans.create"));
    assert!(late.contains("inspect source") && late.contains("plan revision 1"));
    let updated = requests[14].body.to_string();
    assert!(updated.contains("patch source") && updated.contains("needs token"));
    assert!(updated.contains("plan revision 2"));
    // No rewriting of any message already seen in this round.
    for start in [13, 16] {
        for pair in requests[start..start + 3].windows(2) {
            let before = pair[0].body["messages"].as_array().unwrap();
            let after = pair[1].body["messages"].as_array().unwrap();
            assert!(after.starts_with(before));
        }
    }
    assert!(requests[17].body.to_string().contains("block ended"));
    let calls: Vec<_> = events
        .iter()
        .filter(|e| e.kind() == "model.call")
        .map(|e| serde_json::to_value(&e.payload).unwrap())
        .collect();
    assert_eq!(calls.len(), requests.len());
    assert!(
        calls[17]["retained"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["appended"] == true && i["text"].as_str().unwrap().contains("block ended"))
    );
    assert!(
        !calls[18]["retained"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["appended"] == true && i["text"].as_str().unwrap().contains("block ended"))
    );
    assert!(
        !requests
            .last()
            .unwrap()
            .body
            .to_string()
            .contains("planner/lists")
    );
}

#[tokio::test]
async fn archived_first_round_plans_do_not_reappear_on_the_wire() {
    use super::mock_http::{self, submit, text_reply};
    let mut replies = vec![
        submit(
            "create",
            "await runtime.plans.create('first round plan', items=['first round item'])",
        ),
        text_reply("created"),
        text_reply("idle"),
        submit("archive", "await runtime.plans['plan-1'].archive()"),
        text_reply("archived"),
    ];
    replies.extend((4..=11).map(|_| text_reply("idle")));
    let mut tree = tree_watched(
        "OUTRIG_TEST_ARCHIVED_PLAN_WINDOW",
        "",
        mock_http::routed(vec![("", scripted(replies))], None).await,
        Watch::Gathered,
        |b| b,
    )
    .await;
    assert_eq!(round(&mut tree.session, "go").await, "created");
    assert_eq!(round(&mut tree.session, "go").await, "idle");
    assert_eq!(round(&mut tree.session, "go").await, "archived");
    for _ in 4..=11 {
        assert_eq!(round(&mut tree.session, "go").await, "idle");
    }
    let (_, events, requests) = tree.end().await;
    let calls: Vec<_> = events
        .iter()
        .filter(|e| e.kind() == "model.call")
        .map(|e| serde_json::to_value(&e.payload).unwrap())
        .collect();
    assert_eq!(requests.len(), 13);
    for index in 4..requests.len() {
        assert!(
            requests[index].body.to_string().contains("block ended"),
            "request {index}"
        );
        let instances = calls[index]["retained"].as_array().unwrap();
        let latest = instances
            .iter()
            .filter(|i| i["key"] == "planner/lists")
            .max_by_key(|i| i["revision"].as_u64().unwrap())
            .unwrap();
        assert!(latest["text"].as_str().unwrap().contains("block ended"));
        if index == 11 {
            assert_eq!(
                latest["appended"], true,
                "round 3's ending carrier has expired"
            );
        } else {
            assert!(
                index == 4 || latest["appended"] == false,
                "unneeded repeat at {index}"
            );
        }
    }
}
