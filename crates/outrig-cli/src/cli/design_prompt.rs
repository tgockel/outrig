//! `outrig design prompt` -- print a one-shot AI design prompt or MCP setup
//! snippets for OutRig's self-description server.

use std::fmt::Write as _;
use std::io::Write as _;

use clap::{Args, Subcommand, ValueEnum};

use crate::error::Result;
use crate::mcp_self::docs;

#[derive(Debug, Args)]
pub struct DesignArgs {
    #[command(subcommand)]
    pub cmd: DesignCommand,
}

#[derive(Debug, Subcommand)]
pub enum DesignCommand {
    /// Print a self-contained prompt for AI-assisted image-config design.
    Prompt(PromptArgs),
}

#[derive(Debug, Args)]
pub struct PromptArgs {
    /// Print a copy-pasteable MCP config snippet for the named AI tool.
    #[arg(long = "print-mcp-config", value_name = "TOOL")]
    pub print_mcp_config: Option<McpConfigTool>,

    /// Print a prompt for designing a standalone image project.
    #[arg(long)]
    pub standalone: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum McpConfigTool {
    ClaudeCode,
    ClaudeDesktop,
    Codex,
    Cursor,
}

pub fn execute(args: &DesignArgs) -> Result<i32> {
    let output = match &args.cmd {
        DesignCommand::Prompt(args) => match args.print_mcp_config {
            Some(tool) => mcp_config_snippet(tool).to_string(),
            None if args.standalone => render_standalone_prompt(),
            None => render_prompt(),
        },
    };
    write_stdout(&output)?;
    Ok(0)
}

fn write_stdout(output: &str) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(output.as_bytes())?;
    if !output.ends_with('\n') {
        stdout.write_all(b"\n")?;
    }
    stdout.flush()?;
    Ok(())
}

pub(crate) fn render_prompt() -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# OutRig Container-Config Design Prompt");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "You are designing an image-config for OutRig version {}.",
        env!("CARGO_PKG_VERSION")
    );
    out.push_str(
        "\n\
         OutRig runs LLM agents with MCP servers inside podman containers. \
         Produce a primary Dockerfile, any required sidecar Dockerfiles, and matching \
         `.agents/outrig/config.toml` `[images.<name>]` blocks. Respect these rules:\n\
         \n\
         - End the primary Dockerfile with `CMD [\"sleep\", \"infinity\"]` by convention. OutRig appends that \
         same command itself and overrides the image's `CMD`, so the `CMD` is not what \
         keeps the container alive.\n\
         - Do not set an `ENTRYPOINT` on the primary image. podman appends trailing arguments \
         to an exec-form `ENTRYPOINT` rather than replacing it, so OutRig's `sleep infinity` would arrive \
         as arguments to it.\n\
         - Do not add a Dockerfile `USER`; OutRig maps the host UID/GID at runtime.\n\
         - Install tools under a shared prefix such as `/usr/local`, not in root's `0700` \
         home; every exec runs as the host UID with `HOME=/home/<user>`. Point state a tool \
         keeps under `$HOME`, such as rustup's `RUSTUP_HOME` and `CARGO_HOME`, at a writable \
         directory under that prefix.\n\
         - Download a prebuilt binary for the architecture the image builds on, chosen at \
         build time (for example from `uname -m`), not a fixed `amd64`; OutRig builds for \
         its engine's own architecture, x86-64 or AArch64.\n\
         - Use named image-configs for curated fs/git primary-view sidecars, not MCP \
         package installs in the primary. A raw registry ref in `image` does not pull.\n\
         - Sidecar ENTRYPOINT programs must be ELF binaries; for a Python console script, \
         name its interpreter explicitly as the git wrapper below does. The primary must \
         provide git for the git server's subprocesses.\n\
         - Prefer `/workspace` as the mounted repo path unless the request says otherwise.\n\
         - Return exact file paths and complete file contents.\n\
         - Check the proposed Dockerfile and TOML against the documentation below.\n\
         \n\
         Read the bundled OutRig documentation and examples before designing.\n",
    );

    append_launcher_status(&mut out, outrig::container::enter::is_available());
    append_bundled_docs(&mut out);

    out.push_str("## Worked Examples\n\n");
    out.push_str(RUST_EXAMPLE.trim());
    out.push_str("\n\n");
    out.push_str(NODE_EXAMPLE.trim());
    out.push_str("\n\n");
    out.push_str(MULTI_MCP_EXAMPLE.trim());
    out.push_str(
        "\n\n`.agents/outrig/images/mcp-git/Dockerfile` (shared git sidecar):\n\n```Dockerfile\n",
    );
    out.push_str(
        crate::image_setup::render::McpServer::Git
            .dockerfile()
            .unwrap(),
    );
    out.push_str("```\n");
    out
}

