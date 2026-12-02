# One way to wait out a dropped child's graceful stop

The 0.2.4 merge left two mechanisms side by side in `crates/outrig/src/process.rs`, both
answering "a caller about to exit must not let the runtime's shutdown kill a child that was
asked to stop":

- This line's: `Owned::drop` hands its reap a `Debt` (`supervise.rs`), which an
  `Abandonable`, or the engine's wait for a stopped start, waits on until the child is gone,
  and which reports a stop that ran out its grace as not proven. `run` and `run-new` race
  their image steps through `Signals::race_settled` on it.
- 0.2.4's: the same drop pushes its reap's `JoinHandle` onto the task-local `GRACEFUL_REAPS`
  when one is in scope, and `with_graceful_cleanup` (public as
  `image::with_build_cleanup`) awaits every one before returning. `outrig build` wraps its
  work in it (#990).

Each drop now feeds both. They do not conflict, but a reader has two answers to one
question, and the task-local one cannot say that a stop was cut short.

Decide whether `outrig build` can wait through an `Abandonable` the way `run` does, and if
so retire `GRACEFUL_REAPS` and `with_build_cleanup` (a public item: a minor-version change).
If the task-local scope is the better fit for `build`, say why in `process.rs`'s module docs
instead, which describe both today.
