//! Bindings OutRig knows how to build. Enabling a plugin grants the same host authority as
//! declaring its full [`Binding`] recipe; repository declarations still require approval.

use crate::config::Binding;

/// The names of the plugins this build ships, in alphabetical order.
/// No user-visible plugins ship yet.
pub fn names() -> &'static [&'static str] {
    &[
        #[cfg(test)]
        "fixture",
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
        _ => None,
    }
}
