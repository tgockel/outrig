# A versioned selection strategy at the view seam

## Shipped

One selector. The view is chosen as `history.md` describes -- the first rounds, the recent
rounds and the promotions, filled against the token budget in a fixed priority order -- and is
assembled for each candidate by `View for History` in `failover.rs`. The round hook commits
what the call answers and clears rig's history through `RequestPatch.history`; the chain then
assembles each candidate's view. The selector has no name and no version, and it is not separable
from the code that owns the store, the round and the per-call manifest. An experiment that wants a
different selection edits that code.

## Alternative

The selection step becomes a strategy with a name and a version, applied at the seam that already
exists: the store hands the strategy the canonical turns, the budget and the promotions, and the
strategy returns the ordered list of turn ids the call carries. Everything around it is unchanged.
The store stays append-only and host-authoritative, a call and its result stay paired in one
turn, effect ownership stays with the round, usage accounting stays as it is, and the per-call
manifest records the strategy's name and version beside the ids it chose. The shipped window is
the first strategy. Retained blocks sit outside what a selector chooses: the registry guarantees
the current producer state, reserves its room before optional turns, and records each instance
with the prompt that carried it. An active-intent record would be a producer, not a selector.

The seam is narrow on purpose. General scheduler plugins and a second public action front end are
not part of it.

The shipped selector is not stateless: a full view is cut in steps, and each later call is sent
what the cut kept and every turn since (#666), so a provider's prompt cache can match it. A
strategy that chose from the turns alone would change the front of every request again. So the
store hands a strategy its previous choice beside the turns, or the cut stays outside the
strategy and a strategy only fills a cut.

## Evaluation

Swap selectors in experiments and compare their outcomes on the same tasks; the long-task trials
in `active-intent-record.md` are the first use. The seam is adequate if an alternative selector
is written without touching the store, the round, effect ownership or accounting, and if the
manifest of every call says which selector chose its contents. If the first alternative needs a
change outside the seam, the seam is in the wrong place.

## When

When an experiment needs a second turn selector. An intent record can use retained blocks
without changing selection; a seam with one implementation adds a name and no capability.
