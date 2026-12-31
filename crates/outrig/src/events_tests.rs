use crate::config::{RoleAlternation, Selection};
use crate::harness::FailureClass;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::McpUndecodedTool;
use crate::error::McpFailureKind;
use crate::harness::event::*;
use crate::harness::{
    BindingStop, ChannelClose, ChannelOperation, ChannelRequestAtClose, ClosedBy, Direction,
    ExecutionOutcome, ExecutionStatus, HostedCall, McpDeclaredIn, McpOutcomeKind, McpPauseHow,
    McpPlacementKind, McpRetryCause, McpServiceStop, McpStartupCause, McpStopHow, McpUncertainCall,
    RequestOutcome, SendAtClose, ServiceCall, ServiceErrorCategory, Stopped, UncertainAtClose,
    Verdict,
};

const SOURCE: &str = "/outrig/session/20260921T103000-a1b2";

fn execid(n: u64) -> ExecId {
    ExecId::new(n)
}

fn diagnostic(text: impl ToString) -> Payload {
    Payload::InterpreterDiagnostic {
        text: text.to_string(),
    }
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

async fn opened_as(dir: &Path) -> Events {
    let mut stream = StreamBuilder::default();
    stream
        .record(dir, SOURCE.to_string())
        .await
        .expect("open the log");
    stream.build()
}

/// The CloudEvents envelope, exactly: the top level holds the standard context
/// attributes and nothing else, since an extension attribute must be lower-case
/// letters and digits and nothing OutRig-specific belongs there anyway. The
/// shape `network.rs`'s Zeek test asserts, for this log's borrowed schema.
#[tokio::test]
async fn every_record_is_a_cloudevent_with_only_standard_attributes_at_the_top() {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = opened_as(dir.path()).await;
    events.emit(Payload::ExecSubmitted {
        call: None,
        execid: execid(7),
        source: "print('hi')".to_string(),
    });
    events.emit(Payload::OutputUnattributed {
        text: "stray".to_string(),
    });
    events.close().await.expect("nothing lost");

    let records = recorded(dir.path());
    assert_eq!(records.len(), 2);
    let agent = &records[0];
    assert_eq!(
        keys(agent),
        BTreeSet::from([
            "specversion",
            "id",
            "source",
            "type",
            "subject",
            "time",
            "datacontenttype",
            "data",
        ])
    );
    for key in keys(agent) {
        assert!(
            key.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
            "{key} is not a legal CloudEvents attribute name"
        );
    }
    assert_eq!(agent["specversion"], "1.0");
    assert_eq!(agent["id"], "1", "a decimal sequence, from 1");
    assert_eq!(agent["source"], SOURCE);
    assert_eq!(agent["type"], "org.outrig.exec.submitted");
    assert_eq!(agent["subject"], "agent/primary");
    assert_eq!(agent["datacontenttype"], "application/json");
    assert_eq!(
        agent["data"],
        json!({"execid": 7, "source": "print('hi')", "call": null})
    );
    let time = agent["time"].as_str().expect("a string");
    assert_eq!(time.len(), "2026-09-21T10:30:07.412Z".len(), "{time}");
    assert!(
        time.ends_with('Z') && time.as_bytes()[19] == b'.',
        "RFC 3339 in UTC, to the millisecond: {time}"
    );
    time.parse::<jiff::Timestamp>()
        .unwrap_or_else(|e| panic!("{time}: {e}"));
    assert!(
        agent.get("outrig.session_id").is_none() && agent.get("outrigsessionid").is_none(),
        "nothing of OutRig's at the top level"
    );

    let shared = &records[1];
    assert_eq!(shared["id"], "2");
    assert_eq!(shared["type"], "org.outrig.output.unattributed");
    assert!(
        shared.get("subject").is_none(),
        "output no agent can be billed for names no agent"
    );
}

/// Each event's `data`, field for field: the schema `doc/reference/events.md`
/// documents, held here so a field renamed in code is a failure rather than a
/// silent change to every reader's input.
#[test]
fn each_event_has_exactly_its_data_fields() {
    let opening_json =
        json!({"role": "user", "parts": [{"type": "text", "text": "1 message is waiting"}]});
    let opening: crate::harness::history::Message =
        serde_json::from_value(opening_json.clone()).expect("an opening");
    let tools = vec![ToolDefinition {
        name: "submit_python".to_string(),
        description: "d".to_string(),
        parameters: json!({"type": "object"}),
    }];
    let usage = Usage {
        input_tokens: 12,
        output_tokens: 7,
        total_tokens: 19,
        cached_input_tokens: 0,
        cache_creation_input_tokens: 0,
        reasoning_tokens: 0,
    };
    let (call, attempt) = (CallId::new(1), AttemptId::new(2));
    let calls = || {
        vec![CallUsage {
            index: 0,
            model: "sonnet".into(),
            call_id: call,
            attempt_id: attempt,
            usage: Some(usage),
        }]
    };
    let id = execid(3);
    let text = |s: &str| s.to_string();
    let cases: Vec<(Payload, &str, &[&str])> = vec![
        (
            Payload::SessionProducer {
                task: None,
                name: text("outrig"),
                version: text(env!("CARGO_PKG_VERSION")),
                schema: crate::harness::event::SCHEMA,
            },
            "session.producer",
            &["name", "version", "schema", "task"],
        ),
        (
            Payload::ModelInstructions {
                model: text("sonnet"),
                preamble: text("p"),
                tools: tools.clone(),
                max_tokens: Some(4096),
            },
            "model.instructions",
            &["model", "preamble", "tools", "max_tokens"],
        ),
        (
            Payload::TurnCommitted {
                turn: 0,
                round: 1,
                incomplete: false,
                messages: vec![opening.clone()],
            },
            "turn.committed",
            &["turn", "round", "incomplete", "messages"],
        ),
        (
            Payload::ModelCall(ModelCall {
                retained: Vec::new(),
                call: 0,
                call_id: call,
                round: 1,
                budget: CallBudget {
                    model: text("sonnet"),
                    window: 128_000,
                    window_source: WindowSource::Assumed,
                    reserve: 32_000,
                    overhead: 900,
                    estimate_scale: 1.0,
                    max_tokens: Some(4096),
                    role_alternation: RoleAlternation::Relaxed,
                },
                estimate: 1_000,
                carried: vec![Chosen {
                    turn: 0,
                    why: Why::First,
                }],
                evicted: Vec::new(),
                withheld: vec![Chosen {
                    turn: 2,
                    why: Why::Promoted,
                }],
                opening: Some(Box::new(opening.clone())),
                adjacent: vec![Repeat {
                    turn: None,
                    role: Role::User,
                }],
                left_out: vec![LeftOut {
                    turn: 0,
                    message: 1,
                    part: 0,
                    reason: Omission::OtherProvider,
                }],
                refused: vec![RefusedTurn {
                    turn: 0,
                    notice: text("[outrig: not sent]"),
                }],
                cut: Some(48_000),
            }),
            "model.call",
            &[
                "call", "call_id", "round", "budget", "estimate", "carried", "evicted", "withheld",
                "opening", "adjacent", "left_out", "refused", "cut",
            ],
        ),
        (
            Payload::ExecSubmitted {
                call: None,
                execid: id,
                source: text("x"),
            },
            "exec.submitted",
            &["execid", "source", "call"],
        ),
        (
            Payload::HistoryExported {
                turns: 3,
                sequence: 40,
            },
            "history.exported",
            &["turns", "sequence"],
        ),
        (
            Payload::HistoryImported {
                version: 1,
                from: ImportedFrom {
                    session: Some(text("s")),
                    agent: Some(text("c1")),
                },
                turns: 3,
                promoted: vec![1],
                omitted: vec![OmittedCount {
                    reason: Omission::OtherProvider,
                    count: 2,
                }],
            },
            "history.imported",
            &["version", "from", "turns", "promoted", "omitted"],
        ),
        (
            Payload::SessionState {
                state: SessionState::RoundRunning,
            },
            "session.state",
            &["state"],
        ),
        (
            Payload::SessionReport {
                closed_by: ClosedBy::Owner,
                stopped: Stopped::Proven,
                executions: vec![ExecutionOutcome {
                    id,
                    status: ExecutionStatus::Unknown,
                }],
                hosted: vec![HostedCall {
                    request: RequestId::new(4),
                    agent: text("primary"),
                    binding: text("repo"),
                    outcome: HostedOutcome::Refused,
                    reason: Some(HostedReason::AdmissionClosed),
                }],
                services: vec![ServiceCall {
                    call: ServiceCallId::new(2),
                    service: text("tracker"),
                    method: text("file-issue"),
                    agent: text("primary"),
                    outcome: ServiceOutcome::Unknown,
                    category: None,
                    reason: Some(ServiceReason::Closed),
                }],
                bindings: Some(BindingStop {
                    names: vec![text("repo")],
                    group_empty: true,
                    killed: false,
                    survivors: Vec::new(),
                    exited: None,
                }),
                plans: vec![],
                requests: vec![RequestOutcome {
                    request: AgentRequestId::new(7),
                    child: text("c1"),
                    channel: Some(text("fizz")),
                    outcome: RequestEnd::Closed,
                }],
                channels: vec![ChannelClose {
                    channel: text("inbox"),
                    holder: Some(text("c2")),
                    unread: vec![text("m-2")],
                    sends: vec![SendAtClose {
                        item: MessageId::new(9),
                        agent: text("c2"),
                        outcome: ItemOutcome::Uncertain,
                        reason: Some(text("the session ended first")),
                    }],
                    unacknowledged: vec![text("m-1")],
                    requests: vec![ChannelRequestAtClose {
                        request: AgentRequestId::new(8),
                        direction: Direction::Inbound,
                        item: Some(text("q-1")),
                        end: RequestEnd::Closed,
                        acknowledged: false,
                    }],
                    uncertain: vec![UncertainAtClose {
                        item: MessageId::new(10),
                        agent: text("c2"),
                        outcome: ItemOutcome::Accepted,
                        reason: None,
                        reference: Some(text("row-3")),
                    }],
                }],
                mcp_services: vec![McpServiceStop {
                    service: text("gh"),
                    placement: McpPlacementKind::Sidecar,
                    outcome: McpOutcomeKind::Ready,
                    how: McpStopHow::Stopped,
                    proven: true,
                }],
                mcp_uncertain: vec![McpUncertainCall {
                    call: ServiceCallId::new(5),
                    service: text("gh"),
                    tool: text("create-issue"),
                    agent: text("primary"),
                    failure: Some(McpFailureKind::Transport),
                    reason: None,
                }],
                continuation: None,
                publications: Vec::new(),
                verdict: Verdict::StoppedWithUnknown,
            },
            "session.report",
            &[
                "closed_by",
                "stopped",
                "executions",
                "hosted",
                "services",
                "bindings",
                "requests",
                "plans",
                "channels",
                "mcp_services",
                "mcp_uncertain",
                "continuation",
                "publications",
                "verdict",
            ],
        ),
        (
            Payload::BindingExited {
                bindings: vec![text("repo")],
                cause: text("it was killed by SIGKILL"),
            },
            "binding.exited",
            &["bindings", "cause"],
        ),
        (
            Payload::BindingInjected {
                binding: text("notes"),
                type_name: text("__main__.Notes"),
            },
            "binding.injected",
            &["binding", "type"],
        ),
        (
            Payload::HostedReceived {
                request: RequestId::new(4),
                agent: text("primary"),
                binding: text("repo"),
                execid: Some(execid(3)),
                invocation: Some(InvocationId::new(9)),
                operation: Operation::Callattr,
                member: Some(text("commit")),
                target: Some(text("git.repo.base.Repo")),
                arguments: vec![text("'fix: x'")],
                keywords: [(text("author"), text("<git.util.Actor #9>"))].into(),
                parent: None,
                by: ReceivedBy::Binding,
            },
            "hosted.received",
            &[
                "request",
                "agent",
                "binding",
                "execid",
                "invocation",
                "operation",
                "member",
                "target",
                "arguments",
                "keywords",
                "parent",
                "by",
            ],
        ),
        (
            Payload::HostedDispatched {
                request: RequestId::new(4),
                agent: text("primary"),
                binding: text("repo"),
            },
            "hosted.dispatched",
            &["request", "agent", "binding"],
        ),
        (
            Payload::HostedEnded {
                request: RequestId::new(4),
                agent: text("primary"),
                binding: text("repo"),
                outcome: HostedOutcome::Raised,
                reason: None,
                detail: None,
                exception: Some(text("git.exc.GitCommandError")),
                traceback: Some(text("Traceback (most recent call last):\n...")),
                interrupted: false,
                duration: Duration::from_millis(250),
            },
            "hosted.ended",
            &[
                "request",
                "agent",
                "binding",
                "outcome",
                "reason",
                "detail",
                "exception",
                "traceback",
                "interrupted",
                "duration",
            ],
        ),
        (
            Payload::HostedCallback {
                parent: RequestId::new(4),
                agent: text("primary"),
                binding: text("repo"),
            },
            "hosted.callback",
            &["parent", "agent", "binding"],
        ),
        (
            Payload::ServiceBound {
                service: text("tracker"),
                kind: ServiceKind::Rust,
                methods: 3,
                generation: 1,
                unchecked: vec![text("odd")],
            },
            "service.bound",
            &["service", "kind", "methods", "generation", "unchecked"],
        ),
        (
            Payload::ServiceDescribed {
                service: text("tracker"),
                generation: 2,
                changes: ServiceChanges::default(),
                unchecked: Vec::new(),
            },
            "service.described",
            &["service", "generation", "changes", "unchecked"],
        ),
        (
            Payload::ServiceCallReceived {
                call: ServiceCallId::new(2),
                service: text("tracker"),
                kind: ServiceKind::Rust,
                method: text("file-issue"),
                generation: 1,
                agent: text("primary"),
                execid: Some(execid(3)),
                invocation: None,
                deadline: Duration::from_secs(600),
                arguments: None,
                mcp: None,
            },
            "service.call.received",
            &[
                "call",
                "service",
                "kind",
                "method",
                "generation",
                "agent",
                "execid",
                "invocation",
                "deadline",
                "arguments",
            ],
        ),
        (
            Payload::ServiceCallDispatched {
                call: ServiceCallId::new(2),
                service: text("tracker"),
                method: text("file-issue"),
                agent: text("primary"),
            },
            "service.call.dispatched",
            &["call", "service", "method", "agent"],
        ),
        (
            Payload::ServiceCallCancelSent {
                call: ServiceCallId::new(2),
                service: text("tracker"),
                agent: text("primary"),
                reason: ServiceReason::Deadline,
            },
            "service.call.cancel.sent",
            &["call", "service", "agent", "reason"],
        ),
        (
            Payload::ServiceCallEnded {
                call: ServiceCallId::new(2),
                service: text("tracker"),
                kind: ServiceKind::Rust,
                method: text("file-issue"),
                agent: text("primary"),
                execid: Some(execid(3)),
                outcome: ServiceOutcome::Raised,
                category: Some(ServiceErrorCategory::Unavailable),
                reason: None,
                detail: None,
                bytes: None,
                duration: Duration::from_millis(40),
                body: None,
                mcp: None,
            },
            "service.call.ended",
            &[
                "call", "service", "kind", "method", "agent", "execid", "outcome", "category",
                "reason", "detail", "bytes", "duration", "body",
            ],
        ),
        (
            Payload::McpServiceStarted {
                service: text("my_fs"),
                server: Some(text("my-fs")),
                placement: McpPlacementKind::Command,
                declared_in: McpDeclaredIn::Config,
                tools: 3,
                listing: 1,
                undecoded: vec![McpUndecodedTool::new(
                    Some(text("bad")),
                    text("invalid type: sequence, expected a map"),
                )],
                attempts: 2,
                duration: Duration::from_millis(900),
                detail: None,
            },
            "mcp.service.started",
            &[
                "service",
                "server",
                "placement",
                "declared_in",
                "tools",
                "listing",
                "undecoded",
                "attempts",
                "duration",
                "detail",
            ],
        ),
        (
            Payload::McpServiceRetry {
                service: text("gh"),
                attempt: 1,
                delay: Duration::from_millis(500),
                cause: McpRetryCause {
                    kind: Some(McpFailureKind::Timeout),
                    message: text("no `initialize` response within 120s"),
                },
            },
            "mcp.service.retry",
            &["service", "attempt", "delay", "cause"],
        ),
        (
            Payload::McpServiceFailed {
                service: text("gh"),
                outcome: McpOutcomeKind::Misconfigured,
                cause: McpStartupCause {
                    service: text("gh"),
                    server: None,
                    placement: McpPlacementKind::Sidecar,
                    declared_in: McpDeclaredIn::Owner,
                    command: Some(text("TOKEN=${GH_TOKEN} gh-mcp")),
                    exit: Some(text("code 127")),
                    stderr_tail: Some(text("gh-mcp: not found")),
                    message: text("connection closed: initialize response"),
                    kind: Some(McpFailureKind::Transport),
                    attempts: 1,
                },
                attempts: 1,
                duration: Duration::from_millis(40),
            },
            "mcp.service.failed",
            &["service", "outcome", "cause", "attempts", "duration"],
        ),
        (
            Payload::McpServicePaused {
                service: text("gh"),
                how: McpPauseHow::Hold,
                proven: true,
                calls: vec![],
            },
            "mcp.service.paused",
            &["service", "how", "proven", "calls"],
        ),
        (
            Payload::McpServiceResumed {
                service: text("gh"),
                proven: true,
            },
            "mcp.service.resumed",
            &["service", "proven"],
        ),
        (
            Payload::McpServiceStopped {
                service: text("gh"),
                how: McpStopHow::Stopped,
                proven: false,
            },
            "mcp.service.stopped",
            &["service", "how", "proven"],
        ),
        (
            Payload::McpServiceRelisted {
                service: text("fs"),
                agent: text("primary"),
                listing: 2,
                undecoded: Vec::new(),
            },
            "mcp.service.relisted",
            &["service", "agent", "listing", "undecoded"],
        ),
        (
            Payload::McpServiceListChanged {
                service: text("fs"),
            },
            "mcp.service.list.changed",
            &["service"],
        ),
        (
            Payload::McpServiceDisconnected {
                service: text("fs"),
                cause: McpRetryCause {
                    kind: Some(McpFailureKind::Transport),
                    message: text("Transport closed"),
                },
            },
            "mcp.service.disconnected",
            &["service", "cause"],
        ),
        (
            Payload::McpServiceReconnected {
                service: text("fs"),
                attempts: 1,
                listing: 2,
                undecoded: Vec::new(),
            },
            "mcp.service.reconnected",
            &["service", "attempts", "listing", "undecoded"],
        ),
        (
            Payload::BindingRefused {
                binding: text("repo"),
                declared_in: Some("/repo/.agents/outrig/config.toml".into()),
                reason: text("the operator did not approve its declaration"),
            },
            "binding.refused",
            &["binding", "declared_in", "reason"],
        ),
        (
            Payload::ApplicationProvisioned {
                path: None,
                digest: text("0123456789abcdef"),
                label: Some(text("review 1.4")),
                mount: text("/outrig/app/0123456789abcdef"),
                requires: vec![text("pure==1.0")],
                packages: Some(text("/outrig/bindings/fedcba9876543210")),
                imports: vec![text("review.agents")],
            },
            "application.provisioned",
            &[
                "path", "digest", "label", "mount", "requires", "packages", "imports",
            ],
        ),
        (
            Payload::ApplicationImported {
                module: text("review.agents"),
                code: Some(text("import-failed")),
                reason: Some(text("ValueError was raised\nTraceback ...")),
            },
            "application.imported",
            &["module", "code", "reason"],
        ),
        (
            Payload::SkillDiscovered {
                skills: vec![DiscoveredSkill {
                    name: text("review"),
                    source: text("project"),
                    description: text("Reviews a change."),
                    digest: text("ab12"),
                    executable: true,
                }],
                diagnostics: vec![SkillDiagnostic {
                    skill: Some(text("review")),
                    source: text("user"),
                    code: text("shadowed"),
                    message: text("skill \"review\" from the \"user\" source is shadowed"),
                }],
            },
            "skill.discovered",
            &["skills", "diagnostics"],
        ),
        (
            Payload::SkillImported {
                skill: text("review"),
                source: text("project"),
                agent: Some(text("primary")),
                digest: Some(text("ab12")),
                reload: false,
                code: None,
                reason: None,
            },
            "skill.imported",
            &[
                "skill", "source", "agent", "digest", "reload", "code", "reason",
            ],
        ),
        (
            Payload::SkillDirectiveReceived {
                skill: text("review-diff"),
                source: text("project"),
                message: MessageId::new(5),
                channel: text("user"),
            },
            "skill.directive.received",
            &["skill", "source", "message", "channel"],
        ),
        (
            Payload::SkillInvocationStarted {
                invocation: InvocationId::new(9),
                skill: text("review-diff"),
                source: text("project"),
                digest: text("ab12"),
                params: Some(text("{\"paths\": [\"a.py\"]}")),
                by: ParamsBy::Parser,
                call: Some(AgentRequestId::new(7)),
                bindings: vec![text("repo")],
            },
            "skill.invocation.started",
            &[
                "invocation",
                "skill",
                "source",
                "digest",
                "params",
                "by",
                "call",
                "bindings",
            ],
        ),
        (
            Payload::SkillInvocationFinished {
                invocation: InvocationId::new(9),
                outcome: InvocationEnd::Returned,
                duration: Duration::from_millis(1500),
                result: Some(text("builtins.list")),
                exception: None,
                usage: Some(usage),
            },
            "skill.invocation.finished",
            &[
                "invocation",
                "outcome",
                "duration",
                "result",
                "exception",
                "usage",
            ],
        ),
        (
            Payload::AgentStarted {
                model: text("sonnet"),
                python: text("3.13.15"),
                container: text("outrig-x"),
                tool_call_max: 50,
                tool_result_max: 262_144,
            },
            "agent.started",
            &[
                "model",
                "python",
                "container",
                "tool_call_max",
                "tool_result_max",
            ],
        ),
        (Payload::AgentStopped {}, "agent.stopped", &[]),
        (
            Payload::RoundStarted {
                round: 1,
                requests: None,
            },
            "round.started",
            &["round", "requests"],
        ),
        (
            Payload::ExecRefused {
                source: text("x"),
                call: Some(text("tool-1")),
                execid: id,
                holder: Some(execid(2)),
                reason: Refusal::Held,
            },
            "exec.refused",
            &["execid", "holder", "reason", "source", "call"],
        ),
        (
            Payload::ExecCompleted {
                execid: id,
                status: ExecStatus::Ok,
                duration: Duration::from_millis(500),
                output: text("hi\n"),
                dropped: 0,
                error: None,
                background: Vec::new(),
            },
            "exec.completed",
            &[
                "execid",
                "status",
                "duration",
                "output",
                "dropped",
                "error",
                "background",
            ],
        ),
        (
            Payload::MemoryExhausted { execid: id },
            "memory.exhausted",
            &["execid"],
        ),
        (
            Payload::ExecCancelSent { execid: id },
            "exec.cancel.sent",
            &["execid"],
        ),
        (
            Payload::ExecInterruptSent {
                execid: id,
                runaway: true,
            },
            "exec.interrupt.sent",
            &["execid", "runaway"],
        ),
        (
            Payload::ExecProbeFailed {
                execid: id,
                verdict: ProbeVerdict::Spinning,
            },
            "exec.probe.failed",
            &["execid", "verdict"],
        ),
        (
            Payload::ExecAbandoned {
                execid: id,
                why: Abandoned::Runaway,
            },
            "exec.abandoned",
            &["execid", "why"],
        ),
        (
            Payload::PlanChanged {
                list_id: text("p"),
                revision: 1,
                plan_revision: 1,
                list: crate::harness::PlanList {
                    id: text("p"),
                    title: text("work"),
                    state: text("active"),
                    revision: 1,
                    items: vec![],
                    next: 0,
                },
            },
            "plan.changed",
            &["list_id", "revision", "plan_revision", "list"],
        ),
        (
            Payload::InventoryObserved {
                execid: id,
                names: vec![Held {
                    name: text("x"),
                    type_name: text("int"),
                }],
                total: 1,
                more: 0,
            },
            "inventory.observed",
            &["execid", "names", "total", "more"],
        ),
        (
            Payload::ExecWaitStarted {
                execid: id,
                wait: 1,
                on: vec![Awaited::Task {
                    name: text("ci_run"),
                    code: Some(text("to_thread")),
                    call: Some(text("time.sleep(3)")),
                }],
                more: 0,
                return_when: ReturnWhen::FirstCompleted,
                timeout: Some(Duration::from_millis(1_500)),
                elapsed: Duration::from_millis(1_000),
            },
            "exec.wait.started",
            &[
                "execid",
                "wait",
                "on",
                "more",
                "return_when",
                "timeout",
                "elapsed",
            ],
        ),
        (
            Payload::ExecWaitEnded {
                execid: id,
                wait: 1,
                how: WaitEnd::Message,
                done: vec![Awaited::Call {
                    id: Some(7),
                    function: text("pkg.review_section"),
                    child: Some(text("c1")),
                    name: Some(text("reviewer")),
                }],
                channels: vec![text("user")],
                error: None,
                duration: Duration::from_millis(2_500),
            },
            "exec.wait.ended",
            &[
                "execid", "wait", "how", "done", "channels", "error", "duration",
            ],
        ),
        (
            Payload::ToolResultTruncated {
                execid: id,
                size: 2_000,
                max: 1_024,
                kept: 600,
            },
            "tool.result.truncated",
            &["execid", "size", "max", "kept"],
        ),
        (
            Payload::ContextPromoted { turns: vec![1, 2] },
            "context.promoted",
            &["turns"],
        ),
        (
            Payload::ContextDemoted { turns: vec![1] },
            "context.demoted",
            &["turns"],
        ),
        (
            Payload::OutputUnattributed { text: text("t") },
            "output.unattributed",
            &["text"],
        ),
        (
            Payload::InterpreterDiagnostic { text: text("t") },
            "interpreter.diagnostic",
            &["text"],
        ),
        (
            Payload::InterpreterExited {
                cause: text("c"),
                expected: false,
            },
            "interpreter.exited",
            &["cause", "expected"],
        ),
        (
            Payload::ModelRoundCompleted {
                round: 1,
                stopped: None,
                usage: Some(usage),
                calls: calls(),
                attempts: vec![attempt],
                input_tokens_max: Some(12),
                descendants: vec![AttemptId::new(5)],
                total: Some(usage),
            },
            "model.round.completed",
            &[
                "round",
                "stopped",
                "usage",
                "calls",
                "attempts",
                "input_tokens_max",
                "descendants",
                "total",
            ],
        ),
        (
            Payload::ModelRoundFailed {
                round: 1,
                error: text("e"),
                calls: calls(),
                usage: None,
                attempts: vec![attempt],
                descendants: Vec::new(),
                total: None,
            },
            "model.round.failed",
            &[
                "round",
                "error",
                "calls",
                "usage",
                "attempts",
                "descendants",
                "total",
            ],
        ),
        (
            Payload::ModelRoundDropped {
                round: 1,
                calls: calls(),
                usage: None,
                attempts: vec![attempt],
                descendants: Vec::new(),
                total: None,
            },
            "model.round.dropped",
            &[
                "round",
                "calls",
                "usage",
                "attempts",
                "descendants",
                "total",
            ],
        ),
        (
            Payload::ModelRoundUsage {
                round: 1,
                attempts: vec![attempt],
                usage: Some(usage),
            },
            "model.round.usage",
            &["round", "attempts", "usage"],
        ),
        (
            Payload::AgentSpawned {
                name: text("audit"),
                parent: text("agent/primary"),
                kind: ChildKind::Request,
                model: text("fast"),
                depth: 2,
                inputs: vec![InputBrief {
                    name: text("repo_path"),
                    type_name: text("str"),
                    preview: text("\"/workspace\""),
                }],
                facilities: Some(vec![
                    FacilityBrief {
                        name: text("files"),
                        kind: FacilityKind::Binding,
                        target: Some(text("repo")),
                        type_name: text("git.Repo"),
                    },
                    FacilityBrief {
                        name: text("task"),
                        kind: FacilityKind::Object,
                        target: None,
                        type_name: text("app.Task"),
                    },
                ]),
                channels: vec![ChannelBrief {
                    name: text("fizz"),
                    request: text("str"),
                    reply: text("Thing"),
                }],
            },
            "agent.spawned",
            &[
                "name",
                "parent",
                "kind",
                "model",
                "depth",
                "inputs",
                "facilities",
                "channels",
            ],
        ),
        (
            Payload::AgentRequestSent {
                request: AgentRequestId::new(7),
                channel: Some(text("fizz")),
                sender: text("agent/primary"),
                body: text("\"Hello\""),
                attempts_max: 3,
            },
            "agent.request.sent",
            &["request", "channel", "sender", "body", "attempts_max"],
        ),
        (
            Payload::AgentRequestReceived {
                request: AgentRequestId::new(7),
                round: Some(1),
            },
            "agent.request.received",
            &["request", "round"],
        ),
        (
            Payload::AgentRequestReplied {
                request: AgentRequestId::new(7),
                attempt: 1,
                value: text("{}"),
            },
            "agent.request.replied",
            &["request", "attempt", "value"],
        ),
        (
            Payload::AgentRequestInvalid {
                request: AgentRequestId::new(7),
                attempt: 1,
                problems: vec![text("$.name: missing")],
            },
            "agent.request.invalid",
            &["request", "attempt", "problems"],
        ),
        (
            Payload::AgentRequestFailed {
                request: AgentRequestId::new(7),
                message: text("no such file"),
            },
            "agent.request.failed",
            &["request", "message"],
        ),
        (
            Payload::AgentRequestCancelled {
                request: AgentRequestId::new(7),
                received: true,
                by: text("sender"),
                reason: None,
            },
            "agent.request.cancelled",
            &["request", "received", "by", "reason"],
        ),
        (
            Payload::AgentRequestProgress {
                request: AgentRequestId::new(7),
                body: text("half way"),
            },
            "agent.request.progress",
            &["request", "body"],
        ),
        (
            Payload::AgentRequestEnded {
                request: AgentRequestId::new(7),
                outcome: RequestEnd::Accepted,
                attempts: 1,
                rounds: vec![1, 2],
                cause: None,
            },
            "agent.request.ended",
            &["request", "outcome", "attempts", "rounds", "cause"],
        ),
        (
            Payload::AgentRequestRefused {
                request: AgentRequestId::new(7),
                ended: RequestEnd::Cancelled,
            },
            "agent.request.refused",
            &["request", "ended"],
        ),
        (
            Payload::AgentCallStarted {
                request: AgentRequestId::new(7),
                parent: text("agent/primary"),
                module: text("review"),
                qualname: text("analyze_code"),
                digest: Some(text("3b4c")),
                invocation: Some(InvocationId::new(9)),
            },
            "agent.call.started",
            &[
                "request",
                "parent",
                "module",
                "qualname",
                "digest",
                "invocation",
            ],
        ),
        (
            Payload::AgentCallEnded {
                request: AgentRequestId::new(7),
                outcome: RequestEnd::Accepted,
                usage: Some(usage),
                invocation: None,
                value: Some(text("{\"question\": \"Which paths?\"}")),
            },
            "agent.call.ended",
            &["request", "outcome", "usage", "invocation", "value"],
        ),
        (
            Payload::AgentInstanceStarted {
                instance: AgentInstanceId::new(4),
                parent: text("agent/primary"),
                module: text("agents"),
                qualname: text("FooAgent"),
                digest: None,
                inputs: vec![],
                facilities: None,
                channels: vec![ChannelBrief {
                    name: text("fizz"),
                    request: text("str"),
                    reply: text("Thing"),
                }],
                contributions: vec![ContributionBrief {
                    title: text("Task"),
                    length: 17,
                }],
                has_self: true,
            },
            "agent.instance.started",
            &[
                "instance",
                "parent",
                "module",
                "qualname",
                "digest",
                "inputs",
                "facilities",
                "channels",
                "contributions",
                "self",
            ],
        ),
        (
            Payload::AgentInstanceReady {
                instance: AgentInstanceId::new(4),
                error: None,
            },
            "agent.instance.ready",
            &["instance", "error"],
        ),
        (
            Payload::AgentInstanceReleased {
                instance: AgentInstanceId::new(4),
                how: InstanceRelease::AsyncWith,
                requests: vec![AgentRequestId::new(7)],
                usage: Some(usage),
            },
            "agent.instance.released",
            &["instance", "how", "requests", "usage"],
        ),
        (
            Payload::AgentInstanceCollected {
                instance: AgentInstanceId::new(4),
            },
            "agent.instance.collected",
            &["instance"],
        ),
        (
            Payload::AgentInstanceHandleCollected {
                instance: AgentInstanceId::new(4),
                request: AgentRequestId::new(7),
            },
            "agent.instance.handle.collected",
            &["instance", "request"],
        ),
        (
            Payload::AgentReleased {
                released: vec![text("c1")],
                ended: vec![text("c1"), text("c2")],
                requests: vec![AgentRequestId::new(7)],
            },
            "agent.released",
            &["released", "ended", "requests"],
        ),
        (Payload::AgentWedged {}, "agent.wedged", &[]),
        (
            Payload::ModelAttempt(ModelAttempt {
                call_id: call,
                attempt_id: attempt,
                model: text("sonnet"),
                identifier: text("claude-sonnet-4-6"),
                max_tokens: Some(4096),
                error: Some(text("HTTP 429 Too Many Requests")),
                usage: None,
                finish_reason: None,
            }),
            "model.attempt",
            &[
                "call_id",
                "attempt_id",
                "model",
                "identifier",
                "max_tokens",
                "error",
                "usage",
                "finish_reason",
            ],
        ),
        (
            Payload::ModelRetry {
                model: text("sonnet"),
                attempt: 2,
                delay: Duration::from_millis(1_500),
                error: text("429"),
                call_id: call,
                attempt_id: attempt,
            },
            "model.retry",
            &[
                "model",
                "attempt",
                "delay",
                "error",
                "call_id",
                "attempt_id",
            ],
        ),
        (
            Payload::ModelFailover {
                from: text("a"),
                to: text("b"),
                error: text("e"),
                class: FailureClass::Outage,
                call_id: call,
                attempt_id: Some(attempt),
            },
            "model.failover",
            &["from", "to", "error", "class", "call_id", "attempt_id"],
        ),
        (
            Payload::ModelSelectionMoved {
                alias: text("smart"),
                from: text("a"),
                to: text("b"),
                class: FailureClass::RateLimited,
                call_id: call,
            },
            "model.selection.moved",
            &["alias", "from", "to", "class", "call_id"],
        ),
        (
            Payload::ModelSelectionRestored {
                alias: Some(text("smart")),
                member: Some(text("b")),
                requested: text("b"),
                order: vec![text("a"), text("b")],
                fallback: false,
                policy: Some(Selection::Sticky),
            },
            "model.selection.restored",
            &[
                "alias",
                "member",
                "requested",
                "order",
                "fallback",
                "policy",
            ],
        ),
        (
            Payload::ModelWithheld {
                model: text("sonnet"),
                call_id: call,
                turn: 3,
                finish_reason: text("content_filter"),
            },
            "model.withheld",
            &["model", "call_id", "turn", "finish_reason"],
        ),
        (
            Payload::ModelUsageReplaced {
                call_id: call,
                attempt_id: attempt,
                usage,
            },
            "model.usage.replaced",
            &["call_id", "attempt_id", "usage"],
        ),
        (
            Payload::ModelUsageRefused {
                call_id: Some(call),
                attempt_id: attempt,
                usage,
                reason: UsageRefusal::Replaced,
            },
            "model.usage.refused",
            &["call_id", "attempt_id", "usage", "reason"],
        ),
        (
            Payload::MessageSent {
                message: MessageId::new(3),
                channel: text("user"),
                from: text("user"),
                to: text("agent/primary"),
                sender: Some(text("user")),
                body: text("hi"),
            },
            "message.sent",
            &["message", "channel", "from", "to", "sender", "body"],
        ),
        (
            Payload::ChannelAttached {
                channel: text("inbox"),
                kind: text("plain"),
                direction: None,
                receives: text("str"),
                sends: text("app.messages:Note"),
                bound: 256,
                wake: text("announce"),
            },
            "channel.attached",
            &[
                "channel",
                "kind",
                "direction",
                "receives",
                "sends",
                "bound",
                "wake",
            ],
        ),
        (
            Payload::ChannelRequestSent {
                channel: text("asks"),
                request: AgentRequestId::new(5),
                item: MessageId::new(6),
                body: text("\"may I?\""),
            },
            "channel.request.sent",
            &["channel", "request", "item", "body"],
        ),
        (
            Payload::ChannelRequestEnded {
                channel: text("asks"),
                request: AgentRequestId::new(5),
                outcome: RequestEnd::Failed,
                reason: Some(text("no")),
            },
            "channel.request.ended",
            &["channel", "request", "outcome", "reason"],
        ),
        (
            Payload::ChannelRequestRefused {
                channel: text("asks"),
                request: AgentRequestId::new(5),
                ended: RequestEnd::Cancelled,
            },
            "channel.request.refused",
            &["channel", "request", "ended"],
        ),
        (
            Payload::ChannelSettled {
                channel: text("questions"),
                request: AgentRequestId::new(7),
                item: Some(text("q-1")),
                refused: false,
            },
            "channel.settled",
            &["channel", "request", "item", "refused"],
        ),
        (
            Payload::ChannelConsumed {
                channel: text("inbox"),
                item: text("m-1"),
                delivery: MessageId::new(3),
            },
            "channel.consumed",
            &["channel", "item", "delivery"],
        ),
        (
            Payload::ChannelClosed {
                channel: text("inbox"),
                reason: text("peer gone"),
            },
            "channel.closed",
            &["channel", "reason"],
        ),
        (
            Payload::ChannelItemOutcome {
                channel: text("inbox"),
                item: MessageId::new(4),
                outcome: ItemOutcome::NotAccepted,
                reason: Some(text("no room")),
                reference: None,
            },
            "channel.item.outcome",
            &["channel", "item", "outcome", "reason", "reference"],
        ),
        (
            Payload::ChannelItemResolved {
                channel: text("asks"),
                item: MessageId::new(5),
                request: Some(AgentRequestId::new(6)),
                operation: ChannelOperation::Withdrawal,
                answer: Resolved::Replied,
                reason: None,
                reference: Some(text("row-9")),
            },
            "channel.item.resolved",
            &[
                "channel",
                "item",
                "request",
                "operation",
                "answer",
                "reason",
                "reference",
            ],
        ),
        (
            Payload::MessageRefused {
                message: MessageId::new(3),
                channel: text("user"),
                from: text("user"),
                to: text("agent/primary"),
                reason: text("full"),
            },
            "message.refused",
            &["message", "channel", "from", "to", "reason"],
        ),
        (
            Payload::MessageReceived {
                execid: Some(id),
                message: MessageId::new(3),
                channel: text("user"),
                from: text("user"),
                to: text("agent/primary"),
            },
            "message.received",
            &["message", "channel", "from", "to", "execid"],
        ),
        (
            Payload::ModelText {
                text: text("example"),
            },
            "model.text",
            &["text"],
        ),
        (
            Payload::AgentRoundRetry {
                round: 1,
                delay: Duration::ZERO,
                error: text("example"),
                attempt_id: None,
                after_work: true,
            },
            "agent.round.retry",
            &["round", "delay", "error", "attempt_id", "after_work"],
        ),
        (
            Payload::AgentConstructFailed {
                class: text("example"),
                module: text("example"),
                qualname: text("example"),
                code: text("example"),
                reason: text("example"),
            },
            "agent.construct.failed",
            &["class", "module", "qualname", "code", "reason"],
        ),
        (
            Payload::ModelLimitWarned {
                threshold: 1,
                remaining: 1,
                spent: 1,
                limit: 1,
            },
            "model.limit.warned",
            &["threshold", "remaining", "spent", "limit"],
        ),
        (
            Payload::ModelLimitReached {
                spent: 1,
                limit: 1,
                round: None,
                requests: Vec::new(),
            },
            "model.limit.reached",
            &["spent", "limit", "round", "requests"],
        ),
        (
            Payload::ModelLimitReset {
                spent_before: 1,
                limit_before: None,
                spent_after: 1,
                limit_after: None,
            },
            "model.limit.reset",
            &["spent_before", "limit_before", "spent_after", "limit_after"],
        ),
        (
            Payload::ContinuationAssessed {
                sequence: 1,
                consulted: true,
                hook: true,
            },
            "continuation.assessed",
            &["sequence", "consulted", "hook"],
        ),
        (
            Payload::ContinuationDisposition {
                kind: text("example"),
                id: text("example"),
                disposition: text("example"),
            },
            "continuation.disposition",
            &["kind", "id", "disposition"],
        ),
        (
            Payload::ContinuationCutStaged {
                identity: text("example"),
                paths: vec![crate::harness::DesignatedPath {
                    path: "/workspace/file".into(),
                    host_path: "/home/operator/file".into(),
                    agent: text("primary"),
                }],
                data: Vec::new(),
                writers: Vec::new(),
            },
            "continuation.cut.staged",
            &["identity", "paths", "data", "writers"],
        ),
        (
            Payload::ContinuationCutRefused {
                blockers: Vec::new(),
            },
            "continuation.cut.refused",
            &["blockers"],
        ),
        (
            Payload::ContinuationCutDegraded {
                writers: Vec::new(),
            },
            "continuation.cut.degraded",
            &["writers"],
        ),
        (
            Payload::ContinuationStorage {
                identity: text("example"),
                method: text("example"),
                outcome: text("example"),
            },
            "continuation.storage",
            &["identity", "method", "outcome"],
        ),
        (
            Payload::ContinuationResumed {
                step_durations: Default::default(),
                outcome: crate::harness::ResumeOutcome {
                    identity: text("cut"),
                    checkpoint: None,
                    restored: Vec::new(),
                    omitted: Vec::new(),
                    kept: Vec::new(),
                    lost: Vec::new(),
                    changed: Vec::new(),
                    alias_fallback: None,
                    notice: text("restored"),
                    notice_omitted: 0,
                },
            },
            "continuation.resumed",
            &["outcome", "step_durations"],
        ),
        (
            Payload::ContinuationPublished {
                checkpoint: crate::harness::Checkpoint {
                    session: text("s"),
                    sequence: 1,
                    since: 2,
                    digest: text("digest"),
                    resumed_from: None,
                },
                acknowledged: true,
            },
            "continuation.published",
            &["checkpoint", "acknowledged"],
        ),
        (
            Payload::ContinuationDesignated {
                operation: crate::harness::PreparationKind::Save,
                paths: vec![crate::harness::DesignatedPath {
                    path: "/workspace/file".into(),
                    host_path: "/home/operator/file".into(),
                    agent: text("primary"),
                }],
                data: Vec::new(),
                revision: 1,
                at: None,
                reviewed_at: None,
                refusals: Vec::new(),
                refusals_omitted: 1,
                refreshed: true,
            },
            "continuation.designated",
            &[
                "operation",
                "paths",
                "data",
                "revision",
                "at",
                "reviewed_at",
                "refusals",
                "refusals_omitted",
                "refreshed",
            ],
        ),
        (
            Payload::QuestionAsked {
                request: AgentRequestId::new(1),
                question: text("example"),
                body: text("example"),
                chain: Vec::new(),
            },
            "agent.question.asked",
            &["request", "question", "body", "chain"],
        ),
        (
            Payload::QuestionEscalated {
                question: text("example"),
                hop: text("example"),
                hop_request: AgentRequestId::new(1),
                target: text("example"),
                chain: Vec::new(),
            },
            "agent.question.escalated",
            &["question", "hop", "hop_request", "target", "chain"],
        ),
        (
            Payload::QuestionForwarded {
                question: text("example"),
                hop: text("example"),
                hop_request: AgentRequestId::new(1),
                target: text("example"),
                chain: Vec::new(),
            },
            "agent.question.forwarded",
            &["question", "hop", "hop_request", "target", "chain"],
        ),
        (
            Payload::QuestionAnswered {
                question: text("example"),
                answer: None,
            },
            "agent.question.answered",
            &["question", "answer"],
        ),
        (
            Payload::QuestionDeclined {
                question: text("example"),
                reason: text("example"),
            },
            "agent.question.declined",
            &["question", "reason"],
        ),
        (
            Payload::QuestionCancelled {
                question: text("example"),
                reason: text("example"),
            },
            "agent.question.cancelled",
            &["question", "reason"],
        ),
        (
            Payload::QuestionRefused {
                question: text("example"),
                reason: text("example"),
            },
            "agent.question.refused",
            &["question", "reason"],
        ),
    ];

    let mut seen = BTreeSet::new();
    for (payload, kind, fields) in &cases {
        let classes = payload.classifications();
        let names: BTreeSet<_> = classes.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names.len(),
            classes.len(),
            "{kind}: duplicate classifications"
        );
        assert!(
            fields.iter().all(|field| names.contains(field)),
            "{kind}: unclassified field"
        );
        // Negative case: a newly serialized field without a policy is rejected.
        let mut added = fields.to_vec();
        added.push("unclassified_new_field");
        assert!(!added.iter().all(|field| names.contains(field)));
        let mut projected = payload.clone();
        let redacted = projected.redact();
        let projected = serde_json::to_value(&projected).expect("projected data");
        let mut expected = serde_json::to_value(payload).expect("original data");
        for field in &redacted {
            let pointer = format!("/{}", field.replace('.', "/"));
            // A nested field whose parent is absent remains absent.
            if let Some(value) = expected.pointer_mut(&pointer) {
                *value = match value {
                    Value::Array(_) => json!([]),
                    Value::Object(_) => json!({}),
                    _ => Value::Null,
                };
            }
        }
        assert_eq!(
            projected, expected,
            "{kind}: projection follows classification"
        );
        assert_eq!(payload.kind(), *kind);
        assert!(seen.insert(*kind), "{kind} twice");
        let data = serde_json::to_value(payload).expect("encodes");
        assert_eq!(
            keys(&data),
            fields.iter().copied().collect::<BTreeSet<_>>(),
            "{kind}"
        );
    }

    assert_eq!(
        seen.len(),
        Payload::CLASSIFIED_VARIANTS,
        "every variant has a fixture"
    );

    // An MCP service's call is a call of the same kinds, with fields of its own beside theirs.
    let mcp: [(Payload, &str, &[&str]); 2] = [
        (
            Payload::ServiceCallReceived {
                call: ServiceCallId::new(3),
                service: text("fs"),
                kind: ServiceKind::Mcp,
                method: text("read-file"),
                generation: 2,
                agent: text("primary"),
                execid: Some(execid(3)),
                invocation: None,
                deadline: Duration::from_secs(600),
                arguments: None,
                mcp: Some(McpCallReceived {
                    tool: text("read-file"),
                    listing: 2,
                }),
            },
            "service.call.received",
            &[
                "call",
                "service",
                "kind",
                "method",
                "generation",
                "agent",
                "execid",
                "invocation",
                "deadline",
                "arguments",
                "tool",
                "listing",
            ],
        ),
        (
            Payload::ServiceCallEnded {
                call: ServiceCallId::new(3),
                service: text("fs"),
                kind: ServiceKind::Mcp,
                method: text("read-file"),
                agent: text("primary"),
                execid: Some(execid(3)),
                outcome: ServiceOutcome::Returned,
                category: None,
                reason: None,
                detail: None,
                bytes: Some(120),
                duration: Duration::from_millis(40),
                body: None,
                mcp: Some(McpCallEnded {
                    tool: text("read-file"),
                    listing: 2,
                    state: Some(McpDispatchState::ResponseReceived),
                    failure: None,
                    is_error: Some(false),
                    blocks: Some([(text("text"), 1)].into()),
                    structured: Some(true),
                }),
            },
            "service.call.ended",
            &[
                "call",
                "service",
                "kind",
                "method",
                "agent",
                "execid",
                "outcome",
                "category",
                "reason",
                "detail",
                "bytes",
                "duration",
                "body",
                "tool",
                "listing",
                "state",
                "failure",
                "is_error",
                "blocks",
                "structured",
            ],
        ),
    ];
    for (payload, kind, fields) in &mcp {
        assert_eq!(payload.kind(), *kind);
        let data = serde_json::to_value(payload).expect("encodes");
        assert_eq!(
            keys(&data),
            fields.iter().copied().collect::<BTreeSet<_>>(),
            "{kind} of an MCP service"
        );
    }

    let nested = |payload: &Payload, field: &str| {
        let data = serde_json::to_value(payload).expect("encodes");
        keys(&data[field])
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let case = |kind: &str| {
        &cases
            .iter()
            .find(|(_, case, _)| *case == kind)
            .expect("the case")
            .0
    };
    let completed = case("model.round.completed");
    assert_eq!(
        nested(completed, "usage"),
        [
            "cache_creation_input_tokens",
            "cached_input_tokens",
            "input_tokens",
            "output_tokens",
            "reasoning_tokens",
            "total_tokens",
        ]
    );
    let data = serde_json::to_value(completed).expect("encodes");
    assert_eq!(
        keys(&data["calls"][0]),
        BTreeSet::from(["index", "model", "call_id", "attempt_id", "usage"]),
        "each call names the model and the attempt that answered it"
    );
    let failed = serde_json::to_value(case("model.round.failed")).expect("encodes");
    assert_eq!(failed["usage"], Value::Null, "null, never zero");
    let call = case("model.call");
    assert_eq!(
        nested(call, "budget"),
        [
            "estimate_scale",
            "max_tokens",
            "model",
            "overhead",
            "reserve",
            "role_alternation",
            "window",
            "window_source"
        ]
    );
    let data = serde_json::to_value(call).expect("encodes");
    assert_eq!(data["budget"]["window_source"], "assumed");
    assert_eq!(data["carried"], json!([{"turn": 0, "why": "first"}]));
    assert_eq!(data["withheld"], json!([{"turn": 2, "why": "promoted"}]));
    assert_eq!(data["adjacent"], json!([{"turn": null, "role": "user"}]));
    assert_eq!(
        data["left_out"],
        json!([{"turn": 0, "message": 1, "part": 0, "reason": "other-provider"}])
    );
    // OutRig's own form of the message, which an exported conversation holds.
    assert_eq!(data["opening"], opening_json);
    // OutRig's tool definition is written as rig's was.
    assert_eq!(
        serde_json::to_value(&tools[0]).expect("encodes"),
        serde_json::to_value(rig::completion::ToolDefinition::new(
            rig::completion::message::ToolName::new("submit_python").expect("a name"),
            "d",
            json!({"type": "object"}),
        ))
        .expect("rig encodes it")
    );
    let completed = serde_json::to_value(case("exec.completed")).expect("encodes");
    assert_eq!(completed["duration"], json!(0.5), "seconds, as a number");
    let report = serde_json::to_value(case("session.report")).expect("encodes");
    assert_eq!(
        report,
        json!({
            "closed_by": {"by": "owner"},
            "plans": [],
            "continuation": null,
            "publications": [],
            "stopped": {"state": "proven"},
            "executions": [{"execid": 3, "status": "unknown"}],
            "hosted": [{
                "request": 4,
                "agent": "primary",
                "binding": "repo",
                "outcome": "refused",
                "reason": "admission_closed",
            }],
            "services": [{
                "call": 2,
                "service": "tracker",
                "method": "file-issue",
                "agent": "primary",
                "outcome": "unknown",
                "category": null,
                "reason": "closed",
            }],
            "bindings": {
                "names": ["repo"],
                "group_empty": true,
                "killed": false,
                "survivors": [],
                "exited": null,
            },
            "requests": [{"request": 7, "child": "c1", "channel": "fizz", "outcome": "closed"}],
            "channels": [{
                "channel": "inbox",
                "holder": "c2",
                "unread": ["m-2"],
                "sends": [{
                    "item": 9,
                    "agent": "c2",
                    "outcome": "uncertain",
                    "reason": "the session ended first",
                }],
                "unacknowledged": ["m-1"],
                "requests": [{
                    "request": 8,
                    "direction": "inbound",
                    "item": "q-1",
                    "end": "closed",
                    "acknowledged": false,
                }],
                "uncertain": [{
                    "item": 10,
                    "agent": "c2",
                    "outcome": "accepted",
                    "reason": null,
                    "reference": "row-3",
                }],
            }],
            "mcp_services": [{
                "service": "gh",
                "placement": "sidecar",
                "outcome": "ready",
                "how": "stopped",
                "proven": true,
            }],
            "mcp_uncertain": [{
                "call": 5,
                "service": "gh",
                "tool": "create-issue",
                "agent": "primary",
                "failure": "transport",
                "reason": null,
            }],
            "verdict": "stopped_with_unknown",
        })
    );
    let received = serde_json::to_value(case("hosted.received")).expect("encodes");
    assert_eq!(received["operation"], json!("callattr"));
    assert_eq!(received["by"], json!("binding"));
    assert_eq!(
        received["keywords"],
        json!({"author": "<git.util.Actor #9>"})
    );
    let ended = serde_json::to_value(case("hosted.ended")).expect("encodes");
    assert_eq!(ended["outcome"], json!("raised"));
    assert_eq!(ended["duration"], json!(0.25), "seconds, as a number");
    let refused = serde_json::to_value(case("binding.refused")).expect("encodes");
    assert_eq!(
        refused,
        json!({
            "binding": "repo",
            "declared_in": "/repo/.agents/outrig/config.toml",
            "reason": "the operator did not approve its declaration",
        })
    );
    let state = serde_json::to_value(case("session.state")).expect("encodes");
    assert_eq!(state, json!({"state": "round_running"}));
    let released = serde_json::to_value(case("agent.instance.released")).expect("encodes");
    assert_eq!(released["how"], json!("async_with"));
    let started = serde_json::to_value(case("exec.wait.started")).expect("encodes");
    assert_eq!(
        started["on"],
        json!([{"kind": "task", "name": "ci_run", "code": "to_thread", "call": "time.sleep(3)"}])
    );
    assert_eq!(started["return_when"], json!("FIRST_COMPLETED"));
    assert_eq!(started["timeout"], json!(1.5), "seconds, as a number");
    assert_eq!(started["elapsed"], json!(1.0));
    let ended = serde_json::to_value(case("exec.wait.ended")).expect("encodes");
    assert_eq!(ended["how"], json!("message"));
    assert_eq!(
        ended["done"][0],
        json!({
            "kind": "call", "id": 7, "function": "pkg.review_section",
            "child": "c1", "name": "reviewer",
        })
    );
    assert_eq!(ended["duration"], json!(2.5));
}

/// The id a record is given is its place in the file, whichever task emitted
/// it: numbering and buffering are one step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ids_are_the_files_order_whoever_emits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = opened(dir.path()).await;
    let tasks: Vec<_> = (0..8)
        .map(|task| {
            let events = events.clone();
            tokio::spawn(async move {
                for n in 0..200 {
                    events.emit(diagnostic(format!("{task}-{n}")));
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.expect("emitted");
    }
    events.close().await.expect("nothing lost");

    let ids: Vec<u64> = recorded(dir.path())
        .iter()
        .map(|record| {
            record["id"]
                .as_str()
                .expect("a string")
                .parse()
                .expect("decimal")
        })
        .collect();
    assert_eq!(ids, (1..=1600).collect::<Vec<_>>());
}

/// #639: the public recording path must use the sink's checked open, not follow a
/// planted symlink or start a writer for a FIFO (even with its read end open).
#[tokio::test]
async fn recording_refuses_symlinks_and_fifos() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(EVENTS_LOG);
    let target = dir.path().join("target");
    std::fs::write(&target, b"").unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(
        StreamBuilder::default()
            .record(dir.path(), TEST_SOURCE.into())
            .await
            .is_err()
    );
    assert!(std::fs::read(&target).unwrap().is_empty());
    std::fs::remove_file(&path).unwrap();
    nix::unistd::mkfifo(
        &path,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    let _reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&path)
        .unwrap();
    let error = StreamBuilder::default()
        .record(dir.path(), TEST_SOURCE.into())
        .await
        .expect_err("a FIFO is not a recording")
        .to_string();
    assert!(error.contains("not a regular file"), "{error}");
}

/// A log that already holds a recording is refused, and kept: a second
/// recording in it would repeat the first's `source` and ids, and a reader
/// that deduplicates by them would drop it. Empty, it is taken.
#[tokio::test]
async fn a_log_that_holds_a_recording_is_refused_and_kept() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = opened(dir.path()).await;
    first.emit(Payload::AgentStopped {});
    first.close().await.expect("nothing lost");
    released(dir.path()).await;
    let path = dir.path().join(EVENTS_LOG);
    let before = std::fs::read(&path).expect("the first recording");

    let refused = StreamBuilder::default()
        .record(dir.path(), TEST_SOURCE.to_string())
        .await
        .expect_err("a second recording is refused")
        .to_string();
    assert!(refused.contains("already holds a recording"), "{refused}");
    assert_eq!(
        std::fs::read(&path).expect("read"),
        before,
        "and the first is kept"
    );

    let empty = tempfile::tempdir().expect("tempdir");
    std::fs::write(empty.path().join(EVENTS_LOG), b"").expect("an empty log");
    opened(empty.path())
        .await
        .close()
        .await
        .expect("an empty log is taken");
}

/// A log nobody should read but its owner is made that way, whatever the umask,
/// and whatever mode a file already there had.
#[tokio::test]
async fn the_log_is_its_owners_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = opened(dir.path()).await;
    events.close().await.expect("nothing lost");
    let mode = |path: &Path| std::fs::metadata(path).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode(&dir.path().join(EVENTS_LOG)), 0o600);

    let other = tempfile::tempdir().expect("tempdir");
    let path = other.path().join(EVENTS_LOG);
    std::fs::write(&path, b"").expect("create");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    opened(other.path())
        .await
        .close()
        .await
        .expect("nothing lost");
    assert_eq!(mode(&path), 0o600, "an earlier file is narrowed");
}

