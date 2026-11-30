# Thinking an endpoint binds to its context, after an attach

## Context

rig replays a reply's provider items to the model that wrote it only when the reply's `origin`
names that model, and, for a model that binds its items to the request's context -- the Claude
models rig's catalog marks `binds_context` -- only under the same context fingerprint of the
system prompt and tools, unless the request asks for `drop_block`
(`rig-core-0.45.0/src/operation/completion.rs:149`). OutRig asks for `drop_block` on every call,
until an endpoint refuses it (`failover.rs`, `unbind`). A conversation attached in a new session
(`0003-58`) keeps each reply's fingerprint, but the new session's system prompt can differ -- its
orientation names its own skills, channels and facilities -- so for an endpoint that refused
`drop_block`, rig would judge the attached thinking another model's and send it as the model's own
text, which `Target::judge` does not foresee: it compares the style, the model identifier and
rig's provider name, not the context.

## Shape

- Judge an attached reply's thinking left out (`stale`, or a reason of its own) toward a candidate
  that does not take `drop_block`, when its fingerprint is not the new request's; or carry the
  fingerprint into the judgement for every candidate that binds context.
- Measure first: whether any gateway in use refuses `drop_block` and binds context.

## Acceptance

- An attached conversation holding Anthropic's signed thinking, sent through an endpoint that
  refuses `drop_block`, under a different system prompt: the thinking is not on the wire, as
  text or otherwise, and `model.call` names it in `left_out`.