pub(crate) fn render_standalone_prompt() -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# OutRig Standalone Image Project Design Prompt");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "You are designing a standalone image project for OutRig version {}.",
        env!("CARGO_PKG_VERSION")
    );
    out.push_str(
        "\n\
         A standalone project builds one reusable, labeled container image. \
         Produce complete file contents for `Dockerfile`, `image.toml`, and \
         `README.md`. Respect these rules:\n\
         \n\
         - `image.toml` requires `[image].ref` and a non-empty `[mcp]` table.\n\
         - `[image].description`, `[image].version`, and `[image].tags` are optional.\n\
         - `[build]` is optional. When present, it must set both `dockerfile` and `context`.\n\
         - Without `[build]`, `outrig image build` uses sibling `Dockerfile` and context `.`.\n\
         - End with `CMD [\"sleep\", \"infinity\"]` by convention. OutRig appends that \
         same command itself and overrides the image's `CMD`, so the `CMD` is not what \
         keeps the container alive.\n\
         - Do not set an `ENTRYPOINT`. podman appends trailing arguments to an exec-form \
         `ENTRYPOINT` rather than replacing it, so OutRig's `sleep infinity` would arrive \
         as arguments to it.\n\
         - Do not add a Dockerfile `USER`; OutRig maps the host UID/GID at runtime.\n\
         - Install tools under a shared prefix such as `/usr/local`, not in root's `0700` \
         home; every exec runs as the host UID with `HOME=/home/<user>`. Point state a tool \
         keeps under `$HOME`, such as rustup's `RUSTUP_HOME` and `CARGO_HOME`, at a writable \
         directory under that prefix.\n\
         - Download a prebuilt binary for the architecture the image builds on, chosen at \
         build time (for example from `uname -m`), not a fixed `amd64`; OutRig builds for \
         its engine's own architecture, x86-64 or AArch64.\n\
         - Install every MCP server binary in the image or ensure it is on `PATH`.\n\
         - `outrig image build` validates `image.toml` and stamps the config into OCI labels.\n\
         - The Dockerfile must not copy `image.toml` or any OutRig config file into the image.\n\
         - Return exact file paths and complete file contents.\n\
         - Check the proposed Dockerfile and `image.toml` against the documentation below.\n\
         \n\
         Read the bundled OutRig documentation and example before designing.\n",
    );

    append_bundled_docs(&mut out);

    out.push_str("## Worked Example\n\n");
    out.push_str(STANDALONE_EXAMPLE.trim());
    out.push('\n');
    out
}

fn append_launcher_status(out: &mut String, available: bool) {
    if available {
        out.push_str(
            "\nThis OutRig build includes outrig-enter for the primary-view sidecars below.\n",
        );
    } else {
        out.push_str(
            "\nWARNING: this OutRig build has no embedded outrig-enter launcher. \
                      The primary-view sidecar examples below require a build with that helper; \
                      do not generate a config that this build cannot start.\n",
        );
    }
}

fn append_bundled_docs(out: &mut String) {
    out.push_str("\n## Bundled OutRig Docs\n\n");
    for doc in docs::DOCS {
        let _ = writeln!(out, "### doc/{}.md", doc.page);
        let _ = writeln!(out);
        out.push_str(doc.markdown.trim_end());
        out.push_str("\n\n");
    }
}

