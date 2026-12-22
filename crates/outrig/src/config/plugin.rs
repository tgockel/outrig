//! Plugin switches retain their source until they become ordinary bindings.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

use super::{Binding, Config, ConfigSource, ConfigValidationError};

/// One `[plugins.<name>]` table. `host-exec` requires a nonempty program allowlist.
///
/// The name selects a recipe from [`crate::plugins`]. A repository's switch requires approval
/// of that full recipe, not just of the name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Plugin {
    /// Program names granted to `host-exec`; not accepted by other plugins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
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
    for (name, plugin) in &plugins {
        if crate::plugins::binding(name).is_none() {
            return Err(D::Error::custom(unknown(name)));
        }
        check_options(name, plugin).map_err(D::Error::custom)?;
    }
    Ok(plugins)
}

fn check_options(name: &str, plugin: &Plugin) -> Result<(), String> {
    if name != "host-exec" {
        if plugin.allow.is_some() {
            return Err(format!("[plugins.{name}] does not accept allow"));
        }
    } else if plugin.allow.as_ref().is_none_or(Vec::is_empty) {
        return Err("[plugins.host-exec] requires a nonempty allow list".into());
    } else {
        for program in plugin.allow.as_ref().unwrap() {
            if program.is_empty()
                || program == "."
                || program == ".."
                || program.contains('/')
                || program.contains('\\')
                || program.contains('\0')
            {
                return Err(format!(
                    "[plugins.host-exec] invalid program name {program:?}"
                ));
            }
        }
    }
    Ok(())
}

/// Lower before any approval, retaining the enabling file, and never shadow a hand-written entry.
pub(crate) fn lower(config: &Config) -> Result<BTreeMap<String, Binding>, ConfigValidationError> {
    config
        .plugins
        .iter()
        .map(|(name, plugin)| {
            let mut binding = crate::plugins::binding(name).ok_or_else(|| unknown(name))?;
            check_options(name, plugin)
                .map_err(|error| ConfigValidationError::InvalidPluginOptions { message: error })?;
            if name == "host-exec" {
                binding.kwargs.insert(
                    "allow".into(),
                    super::FactoryValue::Array(
                        plugin
                            .allow
                            .as_ref()
                            .unwrap()
                            .iter()
                            .cloned()
                            .map(super::FactoryValue::String)
                            .collect(),
                    ),
                );
                binding.description.push_str(&format!(
                    " Allowed programs: {:?}.",
                    plugin.allow.as_ref().unwrap()
                ));
            }
            let binding_name = if name == "host-exec" {
                "host_exec"
            } else {
                name.as_str()
            };
            if config.bindings.contains_key(binding_name) {
                return Err(ConfigValidationError::InvalidPluginOptions {
                    message: format!("[plugins.{name}] and [bindings.{binding_name}] collide"),
                });
            }
            if let Some(source) = &plugin.source {
                binding.set_config_source(source.clone());
            }
            Ok((binding_name.to_owned(), binding))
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
        assert!(github.requires.iter().any(|r| r == "ghapi==2.1.11"));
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
    fn host_exec_requires_a_nonempty_allowlist_and_lowers_it_into_the_approved_recipe() {
        for text in [
            "[plugins.host-exec]",
            "[plugins.host-exec]\nallow = []",
            "[plugins.host-exec]\nallow = ['/bin/git']",
        ] {
            assert!(Config::load_from_str(text).is_err(), "{text}");
        }
        assert!(Config::load_from_str("[plugins.github]\nallow = ['git']").is_err());
        let cfg = Config::load_from_str("[plugins.host-exec]\nallow = ['git']").unwrap();
        let recipe = &lower(&cfg).unwrap()["host_exec"];
        assert_eq!(recipe.factory, "outrig.plugins.host_exec:make");
        assert!(recipe.description.contains("git"));
        assert_eq!(
            recipe
                .arguments(std::path::Path::new("/host/workspace"))
                .unwrap()
                .0,
            serde_json::json!([])
        );
        assert_eq!(
            recipe
                .arguments(std::path::Path::new("/host/workspace"))
                .unwrap()
                .1,
            serde_json::json!({"allow": ["git"]})
        );
        let changed = Config::load_from_str("[plugins.host-exec]\nallow = ['git', 'ls']").unwrap();
        assert_ne!(recipe, &lower(&changed).unwrap()["host_exec"]);
        let collision = Config::load_from_str(
            "[plugins.host-exec]\nallow = ['git']\n[bindings.host_exec]\nfactory = 'm:f'\ndescription = 'manual'",
        ).unwrap();
        assert!(
            collision
                .validate(None)
                .unwrap_err()
                .to_string()
                .contains("collide")
        );
        let mut programmatic = Config::default();
        programmatic
            .plugins
            .insert("host-exec".into(), Plugin::default());
        assert!(lower(&programmatic).is_err());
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
