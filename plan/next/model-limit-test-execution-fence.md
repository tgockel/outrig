# Fence the owned-agent model-limit fixture at execution completion

## Status and scope

User-reported, pre-existing test-fixture race. This follow-up is separate from restored-channel
result lifecycle fixes. Do not change production model-request counters or general test helpers
as part of that work.

## Problem

`crates/outrig/src/agent/owned_tests.rs::the_program_lifts_its_instances_model_request_limit`
assumes that two orientation model requests plus one request answering `x` consume the instance's
three-request allowance before `y` is submitted. However, awaiting the reply to `x` does not mean
the responder's Python execution has finished.

The fixture uses `serving_in(bed, ASKS)`, whose shared `SERVE` loop drains newly pending requests
and waits for answer tasks. The owner can submit `y` immediately after receiving `x`'s reply,
while the third model request's execution is still running. That same execution can receive and
answer `y`, without a fourth model request. The missing expected `AgentLimitReached` is therefore
a fixture synchronization race, not evidence that production accounting is incorrect.

Relevant paths:

- `owned_tests.rs`: `serving_in`, `SERVE`, `ASKS`, and the model-limit test.
- `crates/outrig/src/agent/children_tests.rs`: the `serving` mock responder used by the fixture.

## Proposed work

Use a test-local responder that handles exactly one request per Python execution, or introduce an
explicit fixture fence proving the execution answering `x` has ended before submitting `y`.
An answer-sent flag alone is insufficient: the fence must exclude a subsequent receive in the
same execution. Prefer the one-request-per-execution fixture when it makes that invariant clear.
Do not mask the race with sleeps, retries, changed expected counters, or production accounting
changes. Keep shared draining responders unchanged unless separate tests justify a broader change.

## Acceptance

- Deterministically exercise the former overlap: make `x`'s reply visible before its responder
  execution returns, and show that the fixture cannot consume `y` in that execution.
- Preserve the expected result sequence: `done x`, `limit`, `false`, `done z`, `raised`, `released`.
- Preserve reset/raise event assertions (`limit_after` values 3 and 10).
- Demonstrate the execution boundary through a barrier or request/execution trace, not timing.
- Run the targeted model-limit test with the repaired fixture; no broad suite is required to
  investigate this follow-up.
