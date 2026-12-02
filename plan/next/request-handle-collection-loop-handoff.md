# Preserve request-handle collection time across the loop handoff

## Context

`a_dropped_instance_lives_until_it_is_released` can observe the correct instance/request
lifetime but miss `agent.instance.handle.collected` under concurrent test load. The handle's
finalizer schedules `instance.dropped(work)` onto the instance's loop; that callback tests
whether the request is still open when it runs, not when collection happened. A fast reply can
win the handoff. The same test passes when run alone.

Write-intent observation during continuation saves is scoped to the save window rather than
all ordinary execution, avoiding extra telemetry in unrelated request scheduling. The handoff
itself remains worth a deterministic race test independent of capture.

## Goal and acceptance

Record whether the handle was collected while open at collection time, then preserve that fact
across the loop handoff. Add a test that delays the callback until after the request settles and
still records the open-handle collection once, without changing request/instance lifetime.
