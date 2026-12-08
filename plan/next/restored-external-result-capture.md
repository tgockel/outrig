# Capture settled external restoration results without requiring a read first

## Goal

Allow another save or sleep after a resumed external request settles but before the agent
reads `runtime.continuation.restored[id]`. The existing registry conservatively refuses that
cut until the result is observed; it does not silently lose the result.

## Work

- Reconcile the registry's restored-result observation state with the interpreter's bounded
  portable result snapshot. Successful replies already have acceptance-time JSON; failures
  need a corresponding portable outcome record.
- Remove the unobserved-restored-result cut blocker only when the snapshot proves it carries
  that exact holder's result. Preserve release/discard records and backend recovery references.
- Cover repeated save/resume, reply/failure, observation racing the cut, and holder release.
  Update the existing registry tests and the documented conservative refusal together.
