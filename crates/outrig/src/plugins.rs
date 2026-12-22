//! Bindings OutRig knows how to build. Enabling a plugin grants the same host authority as
//! declaring its full [`Binding`] recipe; repository declarations still require approval.

use crate::config::{Binding, FactoryValue};

/// The names of the plugins this build ships, in alphabetical order.
pub fn names() -> &'static [&'static str] {
    &[
        #[cfg(test)]
        "fixture",
        "github",
        "host-exec",
    ]
}

/// The complete recipe for `name`, or `None` if this build does not ship it.
///
/// Embedders can pass the result to [`SessionBuilder::bind`](crate::harness::SessionBuilder::bind).
/// Like any binding supplied in code, it needs no repository-config approval.
pub fn binding(name: &str) -> Option<Binding> {
    match name {
        #[cfg(test)]
        "fixture" => Some(Binding::new(
            "outrig.plugins.fixture:make",
            "OutRig's test-only plugin object",
        )),
        "github" => {
            let mut binding = Binding::new(
                "outrig.plugins.github:make",
                "github is a synchronous GitHub API client (ghapi endpoint groups, e.g. \
                 github.issues.list_for_repo() and github.issues.create(title=...)). \
                 Calls run on the host with the user's token, outside the container's network \
                 policy. help(github) names the origin repository and available groups; \
                 help(github.issues.create) describes an operation. Results are plain JSON data. \
                 Client internals, raw responses, streaming and arbitrary URLs are not exposed.",
            );
            binding.args = vec![FactoryValue::Path(".".into())];
            binding.requires = [
                "ghapi==2.1.11",
                "fastcore==2.3.32",
                "fastspec==0.2.17",
                "fasttransport==0.0.8",
                "httpx2==2.18.1",
                "httpcore2==2.18.1",
                "anyio==4.16.0",
                "h11==0.16.0",
                "idna==3.22",
                "truststore==0.10.5",
                "typing_extensions==4.16.0",
            ]
            .map(str::to_owned)
            .into();
            Some(binding)
        }
        "host-exec" => {
            let binding = Binding::new(
                "outrig.plugins.host_exec:make",
                "host_exec.run(argv, *, input=None, cwd=None, timeout=None) runs an allowed program                  on the host as the user. Unlisted programs are refused. Calls grant host authority.",
            );
            Some(binding)
        }
        _ => None,
    }
}
