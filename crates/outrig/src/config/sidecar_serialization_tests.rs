//! Declaration intent survives saving and loading public configuration values.
use super::*;

fn round_trips(sidecar: &SidecarConfig) -> Vec<SidecarConfig> {
    let mut config = Config::default();
    config.sidecars.insert("tools".into(), sidecar.clone());
    let toml_config: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    let json_config: Config =
        serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
    vec![
        toml::from_str(&toml::to_string(sidecar).unwrap()).unwrap(),
        serde_json::from_value(serde_json::to_value(sidecar).unwrap()).unwrap(),
        toml_config.sidecars["tools"].clone(),
        json_config.sidecars["tools"].clone(),
    ]
}

#[test]
fn sidecar_serde_preserves_omissions_and_explicit_default_overrides() {
    let workspace_defaults: SidecarDefaults = toml::from_str(
        r#"
        args = ["/workspace"]
        workspace = "ro"
        [[mounts]]
        host-path = "cache"
        container-path = "/cache"
        [security]
        cap-add = ["SYS_ADMIN"]
    "#,
    )
    .unwrap();
    let view_defaults: SidecarDefaults = toml::from_str("view = 'primary'").unwrap();
    for text in [
        "image = 'tools'",
        "image = 'tools'\nargs = []\nmounts = []\nsecurity = {}",
        "image = 'tools'\nworkspace = 'none'\nview = 'none'",
        "image = 'tools'\nstart = 'auto'\non-failure = 'abort'",
    ] {
        let original: SidecarConfig = toml::from_str(text).unwrap();
        for defaults in [&workspace_defaults, &view_defaults] {
            let mut expected = original.clone();
            defaults.apply_project(&mut expected, Path::new("/library/tools"));
            for mut loaded in round_trips(&original) {
                assert_eq!(loaded.declared, original.declared, "{text}");
                defaults.apply_project(&mut loaded, Path::new("/library/tools"));
                assert_eq!(loaded, expected, "{text}");
            }
        }
    }
    // Assert the wire shape too: omitted defaults must not become declarations.
    let omitted = SidecarConfig::new("tools");
    assert_eq!(
        serde_json::to_value(&omitted).unwrap(),
        serde_json::json!({"image": "tools"})
    );
    let explicit: SidecarConfig =
        toml::from_str("image = 'tools'\nargs = []\nmounts = []\nsecurity = {}").unwrap();
    let json = serde_json::to_value(&explicit).unwrap();
    for key in ["args", "mounts", "security"] {
        assert!(json.get(key).is_some(), "{json}");
    }
}

#[test]
fn sidecar_serde_keeps_programmatic_nondefaults_and_inherited_values() {
    let mut sidecar = SidecarConfig::new("tools");
    sidecar.workspace = SidecarWorkspaceAccess::Rw;
    sidecar.args = vec!["--stdio".into()];
    sidecar.security.cap_add = vec!["NET_RAW".into()];
    sidecar.start = SidecarStart::Manual;
    sidecar.on_failure = SidecarOnFailure::Warn;
    for loaded in round_trips(&sidecar) {
        assert_eq!(loaded, sidecar);
    }

    let defaults: SidecarDefaults =
        toml::from_str("workspace = 'none'\nargs = []\nmounts = []\nsecurity = {}").unwrap();
    let mut inherited = SidecarConfig::new("tools");
    defaults.apply_project(&mut inherited, Path::new("/library/tools"));
    let lower: SidecarDefaults = toml::from_str("workspace = 'rw'\nargs = ['fallback']").unwrap();
    for mut loaded in round_trips(&inherited) {
        lower.apply_label(&mut loaded);
        assert_eq!(loaded, inherited);
    }
}
