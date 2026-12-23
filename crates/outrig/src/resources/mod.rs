//! Contracts for dynamic read-only resources. No FUSE or daemon is started here.
//!
//! Grants name pinned objects, never mutable pathnames. Agent removal is session-wide
//! but only affects agent-added grants; seeds and human grants remain operator-owned.
//! The controller derives requester class from its transport, not request arguments.

mod admission;
mod catalog;
mod control;
pub use admission::{AdmittedSource, SourceAdmission};
pub use catalog::{
    CatalogRevision, EntryKind, LayerEntry, RemovalResult, RequesterClass, SourceCatalog,
    SourceGeneration, SourceId, UnionEntry, select_entry,
};

use crate::config::ConfigSource;
use crate::error::{OutrigError, Result};
use std::path::{Path, PathBuf};

/// A structurally validated slot, with absolute seed paths and declaring provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSpec {
    name: String,
    container_path: PathBuf,
    sources: Vec<PathBuf>,
    source: Option<ConfigSource>,
}

impl ResourceSpec {
    /// Resolve a hand-built slot against an explicit absolute base.
    pub fn new(
        name: impl Into<String>,
        container_path: impl Into<PathBuf>,
        sources: Vec<PathBuf>,
        base: &Path,
    ) -> Result<Self> {
        crate::config::ResourceConfig::new(name, container_path, sources).resolve(base)
    }
    pub(crate) fn resolved(
        name: String,
        container_path: PathBuf,
        sources: Vec<PathBuf>,
        source: Option<ConfigSource>,
    ) -> Self {
        Self {
            name,
            container_path,
            sources,
            source,
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn container_path(&self) -> &Path {
        &self.container_path
    }
    pub fn sources(&self) -> &[PathBuf] {
        &self.sources
    }
    pub fn config_source(&self) -> Option<&ConfigSource> {
        self.source.as_ref()
    }
}

/// Explicit refusal while only the contracts, not the runtime, are available.
pub(crate) fn refuse_launch(resources: &[ResourceSpec]) -> Result<()> {
    if let Some(resource) = resources.first() {
        return Err(OutrigError::Configuration(format!(
            "resource runtime not yet available; cannot launch resource {:?}",
            resource.name
        )));
    }
    Ok(())
}
