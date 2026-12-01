//! Plugin switches retain their source until they become ordinary bindings.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

use super::{Binding, Config, ConfigSource, ConfigValidationError};

/// One `[plugins.<name>]` table. It currently takes no options.
///
/// The name selects a recipe from [`crate::plugins`]. A repository's switch requires approval
/// of that full recipe, not just of the name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Plugin {
    #[serde(skip)]
    pub(super) source: Option<ConfigSource>,
}

impl Plugin {
    /// The config file that enabled this plugin, or `None` for one enabled in code.
    pub fn config_source(&self) -> Option<&ConfigSource> {
        self.source.as_ref()
    }
}

fn unknown(name: &str) -> ConfigValidationError {
    let names = crate::plugins::names();
    ConfigValidationError::UnknownPlugin {
        name: name.into(),
        available: if names.is_empty() {
            "(none)".into()
        } else {
            names.join(", ")
        },
    }
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Plugin>, D::Error> {
    let plugins = BTreeMap::<String, Plugin>::deserialize(deserializer)?;
    for name in plugins.keys() {
        if crate::plugins::binding(name).is_none() {
            return Err(D::Error::custom(unknown(name)));
        }
    }
    Ok(plugins)
}

/// Lower before any approval, retaining the enabling file, and never shadow a hand-written entry.
pub(crate) fn lower(config: &Config) -> Result<BTreeMap<String, Binding>, ConfigValidationError> {
    config
        .plugins
        .iter()
        .map(|(name, plugin)| {
            let mut binding = crate::plugins::binding(name).ok_or_else(|| unknown(name))?;
            if config.bindings.contains_key(name) {
                return Err(ConfigValidationError::PluginBindingCollision { name: name.clone() });
            }
            if let Some(source) = &plugin.source {
                binding.set_config_source(source.clone());
            }
            Ok((name.clone(), binding))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_switches_are_strict_and_list_available_names() {
        for text in [
            "[plugins.nope]",
            "[plugins.fixture]\noption = true",
            "plugins = ['fixture']",
        ] {
            let error = Config::load_from_str(text).expect_err(text).to_string();
            if text.contains("nope") {
                assert!(
                    error.contains("nope") && error.contains("fixture"),
                    "{error}"
                );
            }
        }
        let cfg = Config::load_from_str("[plugins.fixture]").unwrap();
        assert!(cfg.warnings().is_empty());
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(toml::to_string(&cfg).unwrap().trim(), "[plugins.fixture]");
        assert!(Config::default().plugins.is_empty());
        assert!(crate::plugins::binding("nope").is_none());
    }

    #[test]
    fn github_is_a_pinned_recipe_with_only_a_host_workspace_argument() {
        let cfg = Config::load_from_str("[plugins.github]").unwrap();
        let bindings = lower(&cfg).unwrap();
        let github = &bindings["github"];
        assert_eq!(github.factory, "outrig.plugins.github:make");
        assert!(github.requires.iter().any(|r| r == "ghapi==2.1.5"));
        assert!(github.requires.iter().all(|r| r.contains("==")));
        assert!(github.kwargs.is_empty());
        assert_eq!(
            github
                .arguments(std::path::Path::new("/host/workspace"))
                .unwrap(),
            (
                serde_json::json!(["/host/workspace"]),
                serde_json::json!({})
            )
        );
        assert!(crate::plugins::names().contains(&"github"));
        assert!(Config::load_from_str("[plugins.github]\ntoken = 'not-an-option'").is_err());
    }

    #[test]
    fn a_programmatic_unknown_name_and_a_collision_are_refused() {
        let mut cfg = Config::default();
        cfg.plugins.insert("nope".into(), Plugin::default());
        assert!(matches!(
            lower(&cfg),
            Err(ConfigValidationError::UnknownPlugin { .. })
        ));
        cfg.plugins.clear();
        cfg.plugins.insert("fixture".into(), Plugin::default());
        cfg.bindings
            .insert("fixture".into(), Binding::new("m:f", "manual"));
        let error = cfg.validate(None).unwrap_err().to_string();
        assert!(
            error.contains("[plugins.fixture]") && error.contains("[bindings.fixture]"),
            "{error}"
        );
    }

    #[test]
    fn plugins_obey_binding_mount_rules() {
        let cfg =
            Config::load_from_str("[plugins.fixture]\n[workspace]\ncontainer-path = '/elsewhere'")
                .unwrap();
        let repo = tempfile::tempdir().unwrap();
        let error = cfg.validate(Some(repo.path())).unwrap_err().to_string();
        assert!(error.contains("container-path"), "{error}");
    }
}
