# A failed task enumeration is not empty work

## Context

`Kernel.tasks` in `_interpreter.py` catches an exception from task enumeration, logs it and
answers `names=[]`, `more=0`. A custom task whose `get_name` or `done` raises therefore makes
`Session::assess` and a round's `still_running` report verified empty work, not unavailable.
This predates the assessment API; changing the interpreter's `tasks` reply and every caller is
separate from assessing interruption cost.

## Goal

Report task-enumeration failure as an error, never as an empty task list.

## Acceptance

- A task subclass with a raising `get_name` or `done` produces an unavailable assessment fact,
  and the round's ending says it could not tell what remains.
- Normal tasks still list their names, ordered and bounded as before.
- Use `asyncio.Task`'s base methods to avoid invoking overridden methods where possible, and
  retain an explicit error path for any remaining failure.
