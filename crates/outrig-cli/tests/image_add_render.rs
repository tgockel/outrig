//! Pure-function tests for primary and standalone Dockerfile rendering.
//! Standalone images retain in-image MCP installs; primary images must not
//! acquire MCP packages or runtimes. Also checks determinism and ordering.

use outrig_cli::image_setup::render::{self, BaseImage, Family, McpServer, Toolchain};

fn assert_invariants(out: &str, base: BaseImage, toolchains: &[Toolchain], mcps: &[McpServer]) {
    let label = format!("base={:?} toolchains={toolchains:?} mcps={mcps:?}", base);

    // FROM line.
    let expected_from = format!("FROM docker.io/library/{}", base.as_str());
    assert!(
        out.starts_with(&expected_from),
        "[{label}] expected output to start with `{expected_from}`; got:\n{out}",
    );

    // Footer is exact and final (no `USER` directive between WORKDIR and EOF).
    assert!(
        out.contains("WORKDIR /workspace\n"),
        "[{label}] missing WORKDIR /workspace:\n{out}",
    );
    assert!(
        out.trim_end().ends_with("CMD [\"sleep\", \"infinity\"]"),
        "[{label}] expected output to end with the sleep-infinity CMD:\n{out}",
    );
    assert!(
        out.ends_with('\n'),
        "[{label}] expected trailing newline:\n{out:?}",
    );
    assert!(
        !out.contains("\nUSER "),
        "[{label}] generated Dockerfile must not set a USER:\n{out}",
    );

    // Every exec runs as the host UID, which cannot enter root's `0700` home --
    // also spelled `$HOME` or `~` at build time.
    for root_home in ["/root", "$HOME", "~/"] {
        assert!(
            !out.contains(root_home),
            "[{label}] generated Dockerfile must not install under root's home \
             ({root_home}):\n{out}",
        );
    }

    // Set after the install, or not at all, these leave the toolchain in
    // `/root` without the Dockerfile ever saying so.
    if toolchains.contains(&Toolchain::Rust) {
        let (before_install, _) = out
            .split_once("sh.rustup.rs")
            .unwrap_or_else(|| panic!("[{label}] no rustup install:\n{out}"));
        for var in ["RUSTUP_HOME=", "CARGO_HOME="] {
            assert!(
                before_install.contains(var),
                "[{label}] {var} must be set before rustup installs:\n{out}",
            );
        }
    }

    // The image is built for the engine's own architecture, and an archive for
    // the other one unpacks all the same: the build passes and the first run
    // fails with `exec format error` (#185).
    for single_arch in ["linux-amd64", "linux-arm64"] {
        assert!(
            !out.contains(single_arch),
            "[{label}] generated Dockerfile must not name a {single_arch} archive:\n{out}",
        );
    }
    if toolchains.contains(&Toolchain::Go) {
        for needle in ["uname -m", "sha256sum -c"] {
            assert!(
                out.contains(needle),
                "[{label}] the go archive must be chosen by `uname -m` and checked by \
                 `sha256sum -c`; no `{needle}`:\n{out}",
            );
        }
    }

    // NodeSource's setup script exits 0 whatever goes wrong in it, so the `RUN`
    // that pipes it to `bash` cannot tell a failed setup from a good one, and
    // `apt-get install nodejs` then takes the distro's Node 18, which ships no
    // `npm`. Only a look at what was installed fails that build, and the major
    // it looks for has to be the one the setup URL names (#565).
    if toolchains.contains(&Toolchain::Node) && base.family() == Family::Debian {
        let (_, rest) = out
            .split_once("# node toolchain\n")
            .unwrap_or_else(|| panic!("[{label}] no node toolchain section:\n{out}"));
        let section = rest.split("\n\n").next().unwrap_or(rest);
        assert!(
            section.contains("setup_$node_major.x"),
            "[{label}] the NodeSource URL must take its major from the variable the check \
             uses:\n{section}",
        );
        let (_, after_install) = section
            .split_once("apt-get install")
            .unwrap_or_else(|| panic!("[{label}] the node toolchain installs no nodejs:\n{out}"));
        for check in ["node --version", "npm --version"] {
            assert!(
                after_install.contains(check),
                "[{label}] a failed NodeSource setup must fail the build, but `{check}` does \
                 not follow the install:\n{section}",
            );
        }
    }

    // OutRig writes the runtime user's entries into the container itself, so
    // the generated image must not carry `useradd`/`groupadd` on its account.
    let user_tooling = match base {
        BaseImage::AlpineLatest => "shadow",
        _ => "passwd",
    };
    assert!(
        !out.contains(user_tooling),
        "[{label}] header should no longer install {user_tooling} for the user bootstrap:\n{out}",
    );

    // No trailing whitespace on any line.
    for (i, line) in out.lines().enumerate() {
        assert!(
            line == line.trim_end(),
            "[{label}] line {i} has trailing whitespace: {line:?}",
        );
    }

    // Every selected toolchain leaves a comment marker.
    for t in toolchains {
        if *t == Toolchain::None {
            continue;
        }
        let needle = format!("# {} toolchain", t.as_str());
        assert!(
            out.contains(&needle),
            "[{label}] missing toolchain marker `{needle}`:\n{out}",
        );
    }

    // Every selected MCP server has its install token present.
    for m in mcps {
        let needle = match m {
            McpServer::Fs => "@modelcontextprotocol/server-filesystem",
            McpServer::Git => "mcp-server-git",
        };
        assert!(
            out.contains(needle),
            "[{label}] missing mcp install token `{needle}`:\n{out}",
        );
    }

    // If any MCP servers were requested, the block has a header comment.
    if !mcps.is_empty() {
        assert!(
            out.contains("# MCP servers"),
            "[{label}] missing # MCP servers header:\n{out}",
        );
    }
}