/// Recording does not change what it records, so nothing that emits waits:
/// the log's backpressure stops at its own subscription. A writer whose file
/// has stopped taking anything leaves events waiting there, and those that
/// overflow it are a counted gap -- the session never waits. A close is
/// bounded by its deadline, reporting -- as agent events, not network ones --
/// everything the file did not get.
#[tokio::test(start_paused = true)]
async fn a_stalled_writer_loses_a_counted_gap_and_close_counts_what_it_lost() {
    // A writer that never takes anything off its queue.
    let (records, queue) = mpsc::channel(line_sink::QUEUE);
    let sink = LineSink::queuing_to(
        records,
        Some(tokio::spawn(std::future::pending())),
        &EVENT_LABELS,
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let mut stream = StreamBuilder::default();
    stream.record_over(sink, dir.path().join(EVENTS_LOG), TEST_SOURCE.to_string());
    let events = stream.build();

    // The writer takes events until its file holds all it has room for.
    for n in 0..line_sink::QUEUE {
        events.emit(diagnostic(n));
    }
    while queue.len() < line_sink::QUEUE {
        tokio::task::yield_now().await;
    }
    // Then its subscription fills, and overflows.
    let over = 10;
    let started = tokio::time::Instant::now();
    for n in 0..DEFAULT_CAPACITY + over {
        events.emit(diagnostic(n));
    }
    // Emitting still never waits.
    events.emit(Payload::AgentStopped {});
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "nothing emitting waited for the writer"
    );
    let emitted = line_sink::QUEUE + DEFAULT_CAPACITY + over + 1;

    let started = tokio::time::Instant::now();
    let lost = events.close().await.expect_err("nothing was written");
    assert_eq!(
        started.elapsed(),
        line_sink::SHUTDOWN_GRACE,
        "bounded by its deadline"
    );
    assert_eq!(
        lost.records, emitted as u64,
        "every one: those the sink held, those its subscription held, and the gap"
    );
    assert!(
        lost.integrity.is_some(),
        "a writer stopped mid-write: {lost}"
    );
    assert!(lost.first.contains("behind"), "the first lost: {lost}");
    let text = lost.to_string();
    assert!(
        text.starts_with(&format!("{emitted} agent event(s)")),
        "{text}"
    );
    assert!(!text.contains("network"), "{text}");

    // Closed means closed: nothing after it is recorded, or counted.
    events.emit(Payload::AgentStopped {});
    assert!(
        events.close().await.is_ok(),
        "and a second close has nothing to say"
    );
}

