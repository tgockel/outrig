# Launch lowering should not require podman in its unit test

## Problem

`cargo test -p outrig-cli --lib the_launch_leaves_mcp_servers_to_the_session`
fails in a podman-less environment while expecting to lower a launch without touching podman.
It calls `podman image exists docker.io/library/alpine:latest` and gets a spawn/ENOENT error.

Reproduced unchanged at `6a7e860d` in a temporary detached worktree, independently of the
continuation-cut changes. The worktree was removed after comparison.

## Goal

Make the lowering-only test deterministic without weakening actual launch-time image checks.

## Acceptance

- The named unit test passes with no podman executable on PATH.
- Real startup still performs the image/label checks its launch path requires.
- The CLI's MCP declarations remain owned by the session rather than duplicated by the CLI.
