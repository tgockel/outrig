# Fedora 43 supplies the Podman/Buildah/FUSE stack used by the repository e2e tests.
FROM quay.io/fedora/fedora:43

# --setopt=install_weak_deps=False keeps the engine prerequisites explicit.
# catatonit is needed for OutRig's --init containers; nft is used by its
# network interceptor (the inner engine host is this image, not a target image).
RUN dnf install -y --setopt=install_weak_deps=False \
      bash \
      buildah \
      ca-certificates \
      catatonit \
      coreutils \
      curl \
      findutils \
      fuse-overlayfs \
      gcc \
      gcc-c++ \
      git \
      jq \
      libcap \
      make \
      nftables \
      openssl-devel \
      passt \
      pkgconf-pkg-config \
      podman \
      procps-ng \
      python3 \
      ripgrep \
      slirp4netns \
      shadow-utils \
 && dnf clean all

# Keep the rust:1 image's shared toolchain layout so the shell sidecar can
# find cargo in the primary's PATH, while session builds use /workspace/.cargo.
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain stable

# These are the invoking host user's IDs, not a second user to create in the image.
# OutRig bootstraps that user's passwd entry at launch. Override both build args
# for another host; /etc/subgid, like /etc/subuid, is keyed by the USER's uid.
ARG NESTED_UID=1000
ARG NESTED_GID=1000

# A normal outer rootless keep-id map covers IDs 0..65536. Delegate every
# non-root ID except the caller's own: 65535 subordinate IDs plus the caller
# gives inner Podman 65536 distinct IDs, including nobody (65534). These are
# OUTER-CONTAINER IDs, not the host's usual 100000-based subordinate range.
RUN test "$NESTED_UID" -gt 0 && test "$NESTED_UID" -le 65536 \
 && test "$NESTED_GID" -gt 0 && test "$NESTED_GID" -le 65536 \
 && { if [ "$NESTED_UID" -gt 1 ]; then \
        printf '%s:1:%s\n' "$NESTED_UID" "$((NESTED_UID - 1))"; fi; \
      if [ "$NESTED_UID" -lt 65536 ]; then \
        printf '%s:%s:%s\n' "$NESTED_UID" "$((NESTED_UID + 1))" "$((65536 - NESTED_UID))"; fi; \
    } > /etc/subuid \
 && { if [ "$NESTED_GID" -gt 1 ]; then \
        printf '%s:1:%s\n' "$NESTED_UID" "$((NESTED_GID - 1))"; fi; \
      if [ "$NESTED_GID" -lt 65536 ]; then \
        printf '%s:%s:%s\n' "$NESTED_UID" "$((NESTED_GID + 1))" "$((65536 - NESTED_GID))"; fi; \
    } > /etc/subgid

# Fedora packages the mapping helpers with file capabilities. Use their standard
# setuid-root form instead, so unpacking a rootless-built image does not depend
# on a namespaced file-capability xattr's root ID. This requires the explicit
# no-new-privileges=false opt-in in this repository's primary image config.
RUN set -eu; for helper in /usr/bin/newuidmap /usr/bin/newgidmap; do \
      if [ -n "$(getcap "$helper")" ]; then setcap -r "$helper"; fi; \
      chmod 4755 "$helper"; \
    done

# Inner podman cannot mount kernel overlay over the outer overlay rootfs.
# Do not squash image owners: the permission and package-installation tests
# need real distinct IDs. Fail on a bad mapping rather than hiding it.
RUN mkdir -p /etc/containers \
 && printf '%s\n' \
      '[storage]' \
      'driver = "overlay"' \
      '[storage.options.overlay]' \
      'mount_program = "/usr/bin/fuse-overlayfs"' \
      'ignore_chown_errors = "false"' \
      > /etc/containers/storage.conf \
 && printf '%s\n' \
      '[containers]' \
      'default_sysctls = []' \
      > /etc/containers/containers.conf

# The musl target is not optional here: `crates/outrig/build.rs` compiles the `outrig-enter`
# launcher for it, and without it embeds an empty artifact and warns. An `outrig` built in
# this container would then fail to start its own `view = "primary"` sidecars -- which is
# every MCP server this repo's config declares.
RUN rustup component add clippy rustfmt \
 && rustup target add "$(uname -m)-unknown-linux-musl"

RUN cargo install mdbook mdbook-mermaid lychee --locked

# Rustup must be writable by whichever (non-root) host UID starts the session.
# The public-API gate can install its pinned nightly with --install-missing;
# leaving this root-owned makes that command fail before any tests run.
RUN chmod -R a+rwX /usr/local/rustup

# After the `cargo install` above, so those binaries stay in `/usr/local/cargo/bin` on
# `PATH`. The base image's `/usr/local/cargo` is not writable by the session user and holds
# none of this repo's dependencies, so a build with it fails either on a permission denied
# under `registry/` or, offline, on a missing crate. The checkout's gitignored
# `/workspace/.cargo` is the cargo home that works; rustup still finds its toolchain through
# `RUSTUP_HOME=/usr/local/rustup`.
ENV CARGO_HOME=/workspace/.cargo

WORKDIR /workspace
CMD ["sleep", "infinity"]
