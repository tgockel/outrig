# Rootless resource backend proof (#1172)

This is an opt-in experiment, **not resource support in ordinary OutRig launches**. It uses a real
`SessionBuilder` session and entrypoint MCP sidecar, but a deliberately tiny filesystem: one pinned
fixture directory, one source generation and one added entry. It does not implement source admission,
a union, production recovery, audit, or the resource API. Never point it at real source data.

## Run

Prerequisites: local rootless Linux Podman, a usable host `/dev/fuse`, subordinate UID/GID mappings,
and host Python **3.12 or newer** with `os.setns`, pidfds and `signal.pidfd_send_signal`. The daemon
and namespace helpers run on the host, not in the session. Neither consumer gets `/dev/fuse` or
extra capabilities. AppArmor and SELinux enforcement must not be disabled to run this test.

From the checkout:

```sh
cargo build -p outrig-cli --features resource-proof
podman pull docker.io/library/python:3.13-alpine
podman build --pull=never -t localhost/outrig-resource-proof-reader:1 scripts/resource-proof
python3 scripts/resource-proof/probe.py --run \
  --outrig "$PWD/target/debug/outrig" --output /tmp/outrig-resource-proof-run
python3 scripts/resource-proof/faults.py --run \
  --outrig "$PWD/target/debug/outrig" --output /tmp/outrig-resource-proof-faults
```

Both output directories must be new. Keep them outside any consumer-visible tree, in a
whitespace/backslash-free path. The probe creates them mode 0700 and retains evidence and logs.
Images are explicit prerequisites: the probe never pulls, builds, or removes them. `--image` and
`--sidecar-image` override the defaults; the latter must carry the fixture's `USER 1234:1234` and MCP
entrypoint. `state.json` records image identities and Podman/host versions. For an exact rerun, use
its base-image digest instead of the tag when pulling and building (`--build-arg BASE=...`).

`--run` is mandatory. Once started, an unmet prerequisite or failed assertion is an error, not a
skip. `--case owner`, `other-kill`, or `other-eof` selects one case. The owner-only case records a
specific OCI permission denial if the runtime cannot prepare its bind; that is a **negative result**,
not a successful keep-id read. The two `allow_other` cases must pass all positive assertions.

Pure checks, requiring neither Podman nor FUSE:

```sh
python3 scripts/resource-proof/test_probe.py
cargo test -p outrig-cli --features resource-proof --lib resource_proof
cargo test -p outrig-cli --features resource-proof --test resource_proof_start
```

## What is measured

- Podman's shared mount namespace exists before the FUSE mount. Its identity must match the actual
  daemon's, and recovery must find that same namespace. No namespace reset or propagation change.
- The daemon calls `mount(2)` under `podman unshare`, with `ro,nosuid,nodev,noexec` and
  `default_permissions`, once without and twice with `allow_other`. Effective mountinfo is recorded.
  Its `PATH=/nonexistent`; it never invokes a mount helper or reads `fuse.conf`.
- A real keep-id session and an entrypoint sidecar with an image-defined user bind the mount.
  Container inspections, effective credentials and access outcomes are recorded. No security options
  are relaxed. A source file owned by mapped UID/GID 1 still reports the keep-id session's IDs.
- All daemon capability sets are empty and no-new-privileges is set before serving. A mode-000
  backing file cannot be read. An already-open direct-I/O descriptor sees a later host edit.
- Entry/attribute TTLs are zero; ENOENT replies create no retained negative entries. A previously
  absent entry appears after addition. Fresh directory iterations reflect addition and revocation.
  The toy filesystem also rejects a directory handle from an older catalog revision.
- Shared `mmap` is refused. A child faults a private mapping **before** revocation. Revocation marks
  the source dead, invalidates its inodes outside the catalog lock, then acknowledges. `pread` on
  the old descriptor fails with `ESTALE`; the mapping child dies of `SIGBUS`, checked by `waitpid`,
  not inferred from Podman's wrapper exit code. It re-faults immediately before revocation, and
  the first filesystem access after acknowledgment is through the mapping, before any descriptor
  read or lookup could evict a page. Core dumps are disabled in that child.
- Host `statvfs` and listing succeed on the empty underlying directory both alive and dead. A fresh
  single-threaded helper enters the daemon's pinned user and mount namespaces, in that order, and
  reads a health inode. After daemon death it gets `ENOTCONN` while Podman still reports the consumer
  running. This is the same namespace-entry order as `crates/outrig/src/nsfork.rs`.
- One live-consumer case kills the actual daemon via pidfd. The other closes its private stdin
  lifetime channel. Both retain the dead mount until the consumers stop and cleanup unmounts it.

## Crate and launcher decision