#[test]
fn matrix_invariants() {
    let toolchain_sets: &[&[Toolchain]] = &[
        &[],
        &[Toolchain::None],
        &[Toolchain::Rust],
        &[Toolchain::Node],
        &[Toolchain::Python],
        &[Toolchain::Go],
        &[
            Toolchain::Rust,
            Toolchain::Node,
            Toolchain::Python,
            Toolchain::Go,
        ],
    ];
    let mcp_sets: &[&[McpServer]] = &[
        &[],
        &[McpServer::Fs],
        &[McpServer::Git],
        &[McpServer::Fs, McpServer::Git],
    ];

    for base in BaseImage::ALL {
        for toolchains in toolchain_sets {
            for mcps in mcp_sets {
                let out = render::render_standalone(*base, toolchains, mcps);
                assert_invariants(&out, *base, toolchains, mcps);
            }
        }
    }
}

#[test]
fn render_is_deterministic() {
    let a = render::render_standalone(
        BaseImage::DebianBookwormSlim,
        &[Toolchain::Rust, Toolchain::Node],
        &[McpServer::Fs],
    );
    let b = render::render_standalone(
        BaseImage::DebianBookwormSlim,
        &[Toolchain::Rust, Toolchain::Node],
        &[McpServer::Fs],
    );
    assert_eq!(a, b);
}

#[test]
fn input_order_does_not_affect_output() {
    let a = render::render_standalone(
        BaseImage::DebianBookwormSlim,
        &[Toolchain::Node, Toolchain::Rust],
        &[McpServer::Git, McpServer::Fs],
    );
    let b = render::render_standalone(
        BaseImage::DebianBookwormSlim,
        &[Toolchain::Rust, Toolchain::Node],
        &[McpServer::Fs, McpServer::Git],
    );
    assert_eq!(a, b);
}

