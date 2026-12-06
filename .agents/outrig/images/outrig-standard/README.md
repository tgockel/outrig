# Repository test image

This image is for running OutRig's own Podman/Buildah e2e tests inside an agent
container. In a fresh outer container with the default 1000:1000 IDs, the full-ID
setup passes the real primary-view test (including ownership and permission
assertions) and the targeted network allow-audit test below. The previous single-ID
setup failed these workloads. Recheck the prerequisites and tests on each host;
these targeted passes are not a claim that the entire workspace suite is green.
They were measured before adding the next-launch permissions described below.

## Host and launch requirements

- Rootless outer Podman with a keep-id mapping that covers container IDs 0..65536
  for both users and groups (normally the host user plus 65536 subordinate IDs).
- Pass `/dev/fuse` and `/dev/net/tun`, add `SYS_ADMIN` and `DAC_READ_SEARCH`, and
  use `unmask = ["ALL"]`. The latter two settings are an approved next-launch
  change, **not yet live-verified**. `DAC_READ_SEARCH` bypasses namespace-local
  file read/search permission checks and admits `open_by_handle_at` through
  Podman's default seccomp profile. `ALL` removes all default masked/read-only
  path restrictions, including the read-only cgroup mount. The host must provide
  a writable delegated cgroup; unmasking alone does not grant delegation.
- The primary opts into `no-new-privileges = false`. Its mapping helpers are
  setuid root **inside the outer container**; they need the default bounded
  `SETUID`/`SETGID` capabilities. This allows privilege acquisition inside the
  primary, not host root. Do not apply this setting globally or to primary-view
  sidecars, whose launcher deliberately drops privileges and sets no-new-privs.
- Dockerfile build args `NESTED_UID` and `NESTED_GID` must match `id -u` and `id -g`
  on the host. Defaults are 1000:1000. Override with, for example,
  `build-args = { NESTED_UID = "1001", NESTED_GID = "1001" }` in the
  `[images.outrig-standard]` table before building.

Subordinate ranges are expressed in **outer-container coordinates**, not host
coordinates. They exclude outer UID/GID 0 and the invoking user's own ID, and
cover all other IDs through 65536. Both subid files identify the user by UID,
even when the primary group has another GID. The image does not create a fixed
login user; OutRig bootstraps it as usual.

## Rebuild, restart, and verify

Rebuild the image and start a **new** agent container. An existing process cannot
clear no-new-privs. Use fresh inner container storage: do not reuse layers unpacked
with `ignore_chown_errors = true` or a Podman pause process holding a single-ID
namespace. Do not reset or delete a user's existing Podman storage to achieve this.

From the primary runtime, not a primary-view shell sidecar (which intentionally
sets no-new-privs), check:

```sh
id
cat /proc/self/uid_map /proc/self/gid_map
grep -E 'NoNewPrivs|CapBnd' /proc/self/status
cat /etc/subuid /etc/subgid
ls -l /usr/bin/newuidmap /usr/bin/newgidmap
podman unshare cat /proc/self/uid_map /proc/self/gid_map
```

`NoNewPrivs` must be 0. Both mapping helpers must be setuid root. The inner
`podman unshare` maps must cover more than one ID. For the default 1000:1000
setup each subid file has `1000:1:999` and `1000:1001:64536`.

Then run the real tests, not just the namespace unit tests:

```sh
cargo test -p outrig-cli --features e2e --test primary_view_e2e -- --nocapture
cargo test -p outrig --features e2e --test network_interceptor \
  curl_http_host_writes_allow_audit_record -- --nocapture
cargo test --workspace --locked --features outrig/e2e,outrig-cli/e2e --no-fail-fast
```

Single-ID mode is not a substitute: squashing image ownership breaks package
installation and root-vs-user permission assertions. Do not skip those assertions
or turn ownership errors back off to make the suite appear green.

## Remaining full-suite blockers

With Podman 5.8.10 on Linux 7.0, `SYS_ADMIN` alone, and `unmask = ["/proc/*"]`,
the full suite found these blockers:

- Stopping a container with a live exec session fails with
  `openByHandleAt failed: operation not permitted`. Podman serializes exec-process
  pidfds with `name_to_handle_at` and reopens them with `open_by_handle_at`; the
  default outer seccomp profile denies the latter without `DAC_READ_SEARCH`.
  This also reproduces with plain `podman run`, `exec -d`, and `stop`.
- Pause/checkpoint tests fail with `cannot pause the container without a cgroup`.
  The primary's `/sys/fs/cgroup` is read-only. These tests require actual writable,
  delegated cgroups, not a process-signal substitute for the container freeze.

The owner approved adding `DAC_READ_SEARCH` and changing unmask to `ALL` in this
repository's primary config. A new launch must verify both paths; the current
container cannot relax its inherited seccomp filter. Neither is fixed by squashing owners or weakening the tests. The targeted passes
above do not exercise all stop/exec and checkpoint paths.
