//! Resource contracts require no Podman or FUSE.
use outrig::config::{Config, ResourceConfig, ResourcePolicy, SidecarConfig, SidecarView, merge};
use outrig::resources::ResourceSpec;
use std::path::Path;

const SLOT: &str = "[[workspace.resources]]\nname='context'\ncontainer-path='/resources/context'\nsources=['../briefs']\n";

#[test]
fn empty_defaults_round_trip_without_new_prerequisites() {
    let cfg = Config::load_from_str("").unwrap();
    assert!(cfg.workspace.resources.is_empty());
    assert!(cfg.resource_policy.is_none());
    assert!(cfg.refuse_resources("test").is_ok());
    assert!(ResourcePolicy::default().agent_roots.is_empty());
    assert_eq!(
        cfg,
        Config::load_from_str(&toml::to_string(&cfg).unwrap()).unwrap()
    );
    let policy = Config::load_from_str("[resource-policy]\nagent-roots=[]").unwrap();
    assert!(policy.refuse_resources("test").is_ok());
    assert!(policy.validate_as_repo().is_err());
}

#[test]
fn merges_concatenate_and_preserve_each_declaring_file_base() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".agents/outrig")).unwrap();
    let repo_file = repo.join(".agents/outrig/config.toml");
    let global_file = dir.path().join("global.toml");
    std::fs::write(&global_file, SLOT.replace("context", "global")).unwrap();
    std::fs::write(&repo_file, SLOT).unwrap();
    let cfg = Config::load_unvalidated(&repo, Some(&global_file)).unwrap();
    cfg.validate(None).unwrap();
    let slots = &cfg.workspace.resources;
    assert_eq!(
        slots.iter().map(ResourceConfig::name).collect::<Vec<_>>(),
        ["global", "context"]
    );
    assert_eq!(
        slots[0].resolve(Path::new("/unused")).unwrap().sources(),
        [dir.path().join("../briefs")]
    );
    assert_eq!(
        slots[1].resolve(Path::new("/unused")).unwrap().sources(),
        [repo_file.parent().unwrap().join("../briefs")]
    );
    assert_eq!(slots[0].config_source().unwrap().config_path(), global_file);
    assert_eq!(slots[1].config_source().unwrap().config_path(), repo_file);
    let err = cfg.refuse_resources("legacy").unwrap_err().to_string();
    assert!(err.contains(global_file.to_str().unwrap()), "{err}");
}

#[test]
fn duplicate_names_and_normalized_overlaps_are_not_overrides() {
    let a = Config::load_from_str(SLOT).unwrap();
    let b = Config::load_from_str(SLOT).unwrap();
    assert!(
        merge(a, b)
            .validate(None)
            .unwrap_err()
            .to_string()
            .contains("duplicate resource")
    );
    for destination in [
        "/resources/./context",
        "/resources/context/child",
        "/resources",
        "/workspace/child",
        "/workspace/../workspace",
        "/",
    ] {
        let extra =
            format!("\n[[workspace.resources]]\nname='other'\ncontainer-path={destination:?}\n");
        assert!(
            Config::load_from_str(&(SLOT.to_owned() + &extra))
                .unwrap()
                .validate(None)
                .is_err(),
            "{destination}"
        );
    }
    let static_mount =
        "\n[[workspace.mounts]]\nhost-path='/reference'\ncontainer-path='/resources'\n";
    assert!(
        Config::load_from_str(&(SLOT.to_owned() + static_mount))
            .unwrap()
            .validate(None)
            .is_err()
    );
}

#[test]
fn invalid_names_destinations_and_malformed_security_fields_are_refused() {
    for name in ["", "1docs", "../docs", "a.b", "café", &"a".repeat(65)] {
        assert!(
            ResourceSpec::new(name, "/docs", vec![], Path::new("/")).is_err(),
            "{name}"
        );
    }
    for path in [
        "relative",
        "/",
        "/a/..",
        "/a:b",
        "/outrig/python",
        "/tmp/../outrig",
    ] {
        assert!(
            ResourceSpec::new("docs", path, vec![], Path::new("/")).is_err(),
            "{path}"
        );
    }
    assert!(ResourceSpec::new("Docs-0_ok", "/outrigger", vec![], Path::new("relative")).is_err());
    assert!(ResourceSpec::new("Docs-0_ok", "/outrigger", vec![], Path::new("/")).is_ok());
    for text in [
        "[[workspace.resources]]\nname='docs'",
        "[resource-policy]\nagent-rots=[]",
        "[resource-policy]\nagent-roots=1",
        "[sidecars.s]\nimage='s'\nresources=1",
    ] {
        assert!(Config::load_from_str(text).is_err(), "{text}");
    }
}

