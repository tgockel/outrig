//! The agent's Python: the static interpreter every session mounts, the
//! program it runs, and the host's half of the protocol between them.
//!
//! `outrig/_interpreter.py`, a file of OutRig's own package, is that program:
//! one process per session, hosting one kernel per agent and answering over
//! NDJSON by agent id. `host` starts it in a session's container, submits
//! executions, and correlates the replies. `recovery` waits for an execution's
//! outcome, and cancels or interrupts one that will not end on its own --
//! because the user asked, or because it is spinning. `supervisor` starts the
//! process holding a session's bindings on the host, and `program` an
//! operator's Python program there, under `outrig run-new <script.py>`.
//!
//! Crate-private throughout. `outrig-cli` reaches none of it directly: the
//! agent loop in `crate::agent` drives it, and `crate::harness` is how the
//! binary, and any other owner, reaches that.

pub(crate) mod host;
pub(crate) mod host_python;
pub(crate) mod hosted;
pub(crate) mod install;
#[cfg(test)]
mod no_children;
pub(crate) mod payload;
pub(crate) mod process_view;
pub(crate) mod program;
pub(crate) mod recovery;
pub(crate) mod supervisor;

mod stack {
    use crate::container::enter::elf::{ElfKind, elf_interp};
    include!("stack.rs");
}

// The zip reader `build.rs` converts the pinned wheels with, and an application
// wheel is read by: `build.rs` pulls it in with `include!`.
pub(crate) mod zip;

#[cfg(test)]
pub(crate) mod relay;
#[cfg(test)]
pub(crate) mod testing;

// What `build.rs` checks the payload with before embedding it. Shared by
// `include!` rather than a module, since a build script cannot link the crate
// it builds; compiled here only for its tests.
#[cfg(test)]
mod archive {
    use super::stack::{THREAD_STACK, stack_field};
    use crate::container::enter::elf::{ElfKind, elf_interp};
    include!("archive.rs");
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod host_tests;

#[cfg(test)]
#[path = "interpreter_tests.rs"]
mod interpreter_tests;

#[cfg(test)]
#[path = "binding_tests.rs"]
mod binding_tests;

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod supervisor_tests;

#[cfg(test)]
#[path = "program_tests.rs"]
mod program_tests;

#[cfg(test)]
#[path = "hosted_tests.rs"]
mod hosted_tests;

#[cfg(test)]
#[path = "schema_tests.rs"]
mod schema_tests;

#[cfg(test)]
mod code_tests;

#[cfg(test)]
mod github_tests;