#[test]
fn none_toolchain_skips_section() {
    let out = render::render_standalone(
        BaseImage::DebianBookwormSlim,
        &[Toolchain::None],
        &[McpServer::Fs],
    );
    assert!(
        !out.contains("# none toolchain"),
        "Toolchain::None should not produce a fragment:\n{out}",
    );
    // Sanity: the rest of the structure still renders.
    assert!(out.contains("FROM docker.io/library/debian:bookworm-slim"));
    assert!(out.contains("# MCP servers"));
}

#[test]
fn fs_on_debian_base_installs_checked_node_24_runtime() {
    for base in [
        BaseImage::DebianBookwormSlim,
        BaseImage::Ubuntu24_04,
        BaseImage::Python3_12Slim,
    ] {
        let out = render::render_standalone(base, &[], &[McpServer::Fs]);
        let (runtime, mcp) = out
            .split_once("# Node runtime for MCP servers\n")
            .expect("missing Node runtime section");
        assert!(!runtime.contains("setup_$node_major.x"), "{out}");
        let (runtime, mcp) = mcp.split_once("# MCP servers\n").unwrap();
        assert!(runtime.contains("setup_$node_major.x"), "{out}");
        assert!(runtime.contains("case \"$(node --version)\""), "{out}");
        assert!(runtime.contains("npm --version"), "{out}");
        assert!(
            mcp.contains("npm install -g @modelcontextprotocol/server-filesystem"),
            "{out}"
        );
        assert!(
            !out.contains("nodejs npm"),
            "must not install distro Node: {out}"
        );
    }
}

#[test]
fn fs_with_node_toolchain_does_not_duplicate_nodesource_install() {
    let out = render::render_standalone(
        BaseImage::DebianBookwormSlim,
        &[Toolchain::Node],
        &[McpServer::Fs],
    );
    assert_eq!(out.matches("setup_$node_major.x").count(), 1, "{out}");
    assert!(!out.contains("# Node runtime for MCP servers"), "{out}");
}

#[test]
fn fs_on_node_base_skips_runtime_install() {
    // node:24-bookworm-slim ships node + npm already; the MCP block must
    // not redundantly install them.
    let out = render::render_standalone(BaseImage::Node24BookwormSlim, &[], &[McpServer::Fs]);
    assert!(
        !out.contains("apt-get install -y --no-install-recommends nodejs"),
        "should not redundantly install nodejs on node-base:\n{out}",
    );
}

#[test]
fn git_on_python_base_skips_runtime_install() {
    let out = render::render_standalone(BaseImage::Python3_12Slim, &[], &[McpServer::Git]);
    assert!(
        !out.contains("python3-pip"),
        "should not redundantly install python3-pip on python-base:\n{out}",
    );
    assert!(out.contains("pip install --break-system-packages mcp-server-git"));
}

#[test]
fn git_on_alpine_base_uses_apk_pip() {
    let out = render::render_standalone(BaseImage::AlpineLatest, &[], &[McpServer::Git]);
    assert!(
        out.contains("apk add --no-cache python3 py3-pip"),
        "expected apk-based python install on alpine:\n{out}",
    );
}

#[test]
fn primary_images_have_no_mcp_installs_or_extra_runtimes() {
    for &base in BaseImage::ALL {
        for toolchains in [&[][..], &[Toolchain::Rust][..]] {
            let out = render::render(base, toolchains);
            assert_invariants(&out, base, toolchains, &[]);
            for unwanted in [
                "# MCP servers",
                "npm install",
                "pip install",
                "nodejs",
                "python3-pip",
                "py3-pip",
            ] {
                assert!(!out.contains(unwanted), "{base:?}: {unwanted}: {out}");
            }
        }
    }
}

#[test]
fn git_sidecar_matches_the_dogfood_recipe() {
    assert_eq!(
        McpServer::Git.dockerfile().unwrap(),
        include_str!("../../../.agents/outrig/images/mcp-git/Dockerfile")
    );
    assert!(
        McpServer::Git
            .dockerfile()
            .unwrap()
            .contains("ENTRYPOINT [\"/usr/local/bin/python3\", \"/usr/local/bin/mcp-server-git\"]")
    );
}