fn mcp_config_snippet(tool: McpConfigTool) -> &'static str {
    match tool {
        McpConfigTool::ClaudeCode => "claude mcp add outrig-self -- outrig mcp self\n",
        McpConfigTool::ClaudeDesktop => {
            r#"{
  "mcpServers": {
    "outrig-self": {
      "command": "outrig",
      "args": ["mcp", "self"]
    }
  }
}
"#
        }
        McpConfigTool::Codex => {
            r#"[mcp_servers.outrig-self]
command = "outrig"
args = ["mcp", "self"]
"#
        }
        McpConfigTool::Cursor => {
            r#"{
  "mcpServers": {
    "outrig-self": {
      "type": "stdio",
      "command": "outrig",
      "args": ["mcp", "self"]
    }
  }
}
"#
        }
    }
}

const RUST_EXAMPLE: &str = r#"
### Worked example: Rust container

User request: Rust development with filesystem tools.

```Dockerfile
FROM docker.io/library/debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl git build-essential \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
       | sh -s -- -y --no-modify-path --default-toolchain stable \
                  --profile minimal --component rustfmt,clippy \
 && chmod -R a+w "$RUSTUP_HOME" "$CARGO_HOME"
WORKDIR /workspace
CMD ["sleep", "infinity"]
```

```toml
[images.mcp-filesystem]
image-name = "docker.io/mcp/filesystem:latest"

[images.rust-dev]
dockerfile = ".agents/outrig/images/rust-dev/Dockerfile"
context = ".agents/outrig/images/rust-dev"

  [images.rust-dev.mcp]
  fs = { image = "mcp-filesystem", view = "primary", args = ["/workspace"] }
```
"#;

const NODE_EXAMPLE: &str = r#"
### Worked example: Node container

User request: Node 24 container with repo filesystem access.

```Dockerfile
FROM docker.io/library/node:24-bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends git \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
CMD ["sleep", "infinity"]
```

```toml
[images.mcp-filesystem]
image-name = "docker.io/mcp/filesystem:latest"

[images.node-dev]
dockerfile = ".agents/outrig/images/node-dev/Dockerfile"
context = ".agents/outrig/images/node-dev"

  [images.node-dev.mcp]
  fs = { image = "mcp-filesystem", view = "primary", args = ["/workspace"] }
```
"#;

const MULTI_MCP_EXAMPLE: &str = r#"
### Worked example: Multi-MCP container

User request: Filesystem and git MCP servers.

```Dockerfile
FROM docker.io/library/debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends git \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
CMD ["sleep", "infinity"]
```

```toml
[images.mcp-filesystem]
image-name = "docker.io/mcp/filesystem:latest"

[images.mcp-git]
dockerfile = ".agents/outrig/images/mcp-git/Dockerfile"
context = ".agents/outrig/images/mcp-git"

[images.tools]
dockerfile = ".agents/outrig/images/tools/Dockerfile"
context = ".agents/outrig/images/tools"

  [images.tools.mcp]
  fs = { image = "mcp-filesystem", view = "primary", args = ["/workspace"] }
  git = { image = "mcp-git", view = "primary", args = ["--repository", "/workspace"] }
```
"#;

const STANDALONE_EXAMPLE: &str = r#"
### Worked example: Standalone Rust toolset image

User request: reusable Rust development image with filesystem and git MCP servers.

`Dockerfile`:

```Dockerfile
FROM docker.io/library/debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl git build-essential nodejs npm python3-pip \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
       | sh -s -- -y --no-modify-path --default-toolchain stable \
                  --profile minimal --component rustfmt,clippy \
 && chmod -R a+w "$RUSTUP_HOME" "$CARGO_HOME"
RUN npm install -g @modelcontextprotocol/server-filesystem
RUN pip install --break-system-packages mcp-server-git
WORKDIR /workspace
CMD ["sleep", "infinity"]
```

`image.toml`:

```toml
[image]
ref = "rust-toolset:0.1.0"
description = "Reusable Rust development image for OutRig"
version = "0.1.0"
tags = ["rust", "git"]

[mcp]
fs = { command = ["mcp-server-filesystem", "/workspace"] }
git = { command = ["mcp-server-git", "--repository", "/workspace"] }
```

`README.md`:

````markdown
# rust-toolset

Reusable OutRig image for Rust development.

## Build

```sh
outrig image build
```

The build reads `image.toml`, validates the `[mcp]` table, stamps the config into OCI labels,
and tags the image as `rust-toolset:0.1.0`.

## Use from a repo