#[test]
fn sidecars_see_only_explicit_references_and_primary_view_cannot_declare_a_list() {
    let mut cfg = Config::load_from_str(SLOT).unwrap();
    let mut sidecar = SidecarConfig::new("reader");
    cfg.sidecars.insert("reader".into(), sidecar.clone());
    cfg.validate(None).unwrap();
    sidecar.resources = vec!["context".into()];
    cfg.sidecars.insert("reader".into(), sidecar.clone());
    cfg.validate(None).unwrap();
    for references in [
        vec!["missing".into()],
        vec!["context".into(), "context".into()],
    ] {
        sidecar.resources = references;
        cfg.sidecars.insert("reader".into(), sidecar.clone());
        assert!(cfg.validate(None).is_err());
    }
    sidecar.view = SidecarView::Primary;
    sidecar.resources = vec!["context".into()];
    cfg.sidecars.insert("reader".into(), sidecar);
    assert!(cfg.validate(None).is_err());
    let text = format!("{SLOT}\n[sidecars.reader]\nimage='reader'\nview='primary'\nresources=[]\n");
    let cfg = Config::load_from_str(&text).unwrap();
    assert!(
        cfg.validate(None)
            .unwrap_err()
            .to_string()
            .contains("must not declare resources")
    );
    assert!(
        Config::load_from_str(&toml::to_string(&cfg).unwrap())
            .unwrap()
            .validate(None)
            .is_err()
    );
}

#[test]
fn policy_is_global_only_before_merge_and_never_imported_from_a_repo_value() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo.toml");
    let global = dir.path().join("global.toml");
    std::fs::write(&repo, "[resource-policy]\nagent-roots=['/']").unwrap();
    std::fs::write(&global, "[resource-policy]\nagent-roots=[]").unwrap();
    let err = Config::load_file_unvalidated(&repo, Some(&global))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("resource-policy") && err.contains(repo.to_str().unwrap()),
        "{err}"
    );
    let hostile = Config::load_from_str("[resource-policy]\nagent-roots=['/']").unwrap();
    assert!(merge(Config::default(), hostile).resource_policy.is_none());
    for key in ["org.outrig.resource-policy", "org.outrig.resources"] {
        let labels = [(key.to_owned(), "{}".into())].into();
        assert!(outrig::container::embedded::embedded_mcp_from_labels("image", &labels).is_err());
        assert!(
            outrig::container::embedded::sidecar_defaults_from_labels("image", &labels).is_err()
        );
    }
}

#[test]
fn schemas_describe_required_destination_optional_sources_and_operator_policy() {
    let schema = serde_json::to_value(schemars::schema_for!(ResourceConfig)).unwrap();
    assert!(
        schema["required"]
            .as_array()
            .unwrap()
            .contains(&"container-path".into())
    );
    assert!(
        !schema["required"]
            .as_array()
            .unwrap()
            .contains(&"sources".into())
    );
    assert_eq!(schema["additionalProperties"], false);
    assert!(schema["properties"].get("source").is_none());
    let schema = serde_json::to_value(schemars::schema_for!(ResourcePolicy)).unwrap();
    assert!(schema["properties"].get("agent-roots").is_some());
}

#[tokio::test]
async fn library_launch_refuses_before_engine_work() {
    let mut spec = outrig::LaunchSpec::from_image(
        "unavailable-image",
        Default::default(),
        tempfile::tempdir().unwrap().path().to_owned(),
    );
    spec.resources
        .push(ResourceSpec::new("docs", "/docs", vec![], Path::new("/")).unwrap());
    let err = outrig::Outrig::launch(&spec)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("resource runtime not yet available"), "{err}");
}

#[tokio::test]
async fn configured_library_launches_refuse_even_without_a_model_or_image() {
    let cfg = Config::load_from_str(SLOT).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let err = outrig::LaunchSpec::from_config(&cfg, "missing", dir.path(), dir.path().join("logs"))
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("does not support resources"), "{err}");
    let err = outrig::harness::SessionBuilder::new(cfg, None, None)
        .start()
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("does not support resources"), "{err}");
}

