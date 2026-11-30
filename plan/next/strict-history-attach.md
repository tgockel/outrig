# An owner may refuse a conversation its agent cannot be sent whole

## Context

`0003-58` attaches a conversation to an agent and leaves out, and records, each part the agent's
model cannot be sent: another model's reasoning, a Responses model's ciphertext from an earlier
session, a part of a kind this OutRig does not know (its fork 6, decided as "omit and record").
`history.imported`'s `omitted` counts them by reason, judged against the agent's first model.
OR-SUS7 allows either omitting or refusing; nothing asks for refusal yet, so `0003-58` built none.

## Shape

- An option where the owner attaches a conversation -- `SessionBuilder::history`,
  `ConstructSpec::history`, `outrig.Agent(..., history=)` -- that refuses the attach, naming each
  part and its reason, when any part would be left out of a call to the agent's first model.
- Whether a later call to another of an alias's models that leaves out more is a failure of the
  strict option is the fork: the attach can judge only the models it knows of then.

## Acceptance

- A conversation holding Anthropic's signed thinking, attached strictly to an agent on a Chat
  Completions model, fails before anything starts, naming the turn, the part and
  `other-provider`; attached to one on the Anthropic model that wrote it, it attaches.