```toml
[images.rust-toolset]
image-name = "rust-toolset:0.1.0"
```

The MCP servers are declared by the image labels, so the repo config does not need an
`[images.rust-toolset.mcp]` block.
````
"#;

#[cfg(test)]
mod tests {
    use super::*;

    use crate::image_setup::render::{self, Family, Toolchain};

    #[test]
    fn repo_local_prompt_contains_version_docs_and_examples() {
        let prompt = render_prompt();
        assert!(prompt.contains(env!("CARGO_PKG_VERSION")));
        assert!(prompt.contains("# OutRig Container-Config Design Prompt"));
        assert!(prompt.contains("`.agents/outrig/config.toml`"));
        assert!(prompt.contains("# Containers"));
        assert!(prompt.contains("# Config Reference"));
        assert!(prompt.contains("### Worked example: Rust container"));
        assert!(prompt.contains("### Worked example: Multi-MCP container"));
    }

    #[test]
    fn standalone_prompt_contains_schema_conventions_and_example() {
        let prompt = render_standalone_prompt();
        for marker in [
            "# OutRig Standalone Image Project Design Prompt",
            "`Dockerfile`, `image.toml`, and `README.md`",
            "`image.toml` requires `[image].ref` and a non-empty `[mcp]` table",
            "`[image].description`, `[image].version`, and `[image].tags` are optional",
            "`[build]` is optional",
            "CMD [\"sleep\", \"infinity\"]",
            "Do not add a Dockerfile `USER`",
            "not in root's `0700` home",
            "not a fixed `amd64`",
            "ensure it is on `PATH`",
            "stamps the config into OCI labels",
            "must not copy `image.toml`",
            "### Worked example: Standalone Rust toolset image",
            "[images.rust-toolset]",
            "image-name = \"rust-toolset:0.1.0\"",
        ] {
            assert!(prompt.contains(marker), "prompt lacked {marker:?}");
        }
        assert!(prompt.contains("# Containers"));
        assert!(prompt.contains("# Config Reference"));
    }

    /// An AI designing an image copies what these show, and both install the
    /// toolchain `outrig image add` renders for a Debian base. Before #183 they
    /// carried its `/root/.cargo` install, unusable by the user OutRig runs
    /// every exec as.
    #[test]
    fn rust_examples_install_the_toolchain_image_add_renders() {
        let fragment = render::toolchain_fragment(Toolchain::Rust, Family::Debian)
            .expect("rust has a fragment");
        for (name, example) in [
            ("RUST_EXAMPLE", RUST_EXAMPLE),
            ("STANDALONE_EXAMPLE", STANDALONE_EXAMPLE),
        ] {
            assert!(
                example.contains(fragment),
                "{name} does not carry the rust fragment verbatim:\n{fragment}"
            );
        }
    }

    #[test]
    fn repo_examples_use_named_primary_view_sidecars() {
        for example in [RUST_EXAMPLE, NODE_EXAMPLE, MULTI_MCP_EXAMPLE] {
            assert!(example.contains("image-name = \"docker.io/mcp/filesystem:latest\""));
            assert!(example.contains("fs = { image = \"mcp-filesystem\", view = \"primary\""));
            assert!(!example.contains("npm install"));
            assert!(!example.contains("pip install"));
            let toml = example
                .split("```toml\n")
                .nth(1)
                .unwrap()
                .split("```")
                .next()
                .unwrap();
            let config = outrig::config::Config::load_from_str(toml).unwrap();
            config.validate(None).unwrap();
        }
        assert!(
            render_prompt().contains(
                crate::image_setup::render::McpServer::Git
                    .dockerfile()
                    .unwrap()
            )
        );
    }

    #[test]
    fn design_prompt_reports_a_missing_launcher() {
        let mut out = String::new();
        append_launcher_status(&mut out, false);
        assert!(out.contains("WARNING"));
        assert!(out.contains("no embedded outrig-enter"));
    }

    #[test]
    fn snippets_are_newline_terminated() {
        for tool in [
            McpConfigTool::ClaudeCode,
            McpConfigTool::ClaudeDesktop,
            McpConfigTool::Codex,
            McpConfigTool::Cursor,
        ] {
            assert!(mcp_config_snippet(tool).ends_with('\n'));
        }
    }
}
