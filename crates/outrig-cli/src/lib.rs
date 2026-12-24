//! Internals of the `outrig` CLI binary. End users should depend on the
//! [`outrig`] crate (the library) instead -- the only path this crate
//! promises is [`run`].
//!
//! The module tree is crate-private unless the `internal-test-api` feature
//! is on. The integration tests in `tests/` are separate crates, so they
//! turn it on through a dev-dependency on this crate; a published
//! `outrig-cli = "0.2"` dependency does not, and nothing behind it is
//! covered by SemVer.

/// Declares a module at one of two visibilities: `pub` under
/// `internal-test-api`, `pub(crate)` otherwise. A macro because visibility is
/// not an attribute, so `cfg_attr` cannot express this and the written-out
/// form is two `#[cfg]` arms per module.
macro_rules! internal_modules {
    ($($name:ident),+ $(,)?) => {
        $(
            #[cfg(feature = "internal-test-api")]
            pub mod $name;
            #[cfg(not(feature = "internal-test-api"))]
            pub(crate) mod $name;
        )+
    };
}

// Exactly the modules some integration test names.
internal_modules! {
    cli, config_init, error, image_setup, init, llm, paths, repl, rig_tool, session,
    session_tool,
}

// Reached only from inside the crate, so these stay private either way.
pub(crate) mod builtin_image;
pub(crate) mod builtin_tool;
pub(crate) mod image_library;
pub(crate) mod mcp_self;
pub(crate) mod notice;
pub(crate) mod self_tool;
pub(crate) mod subagent;
pub(crate) mod term;

#[cfg(feature = "resource-proof")]
mod resource_proof;

/// Run the `outrig` command-line tool, returning the process exit code.
pub fn run() -> std::process::ExitCode {
    #[cfg(feature = "resource-proof")]
    if let Some(code) = resource_proof::dispatch() {
        return code;
    }
    let args: Vec<_> = std::env::args_os().take(4).collect();
    if args.get(1).is_some_and(|arg| arg == "__resource-daemon") {
        if args.len() != 3 {
            eprintln!("invalid internal resource daemon arguments");
            return std::process::ExitCode::FAILURE;
        }
        outrig::resources::run_resource_daemon(args[2].to_str().unwrap_or(""));
    }
    cli::app::run()
}
