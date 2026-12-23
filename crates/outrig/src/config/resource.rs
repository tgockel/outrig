//! Resource configuration carries provenance; authority never comes from a slot.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::validate::{check_mount_list, fold_container_path, workspace_container_path};
use super::{Config, ConfigSource, ConfigValidationError, MountAccess, MountConfig, SidecarView};

/// One read-only filesystem slot. Sources retain the declaring file's base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
#[non_exhaustive]
pub struct ResourceConfig {
    name: String,
    container_path: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sources: Vec<PathBuf>,
    #[serde(skip)]
    source: Option<ConfigSource>,
}

impl ResourceConfig {
    /// A hand-built slot; resolve it with an explicit absolute base.
    pub fn new(
        name: impl Into<String>,
        container_path: impl Into<PathBuf>,
        sources: Vec<PathBuf>,
    ) -> Self {
        Self {
            name: name.into(),
            container_path: container_path.into(),
            sources,
            source: None,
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
    pub(super) fn set_config_source(&mut self, source: ConfigSource) {
        self.source = Some(source);
    }
    /// Absolute sources, in priority order (last wins). Does not admit or open them.
    pub fn resolve(&self, base: &Path) -> crate::error::Result<crate::resources::ResourceSpec> {
        if !base.is_absolute() {
            return Err(crate::error::OutrigError::Configuration(
                "resource resolution base must be absolute".into(),
            ));
        }
        validate_slot(self).map_err(crate::error::OutrigError::from)?;
        Ok(crate::resources::ResourceSpec::resolved(
            self.name.clone(),
            fold_container_path(&self.container_path),
            self.sources
                .iter()
                .map(|p| {
                    super::resolve_against(
                        self.source
                            .as_ref()
                            .map(|s| s.config_path())
                            .as_deref()
                            .and_then(Path::parent)
                            .unwrap_or(base),
                        p,
                    )
                })
                .collect(),
            self.source.clone(),
        ))
    }
}

/// Trusted operator policy. Empty by default: agents cannot add sources.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
#[non_exhaustive]
pub struct ResourcePolicy {
    pub agent_roots: Vec<PathBuf>,
}

impl ResourcePolicy {
    pub fn new(agent_roots: Vec<PathBuf>) -> Self {
        Self { agent_roots }
    }
}

fn error(message: impl Into<String>) -> ConfigValidationError {
    ConfigValidationError::Resource(message.into())
}

fn validate_slot(slot: &ResourceConfig) -> Result<(), ConfigValidationError> {
    let where_ = slot
        .source
        .as_ref()
        .map(|s| format!(" in {}", s.config_path().display()))
        .unwrap_or_default();
    let fail = |message: String| error(format!("resource {:?}{where_}: {message}", slot.name));
    let bytes = slot.name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes[0].is_ascii_alphabetic()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
    {
        return Err(fail("name must match [A-Za-z][A-Za-z0-9_-]{0,63}".into()));
    }
    let mount = MountConfig::new("/", &slot.container_path, MountAccess::ReadOnly);
    check_mount_list(&[mount], BTreeSet::new(), None).map_err(|e| fail(e.to_string()))?;
    crate::python::payload::reject_reserved(&fold_container_path(&slot.container_path))
        .map_err(|e| fail(e.to_string()))?;
    Ok(())
}

pub(super) fn validate(cfg: &Config, base: Option<&Path>) -> Result<(), ConfigValidationError> {
    if let Some(policy) = &cfg.resource_policy {
        for root in &policy.agent_roots {
            if !root.is_absolute()
                || root
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return Err(error(format!(
                    "resource-policy.agent-roots requires absolute directories without '..': {}",
                    root.display()
                )));
            }
        }
    }
    let mut names = BTreeSet::new();
    let mut destinations: Vec<_> = workspace_container_path(cfg, base)
        .into_iter()
        .map(|path| fold_container_path(&path))
        .collect();
    destinations.extend(
        cfg.workspace
            .mounts
            .iter()
            .filter_map(|m| m.known_container_path(base))
            .map(|p| fold_container_path(&p)),
    );
    for slot in &cfg.workspace.resources {
        validate_slot(slot)?;
        if !names.insert(slot.name()) {
            return Err(error(format!("duplicate resource name {:?}", slot.name)));
        }
        let path = fold_container_path(slot.container_path());
        if destinations.iter().any(|other| overlaps(&path, other)) {
            return Err(error(format!(
                "resource {:?} destination {} overlaps a workspace, mount or resource destination",
                slot.name,
                path.display()
            )));
        }
        destinations.push(path);
    }
    for (name, sidecar) in &cfg.sidecars {
        if sidecar.view == SidecarView::Primary
            && (sidecar.declared.contains("resources") || !sidecar.resources.is_empty())
        {
            return Err(error(format!(
                "sidecar {name:?} with view = \"primary\" must not declare resources"
            )));
        }
        let mut seen = BTreeSet::new();
        for reference in &sidecar.resources {
            if !seen.insert(reference) || !names.contains(reference.as_str()) {
                return Err(error(format!(
                    "sidecar {name:?}: unknown or repeated resource {reference:?}"
                )));
            }
            let slot = cfg
                .workspace
                .resources
                .iter()
                .find(|r| r.name() == reference)
                .unwrap();
            let path = fold_container_path(slot.container_path());
            if sidecar
                .mounts
                .iter()
                .filter_map(|m| m.known_container_path(base))
                .any(|other| overlaps(&path, &fold_container_path(&other)))
            {
                return Err(error(format!(
                    "sidecar {name:?}: resource {reference:?} overlaps a static mount"
                )));
            }
        }
    }
    Ok(())
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl Config {
    /// Permanent refusal for legacy commands, temporary for the resource runtime.
    /// Call before any image lookup, build, attach or container start.
    pub fn refuse_resources(&self, consumer: &str) -> crate::error::Result<()> {
        validate(self, None)?;
        if let Some(slot) = self.workspace.resources.first() {
            let origin = slot
                .source
                .as_ref()
                .map(|s| format!(" in {}", s.config_path().display()))
                .unwrap_or_default();
            return Err(crate::error::OutrigError::Configuration(format!(
                "{consumer} does not support resources: {:?} declared{origin}",
                slot.name
            )));
        }
        Ok(())
    }
}