#[tokio::test]
async fn an_unvalidated_library_config_cannot_silently_drop_sidecar_resource_references() {
    let mut cfg = Config::default();
    let mut sidecar = SidecarConfig::new("reader");
    sidecar.resources = vec!["missing".into()];
    cfg.sidecars.insert("reader".into(), sidecar);
    let err = outrig::harness::SessionBuilder::new(cfg, None, None)
        .start()
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("unknown or repeated resource"), "{err}");
}

#[tokio::test]
async fn owner_mcp_sidecar_resources_are_refused_before_primary_start() {
    use outrig::harness::{McpServiceSpec, SessionBuilder};
    let dir = tempfile::tempdir().unwrap();
    let builder = || {
        let mut sidecar = outrig::SidecarSpec::from_image("reader", "reader-image")
            .with_server("reader", vec!["reader-server".into()]);
        sidecar.resources.push("context".into());
        SessionBuilder::new(Config::default(), None, None)
            .task("resource-test")
            .container(outrig::LaunchSpec::from_image(
                "primary-image",
                Default::default(),
                dir.path().join("logs"),
            ))
            .mcp("reader", McpServiceSpec::sidecar(sidecar))
    };
    let error = builder().check().unwrap_err().to_string();
    assert!(
        error.contains("sidecar resources require the resource runtime"),
        "{error}"
    );
    let error = builder().start().await.err().unwrap().to_string();
    assert!(
        error.contains("sidecar resources require the resource runtime"),
        "{error}"
    );
    assert!(
        !dir.path().join("logs").exists(),
        "no primary setup may precede the refusal"
    );
}

#[test]
fn resource_destinations_follow_the_binding_or_plugin_workspace() {
    for authority in [
        "[bindings.reference]\ndescription='Reference'\nfactory='reference:make'\n",
        "[plugins.host-exec]\nallow=['git']\n",
    ] {
        // Use structural resource validation here: loading a plugin package is
        // not needed to decide where the workspace would appear.
        let cfg = Config::load_from_str(&format!(
            "[workspace]\nhost-path='/srv/project'\n{authority}"
        ))
        .unwrap();
        for (path, overlap) in [("/srv/project/docs", true), ("/workspace/docs", false)] {
            let mut cfg = cfg.clone();
            cfg.workspace
                .resources
                .push(ResourceConfig::new("docs", path, vec![]));
            assert_eq!(cfg.validate(None).is_err(), overlap, "{authority} {path}");
            let error = cfg.refuse_resources("test").unwrap_err().to_string();
            assert_eq!(
                error.contains("overlaps"),
                overlap,
                "{authority} {path}: {error}"
            );
            if !overlap {
                assert!(error.contains("does not support resources"), "{error}");
            }
        }
    }
    // A hand-built relative workspace has no known destination until a base is
    // supplied. Do not invent /workspace as a reserved path in its place.
    let mut cfg = Config::load_from_str(
        "[bindings.reference]\ndescription='Reference'\nfactory='reference:make'\n",
    )
    .unwrap();
    cfg.workspace
        .resources
        .push(ResourceConfig::new("docs", "/workspace/docs", vec![]));
    let error = cfg.refuse_resources("test").unwrap_err().to_string();
    assert!(error.contains("does not support resources"), "{error}");
}

#[test]
fn relative_repo_load_stamps_absolute_origins_and_resolves_absolute_seeds() {
    let cwd = std::env::current_dir().unwrap();
    let repo = tempfile::tempdir_in(&cwd).unwrap();
    let relative = repo.path().strip_prefix(&cwd).unwrap();
    std::fs::create_dir_all(repo.path().join(".agents/outrig")).unwrap();
    std::fs::write(repo.path().join(".agents/outrig/config.toml"), SLOT).unwrap();
    let cfg = Config::load(relative, None).unwrap();
    let resource = &cfg.workspace.resources[0];
    let origin = resource.config_source().unwrap().config_path();
    assert_eq!(origin, repo.path().join(".agents/outrig/config.toml"));
    for base in [Path::new("/"), Path::new("/somewhere-else")] {
        let resolved = resource.resolve(base).unwrap();
        assert_eq!(
            resolved.sources(),
            [repo.path().join(".agents/outrig/../briefs")]
        );
        assert!(resolved.sources().iter().all(|path| path.is_absolute()));
    }
}
