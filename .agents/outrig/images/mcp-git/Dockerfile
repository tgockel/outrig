FROM docker.io/library/python:3.13-slim

# The SDK is pinned beside the server so that a rebuild makes the image this describes, and the
# two move together: mcp-server-git 2026.12.18 takes any `mcp>=2.3,<3`. An older one declared
# `mcp>=1.0.0`, and an unpinned install crashed on its first request once mcp 2.0.0 was out.
# The `test` turns a moved install path into a build failure rather than a session-start one.
RUN pip install --no-cache-dir mcp-server-git==2026.12.18 mcp==2.4.0 \
 && test -x /usr/local/bin/mcp-server-git

# `outrig-enter` opens the ENTRYPOINT program before joining the primary's mount namespace
# and refuses anything that is not an ELF64 binary, so the console script cannot be named
# directly -- its `#!` line would resolve against the primary's rootfs. Name the interpreter
# and hand it the same script. No `git` binary is installed here on purpose: the server runs
# in the primary's mount namespace, which has one.
ENTRYPOINT ["/usr/local/bin/python3", "/usr/local/bin/mcp-server-git"]