The proof pins **`fuser = "=0.23.0"`**, without default features, in the CLI's optional
`resource-proof` feature. It uses **`Session::from_fd`**, never `Session::new`, `spawn_mount2`, or a
mount-owning background session. The daemon opens `/dev/fuse` and mounts directly; `from_fd` owns
only the connection. Its internal mount field is empty, so dropping it cannot unmount our mount.
The actual death and lifetime-EOF tests verify that a dead mount remains.

The alternative inspected was **`fuse3 0.10.0`**. Its public `MountHandle::drop` schedules an unmount,
and its public session API has no equivalent fd-only constructor. Avoiding its destructor with a
leaked handle would make teardown depend on an exception to the ownership model. We instead use
fuser's explicit fd-only boundary, synchronous invalidation notifications, and zero-TTL/direct-I/O
interfaces. fuser's rapid 0.x churn and closed contribution policy remain maintenance risks: this
exact-version pin is deliberate, and upgrading requires rerunning the proof and reviewing the
fd-only session and notification paths. This is not a recommendation to use its background mount API.

There is **no separately installed daemon binary**. A proof-enabled `outrig` has two private entry
points, `__resource-proof-daemon` and `__resource-proof-session`, dispatched before ordinary CLI
initialization. The latter is only the real-session test driver. No normal command launches either.

The production library design still requires an embedder-supplied, trusted, compatible **host
launcher/executable**; never discover `current_exe` or an executable in an agent-controlled cwd.
The CLI can supply its own absolute executable. The proof exercises that contract, not a new public
library API: the runner supplies `--outrig`, launches it through `podman unshare`, and communicates
only over inherited stdin/stdout pipes. JSON-line frames are bounded to 4096 bytes and carry protocol
version 1 and a fresh 32-hex session nonce. Both ends check them. A `hello` identifies the actual
PID; the supervisor pins it and both namespaces before authorizing `mount`. Readiness is a second
reply, not an assumption that the Podman wrapper started. The session helper separately requires
an `await-start` argv marker and a version/nonce-checked `start` frame before creating its runtime or
starting `SessionBuilder`. The marker makes older proof binaries reject the invocation instead of
starting without authorization. Neither pipe is mounted in a consumer.
The runner applies 30-second operation budgets and a 180-second session-start budget. This toy wire
is not the production bounded catalog/descriptor-transfer protocol.

## Failure, cancellation, and recovery

Each case journals its nonce, mountpoint and planned session identity **before launch**. Process
records include PID, boot ID and start time; live supervision uses pidfds, not a wrapper's PID.
The supervisor durably saves the session creator's identity before sending its `start` authorization.
A creator whose parent dies between spawn and that save has received no grant: on EOF it exits
without starting anything, even if it only runs after recovery has finished. Knowing the planned
container names alone would not prevent a delayed creator from overtaking recovery.
Cleanup closes lifetime pipes, waits for owners to unwind, and uses identity-checked termination
where needed. It removes only the nonce-named primary and MCP sidecar with the expected session
label. It unmounts only the matching FUSE source in the recorded Podman namespace, after stopping
those consumers. No wildcard removal, lazy unmount, global Podman reset, or host configuration edit.

`faults.py` exercises an exception, SIGTERM, and SIGKILL at each named stage, including session
startup and the spawn-to-journal window (`session-spawned`). In the latter SIGKILL case it stops the
unrecorded creator, kills the supervisor, and recovers while that creator is still alive. Resuming
it must consume pre-authorization EOF without creating logs or containers. The executable tests also
use a fake engine to detect any attempted engine work before valid authorization.

Use `faults.py --stage session-spawned` with the usual `--run`, `--outrig` and `--output` arguments
to run just the spawn-to-journal regression's three fault cases.

SIGKILL cases run explicit journal recovery; every case must end clean. `--pause-after` and
`--fail-after` are fault-driver switches, not recovery shortcuts. A second termination signal cannot
interrupt the cleanup handler.

SIGKILL cannot run a cleanup handler. The private journal remains; recover it explicitly:

```sh
python3 scripts/resource-proof/probe.py --recover /tmp/outrig-resource-proof-run
```

Recovery accepts only version-2 journals. Version 1 predates the authorization barrier and cannot
establish that an unrecorded creator will not start later; do not edit the version to bypass this
check. Inspect and stop old creators before manually cleaning up an old run.

Recovery refuses a live supervisor, another owner, a changed namespace, or mismatched container or
mount identity. A cleanup error is nonzero and retains the journal. Do not delete the directory or
use its mount for unrelated consumers until recovery succeeds. The fixtures and evidence are left
on disk even after successful cleanup; this is not OutRig's production recovery registry.

## Evidence and remaining gate

See [the design's local proof record](../../doc/concepts/resources.md#local-custom-backend-proof)
for versions, observed mount options, results, and limits. Local success is not final #1172
acceptance: the Ubuntu 24.04 / Podman 4.9.3 AppArmor-restricted run is still required. Enforced
SELinux is untested and not yet an accepted backend configuration. Neither restriction may be
worked around by changing host policy or the consumer's capabilities.
