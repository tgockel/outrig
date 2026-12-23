# Keep network enforcement until a failed sidecar has stopped

## Goal

A failed or cancelled sidecar startup must not leave a live container without the
network policy it was launched under.

## Problem

The #491 review found that `SidecarHost::prepare` detaches on readiness failure
before `unwound` confirms the container has stopped. Its MCP-connect failure path
already had the same ordering before #491. If the stop stalls or fails, the image
ENTRYPOINT can continue with unfiltered egress, and `abandoned` retains only the
container, not enforcement.

## Deliverables

- Stop before detaching on readiness and MCP-connect failure.
- Retain or retire the attachment when stopping fails or is cancelled, so cleanup
  ownership keeps enforcement alive until a confirmed stop.
- Audit normal session shutdown for the same detach-before-stop ordering.
- Preserve reported cleanup residue and same-name retry behavior.

## Acceptance

- A filtered sidecar whose startup fails continues to have denied egress while
  its stop is stalled or failing.
- Cancellation during cleanup cannot remove enforcement from a live container.
- A confirmed stop permits attachment cleanup, and later retries work without
  losing audit attribution or teardown obligations.
