# Protect the primary-view sidecar helper and its parent paths

## Context

The fallback-root and event-log checks from #639 are implemented. The shared temporary root is
created privately and checked before use; log opens reject symlinks, non-regular files, and
foreign-owned files. The remaining work concerns configured roots and caller-supplied directories.

Review of #289 found the same parent-path problem also lets another local user replace
`outrig-enter` before a primary-view sidecar binds it, choosing an executable that can access
the primary's filesystem. That issue predates the pause helper and belongs to this root/storage
hardening work, including configured roots and caller-supplied library session directories.

## Shape

- Materialize `outrig-enter` without following an existing path, and protect the full parent
  chain from replacement until the engine has bound the executable. Preserve caller-owned
  paths on refusal or cleanup.

## Acceptance

- Attacker-owned roots, swapped session directories, symlinked helpers, and shared-group umasks
  cannot choose a primary-view sidecar's executable. Legitimate private roots keep working.