/// The last handle dropped without a close still finishes the file, in the
/// background.
#[tokio::test]
async fn a_log_dropped_without_a_close_is_finished_anyway() {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = opened(dir.path()).await;
    events.emit(Payload::AgentStopped {});
    drop(events);
    let path = dir.path().join(EVENTS_LOG);
    let deadline = tokio::time::Instant::now() + line_sink::SHUTDOWN_GRACE;
    while std::fs::read_to_string(&path).map_or(true, |text| text.is_empty()) {
        assert!(tokio::time::Instant::now() < deadline, "never written");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(kinds(&recorded(dir.path())), ["agent.stopped"]);
}

/// Off is nothing at all: no file, and nothing to wait for.
#[tokio::test]
async fn off_records_nothing_and_never_waits() {
    let events = Events::off();
    assert!(!events.is_on());
    events.emit_with(|| panic!("an unobserved payload must not be built"));
    events.emit(Payload::AgentStopped {});
    events.close().await.expect("nothing to lose");
    assert_eq!(events.tally(), Tally::default());
}

/// Every subscriber sees every event, in id order, whichever task published
/// it, and the log beside them holds the same ids.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_subscriber_sees_every_event_in_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut stream = StreamBuilder::default();
    let mut first = stream.subscribe(DEFAULT_CAPACITY);
    let mut second = stream.subscribe(DEFAULT_CAPACITY);
    stream
        .record(dir.path(), TEST_SOURCE.to_string())
        .await
        .expect("open the log");
    let events = stream.build();
    let tasks: Vec<_> = (0..8)
        .map(|task| {
            let events = events.clone();
            tokio::spawn(async move {
                for n in 0..200 {
                    events.emit(diagnostic(format!("{task}-{n}")));
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.expect("emitted");
    }
    events.close().await.expect("nothing lost");
    for subscription in [&mut first, &mut second] {
        let mut ids = Vec::new();
        while let Some(received) = subscription.recv().await {
            match received {
                Received::Event(event) => ids.push(event.id),
                Received::Missed(n) => panic!("missed {n}"),
            }
        }
        assert_eq!(ids, (1..=1600).collect::<Vec<_>>());
    }
    let logged: Vec<u64> = recorded(dir.path())
        .iter()
        .map(|record| {
            record["id"]
                .as_str()
                .expect("an id")
                .parse()
                .expect("decimal")
        })
        .collect();
    assert_eq!(logged, (1..=1600).collect::<Vec<_>>());
    assert_eq!(
        events.tally(),
        Tally {
            last: 1600,
            missed: vec![0, 0]
        }
    );
}

/// A subscriber that falls behind loses its oldest events, never slowing the
/// stream, and is told how many before the next one it gets -- whose id is
/// that many past the last it saw. What it lost is counted whether it reads or
/// not.
#[tokio::test]
async fn a_subscriber_that_falls_behind_is_told_what_it_missed() {
    let mut stream = StreamBuilder::default();
    let mut slow = stream.subscribe(4);
    let silent = stream.subscribe(2);
    let events = stream.build();
    for n in 0..10 {
        events.emit(diagnostic(n));
    }
    assert!(matches!(slow.try_recv(), Ok(Received::Missed(6))));
    let mut ids = Vec::new();
    while let Ok(Received::Event(event)) = slow.try_recv() {
        ids.push(event.id);
    }
    assert_eq!(ids, [7, 8, 9, 10]);
    assert!(matches!(slow.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!((slow.missed(), silent.missed()), (6, 8));
    assert_eq!(events.tally().missed, [6, 8]);

    events.close().await.expect("nothing to lose");
    assert!(matches!(slow.try_recv(), Err(TryRecvError::Closed)));
    assert!(slow.recv().await.is_none());
}

/// The event that ends the stream is the last every subscriber sees, however
/// many others are being published at the same moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_closing_event_is_the_last_of_the_stream() {
    let mut stream = StreamBuilder::default();
    let mut subscription = stream.subscribe(100_000);
    let events = stream.build();
    let emitting = {
        let events = events.clone();
        tokio::spawn(async move {
            for n in 0..20_000 {
                events.emit(diagnostic(n));
            }
        })
    };
    tokio::task::yield_now().await;
    events
        .close_after(Payload::AgentStopped {})
        .await
        .expect("nothing to lose");
    emitting.await.expect("emitted");
    let mut last = None;
    while let Some(received) = subscription.recv().await {
        if let Received::Event(event) = received {
            last = Some(event.kind());
        }
    }
    assert_eq!(last, Some("agent.stopped"));
}

/// A stream given up before it was built -- a session that failed to start --
/// ends its subscriptions.
#[tokio::test]
async fn an_unbuilt_stream_ends_its_subscriptions() {
    let mut stream = StreamBuilder::default();
    let mut subscription = stream.subscribe(4);
    drop(stream);
    assert!(subscription.recv().await.is_none());
}

/// Old records lack a thread call; new records carry it even for named tasks.
#[test]
fn awaited_tasks_from_older_logs_have_no_call() {
    let task: crate::harness::event::Awaited =
        serde_json::from_value(json!({"kind": "task", "name": "Task-7", "code": "to_thread"}))
            .expect("older task entry");
    assert_eq!(
        serde_json::to_value(task).unwrap()["call"],
        serde_json::Value::Null
    );
}

/// Same-audience readers share a projection, but never their queues or loss counts.
#[tokio::test]
async fn projections_are_shared_by_audience_and_losses_belong_to_each_queue() {
    let dir = tempfile::tempdir().unwrap();
    let mut stream = StreamBuilder::default();
    let mut first = stream.subscribe(8);
    let mut second = stream.subscribe(2);
    let mut operator = stream.subscribe_with(SubscriptionOptions {
        audience: Audience::Operator,
        capacity: 8,
        ..Default::default()
    });
    stream.record(dir.path(), SOURCE.into()).await.unwrap();
    let events = stream.build();
    let trace = "https://user:TOKEN@host/repo";
    let raised = || Payload::HostedEnded {
        request: RequestId::new(1),
        agent: "primary".into(),
        binding: "fx".into(),
        outcome: HostedOutcome::Raised,
        reason: None,
        detail: None,
        exception: Some("FixtureError".into()),
        traceback: Some(trace.into()),
        interrupted: false,
        duration: Duration::ZERO,
    };
    events.emit(raised());
    fn take(subscription: &mut Subscription) -> Arc<Event> {
        match subscription.try_recv().unwrap() {
            Received::Event(event) => event,
            other => panic!("expected an event, got {other:?}"),
        }
    }
    let a = take(&mut first);
    let b = take(&mut second);
    let op = take(&mut operator);
    assert!(Arc::ptr_eq(&a, &b));
    assert!(!Arc::ptr_eq(&a, &op));
    assert_eq!((a.id, a.time, &a.subject), (op.id, op.time, &op.subject));
    assert_eq!(a.redacted, ["traceback"]);
    assert!(op.redacted.is_empty());
    let record = serde_json::to_value(Record::of(&a, SOURCE)).unwrap();
    assert_eq!(record["data"]["traceback"], Value::Null);
    assert_eq!(record["data"]["redacted"], json!(["traceback"]));
    assert!(record.get("redacted").is_none());
    for _ in 0..4 {
        events.emit(raised());
    }
    assert!(matches!(second.try_recv(), Ok(Received::Missed(2))));
    assert_eq!(events.tally().missed, [0, 2, 0]);
    assert!(matches!(first.try_recv(), Ok(Received::Event(_))));
    assert!(matches!(operator.try_recv(), Ok(Received::Event(_))));
    events.close().await.unwrap();
    for record in recorded(dir.path()) {
        assert_eq!(record["data"]["traceback"], trace);
        assert!(record["data"].get("redacted").is_none());
    }
}

#[tokio::test]
async fn a_kind_filter_counts_only_events_the_reader_asked_for() {
    let mut stream = StreamBuilder::default();
    let mut submissions = stream.subscribe_with(SubscriptionOptions {
        capacity: 1,
        kinds: Some(vec!["exec.submitted".into()]),
        ..Default::default()
    });
    let mut none = stream.subscribe_with(SubscriptionOptions {
        capacity: 1,
        kinds: Some(Vec::new()),
        ..Default::default()
    });
    let events = stream.build();
    for n in 1..=5 {
        events.emit(Payload::ExecSubmitted {
            execid: execid(n),
            source: "pass".into(),
            call: None,
        });
        for _ in 0..100 {
            events.emit(diagnostic("not requested"));
        }
        let Some(Received::Event(event)) = submissions.recv().await else {
            panic!("no miss")
        };
        assert_eq!(event.kind(), "exec.submitted");
        assert_eq!(event.id, (n - 1) * 101 + 1);
    }
    assert_eq!(events.tally().missed, [0, 0]);
    events.close().await.unwrap();
    assert!(submissions.recv().await.is_none());
    assert!(none.recv().await.is_none());
}

#[test]
fn subscription_options_default_to_all_embedder_events() {
    let options = SubscriptionOptions::default();
    assert_eq!(options.capacity, DEFAULT_CAPACITY);
    assert_eq!(options.audience, Audience::Embedder);
    assert!(options.kinds.is_none());
}

#[test]
#[should_panic(expected = "a subscription holds at least one event")]
fn subscription_options_refuse_zero_capacity() {
    StreamBuilder::default().subscribe_with(SubscriptionOptions {
        capacity: 0,
        ..Default::default()
    });
}
