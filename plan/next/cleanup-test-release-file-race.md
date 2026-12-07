# Wait for the unrelated cleanup fixture to observe its release

## Context

`crates/outrig/src/supervise.rs`'s
`an_owner_waits_for_the_cleanup_its_drop_started_and_no_other` test starts an unrelated shell
cleanup that polls a temporary `release` file every 50 ms. At the end it creates that file and
immediately drops the temporary directory. The shell can miss the short-lived file and loop
forever after the test process exits. Repeated full-suite runs left such orphaned loops;
their temporary directories were already gone. The known test-owned loops were stopped.

## Goal

Keep the test's assertion that an owner does not wait for unrelated cleanup, without leaking
that unrelated fixture after the assertions are made.

## Deliverables

Publish release, then await an explicit completion signal from the unrelated cleanup before
removing its directory. Do not make the owner-specific wait include that cleanup or weaken its
existing assertions.

## Acceptance

Run the test repeatedly and verify that no polling shell or sleep child survives its completion.
