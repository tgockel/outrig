# Protect CLI checkpoints when the session directory is writable by the agent

`run-new --session-dir` may place the session directory inside the writable workspace mount.
The CLI's continuation adapter writes `continuation/` beneath it. Checkpoint digests detect a
changed package before publication, but do not prevent an agent with write access to that host
path from modifying or deleting a previously acknowledged checkpoint later. Stage/rename/fsync
cannot by themselves give preservation in that layout. The current CLI conservatively refuses
staging when its session directory overlaps an agent-mounted path; this follow-up evaluates how
to support such a layout safely without weakening that refusal.

Evaluate a host-only checkpoint location with a session-directory link, a read-only submount, or
refusing checkpoint publication when its directory overlaps a writable container mount. Test a
container that tries to mutate a staged and a published checkpoint through the workspace, and
ensure a saved identity remains recoverable after the agent's attempted change. Preserve the
existing explicit `--session-dir` behavior where no continuation is requested if possible.
