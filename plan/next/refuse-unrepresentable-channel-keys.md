# Refuse unrepresentable channel keys without stranding sends

## Context

Continuation review found a pre-existing external-channel problem in the interpreter's JSON
sanitizer: dictionary values are sanitized but keys are retained. A dict-valued channel send
with `{chr(0xd800): 1}` can send an escape that the host's serde JSON parser rejects. Dispatch
then drops the line without settling the send. This exists independently of continuation.

Continuation now uses a shallow envelope with a separately parsed JSON payload and explicitly
refuses unrepresentable strings/keys. Applying that contract to channels needs its own delivery
and backpressure review rather than changing their shared sanitizer incidentally.

## Goal

A channel refuses unrepresentable JSON keys before delivery, or returns an explicit payload
error without leaving a send/request waiting or consuming a delivery slot forever.

## Deliverables

- Validate Unicode keys without silently changing them, including nested keys and dataclasses.
- Preserve send/request refusal and backpressure semantics; nothing is delivered on failure.
- Give malformed separately encoded payloads an error-producing handler, if that framing is used.

## Acceptance

- A dict-valued external channel rejects a lone-surrogate key promptly and names the reason.
- A subsequent valid send succeeds and has the expected unread/delivered counts.
- Request/reply paths and nested keys have equivalent coverage, with no abandoned waiter.
