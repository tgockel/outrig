//! CLI-only index of operator-owned standalone image projects.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::error::{OutrigError, Result};
use outrig::config::{
    Config, ConfigSource, ConfigValidationOptions, ImageConfig, check_build_image_name,
};
use outrig::container::embedded::{StandaloneImageToml, parse_standalone_image_toml};

#[derive(Default)]
pub(crate) struct Library {
    pub projects: BTreeMap<String, Project>,
    pub warnings: Vec<String>,
}

pub(crate) struct Project {
    pub dir: PathBuf,
    pub parsed: StandaloneImageToml,
    pub image: ImageConfig,
}

pub(crate) fn root(global: &Path) -> PathBuf {
    global.parent().unwrap_or(Path::new(".")).join("images")
}

pub(crate) fn user_project(global: &Path, name: &Path) -> Result<PathBuf> {
    let name = name
        .to_str()
        .ok_or_else(|| OutrigError::Configuration("library image name must be UTF-8".into()))?;
    check_build_image_name(name).map_err(|reason| {
        OutrigError::Configuration(format!(
            "{name:?} is not a valid library image name: {reason}"
        ))
    })?;
    Ok(root(global).join(name))
}

fn load_project(dir: PathBuf) -> Result<Project> {
    let dir = std::path::absolute(dir)?;
    let path = dir.join("image.toml");
    let text = std::fs::read_to_string(&path)?;
    let parsed = parse_standalone_image_toml(&text)
        .map_err(|error| OutrigError::Configuration(error.to_string()))?;
    let image = ImageConfig::from_project(&dir, &parsed)?;
    // Reject a broken project here rather than letting an unused library entry
    // fail the consuming repository's validation.
    let mut cfg = Config::default();
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .expect("checked name");
    cfg.images.insert(name.into(), image.clone());
    cfg.validate_with(Some(&dir), ConfigValidationOptions::new().with_build())?;
    Ok(Project { dir, parsed, image })
}

impl Library {
    /// No environment lookup here: a custom global file selects exactly one
    /// library, even when that file has not been created yet.
    pub fn scan(global: Option<&Path>) -> Self {
        let mut library = Self::default();
        let Some(global) = global else { return library };
        let root = root(global);
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return library,
            Err(error) => {
                library
                    .warnings
                    .push(format!("cannot index {}: {error}", root.display()));
                return library;
            }
        };
        let mut dirs = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => dirs.push(entry.path()),
                Err(error) => library
                    .warnings
                    .push(format!("cannot index {}: {error}", root.display())),
            }
        }
        dirs.sort();
        for dir in dirs {
            let path = dir.join("image.toml");
            if !path.exists() {
                continue;
            }
            let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
                library
                    .warnings
                    .push(format!("skipping {}: name must be UTF-8", path.display()));
                continue;
            };
            if let Err(reason) = check_build_image_name(name) {
                library
                    .warnings
                    .push(format!("skipping {}: {reason}", path.display()));
                continue;
            }
            let name = name.to_owned();
            match load_project(dir) {
                Ok(project) => {
                    library.projects.insert(name, project);
                }
                Err(error) => library
                    .warnings
                    .push(format!("skipping {}: {error}", path.display())),
            }
        }
        library
    }

    pub fn inject(&mut self, cfg: &mut Config) {
        for (name, project) in &self.projects {
            if let Some(declared) = cfg.images.get(name) {
                let source = declared
                    .config_source()
                    .map(ConfigSource::config_path)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "caller configuration".into());
                self.warnings.push(format!(
                    "image {name:?} in {source} shadows {}",
                    project.dir.join("image.toml").display()
                ));
                continue;
            }
            cfg.images.insert(name.clone(), project.image.clone());
            if let Some(defaults) = &project.parsed.sidecar {
                for sidecar in cfg.sidecars.values_mut().filter(|sc| sc.image == *name) {
                    defaults.apply_project(sidecar, &project.dir);
                }
            }
        }
    }

    pub fn report(&self) {
        for warning in &self.warnings {
            crate::cli::eprint_best_effort(format_args!("[outrig] warning: {warning}\n"));
        }
    }
}

/// Pre-warm content-addressed projects, without changing standalone stable refs.
pub(crate) async fn build_user(
    global: &Path,
    name: Option<&Path>,
    no_test: bool,
    no_cache: bool,
) -> Result<()> {
    let mut signals = crate::cli::signals::Signals::install()?;
    crate::notice::with_async_notices(async {
        let result = build_user_inner(global, name, no_test, no_cache, &mut signals).await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            crate::notice::flush_async(),
        )
        .await;
        result
    })
    .await
}

async fn build_user_inner(
    global: &Path,
    name: Option<&Path>,
    no_test: bool,
    no_cache: bool,
    signals: &mut crate::cli::signals::Signals,
) -> Result<()> {
    let global_owned = global.to_path_buf();
    let library = signals
        .race_ending("the library scan", async {
            let library = tokio::task::spawn_blocking(move || Library::scan(Some(&global_owned)))
                .await
                .expect("library scan panicked");
            for warning in &library.warnings {
                crate::notice::line_async(format!("[outrig] warning: {warning}")).await;
            }
            Ok::<_, crate::error::CliError>(library)
        })
        .await?;
    let selected = if let Some(name) = name {
        user_project(global, name)?;
        let name = name.to_str().expect("validated name");
        vec![(
            name.to_owned(),
            library.projects.get(name).ok_or_else(|| {
                OutrigError::Configuration(format!(
                    "no usable library image {name:?} under {}",
                    root(global).display()
                ))
            })?,
        )]
    } else {
        library
            .projects
            .iter()
            .map(|(name, project)| (name.clone(), project))
            .collect()
    };
    for (name, project) in selected {
        let build = async {
            let tag = outrig::image::compute_tag_for(&name, &project.image, &project.dir).await?;
            if !no_cache && outrig::image::probe_cached(&tag).await? {
                crate::notice::line_async(format!("[outrig] image ready (cached: {tag})")).await;
                return Ok::<_, crate::error::CliError>(None);
            }
            crate::notice::line_async(format!("[outrig] building image {tag}")).await;
            outrig::image::build_image_for(&name, &project.image, &project.dir, &tag, no_cache)
                .await?;
            Ok(Some(tag))
        };
        let built = outrig::image::with_build_cleanup(
            signals.race_ending("the library build", Box::pin(build)),
        )
        .await?;
        if let Some(tag) = built {
            // Validation owns its cancellation so it can await container stop;
            // an outer signal race would drop that cleanup before it finishes.
            crate::image_setup::build::test_image(&tag, no_test, signals).await?;
        }
    }
    Ok(())
}

/// List without pulling or building. An unavailable engine is a cache state,
/// not a reason to hide the index.
pub(crate) async fn list(repo: &crate::paths::RepoConfig, global: Option<&Path>) -> Result<()> {
    let mut cfg = repo.load_for_build(global)?;
    crate::builtin_image::inject(&mut cfg);
    println!("NAME\tSOURCE\tSHAPE\tCACHE");
    for (name, image) in &cfg.images {
        let source = image
            .config_source()
            .map(|source| {
                let kind = match source {
                    ConfigSource::Project { .. } => "library",
                    ConfigSource::Global { .. } => "global",
                    _ => "repo",
                };
                format!("{kind}:{}", source.config_path().display())
            })
            .unwrap_or_else(|| "built-in".into());
        let shape = if image.image_name().is_some() {
            "pull"
        } else {
            "build"
        };
        let cache = match outrig::image::compute_tag_for(name, image, &repo.root).await {
            Err(error) => format!("unavailable ({error})"),
            Ok(tag) => {
                let probe = outrig::image::probe_local_image(&tag).await;
                match probe {
                    Ok(true) => format!("cached ({tag})"),
                    Ok(false) => format!("missing ({tag})"),
                    Err(error) => format!("unavailable ({error})"),
                }
            }
        };
        println!("{name}\t{source}\t{shape}\t{cache}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use outrig::config::{SidecarConfig, SidecarWorkspaceAccess};

    fn project(global: &Path, name: &str, extra: &str) -> PathBuf {
        let dir = root(global).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(
            dir.join("image.toml"),
            format!("[image]\nref = 'stable-ref'\n[mcp]\ngit = ['git-mcp']\n{extra}"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn index_is_cli_only_and_uses_exact_global_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("operator/x.toml");
        let dir = project(&global, "git-tools", "[sidecar]\nworkspace = 'ro'\n");
        let other = tmp.path().join("other/x.toml");
        project(&other, "not-visible", "");
        let repo = crate::paths::RepoConfig::at_root(tmp.path().join("repo"));
        std::fs::create_dir_all(repo.root.join(".agents/outrig")).unwrap();
        std::fs::write(
            repo.config_path(),
            r#"
            default-image = "git-tools"
            [sidecars.git]
            image = "git-tools"
        "#,
        )
        .unwrap();
        assert!(
            Config::load(&repo.root, Some(&global)).is_err(),
            "no library injection in library API"
        );
        let cfg = repo.load_for_build(Some(&global)).unwrap();
        assert_eq!(cfg.images.len(), 1);
        assert_eq!(cfg.default_image.as_deref(), Some("git-tools"));
        assert_eq!(cfg.sidecars["git"].workspace, SidecarWorkspaceAccess::Ro);
        assert_eq!(cfg.images["git-tools"].base_dir(&repo.root), dir);
        assert!(matches!(
            cfg.images["git-tools"].config_source(),
            Some(ConfigSource::Project { .. })
        ));
    }

    #[test]
    fn whole_entry_shadowing_and_malformed_projects_warn_with_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("config.toml");
        let dir = project(&global, "git-tools", "[sidecar]\nworkspace = 'ro'\n");
        let broken = project(&global, "broken", "[sidecar]\nimage = 'forbidden'\n");
        project(&global, "BadName", "");
        let mut cfg = Config::default();
        cfg.images
            .insert("git-tools".into(), ImageConfig::from_image_name("other:1"));
        cfg.sidecars
            .insert("git".into(), SidecarConfig::new("git-tools"));
        let mut library = Library::scan(Some(&global));
        library.inject(&mut cfg);
        assert_eq!(cfg.images.len(), 1);
        assert_eq!(cfg.images["git-tools"].image_name(), Some("other:1"));
        assert_eq!(cfg.sidecars["git"].workspace, SidecarWorkspaceAccess::None);
        assert!(
            library
                .warnings
                .iter()
                .any(|w| w.contains(&dir.display().to_string()) && w.contains("shadows"))
        );
        assert!(
            library
                .warnings
                .iter()
                .any(|w| w.contains(&broken.display().to_string()) && w.contains("skipping"))
        );
        assert_eq!(library.warnings.len(), 3);
    }

    #[test]
    fn repo_and_global_shadowing_report_both_files() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("operator/config.toml");
        let dir = project(&global, "git-tools", "");
        std::fs::write(&global, "[images.git-tools]\nimage-name = 'global:1'\n").unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".agents/outrig")).unwrap();
        for repo_text in ["", "[images.git-tools]\nimage-name = 'repo:1'\n"] {
            std::fs::write(crate::paths::repo_config_path(&repo), repo_text).unwrap();
            let mut cfg = Config::load_unvalidated(&repo, Some(&global)).unwrap();
            let mut library = Library::scan(Some(&global));
            library.inject(&mut cfg);
            let warning = library.warnings.last().unwrap();
            let expected = if repo_text.is_empty() {
                global.clone()
            } else {
                crate::paths::repo_config_path(&repo)
            };
            assert!(
                warning.contains(&expected.display().to_string()),
                "{warning}"
            );
            assert!(
                warning.contains(&dir.join("image.toml").display().to_string()),
                "{warning}"
            );
        }
    }

    #[tokio::test]
    async fn tags_are_shared_between_repos_and_change_with_project_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("config.toml");
        let dir = project(&global, "git-tools", "[sidecar]\nworkspace = 'ro'\n");
        let library = Library::scan(Some(&global));
        let image = &library.projects["git-tools"].image;
        let a = outrig::image::compute_tag_for("git-tools", image, Path::new("/repo-a"))
            .await
            .unwrap();
        let b = outrig::image::compute_tag_for("git-tools", image, Path::new("/repo-b"))
            .await
            .unwrap();
        assert_eq!(a, b);
        assert!(a.as_str().starts_with("git-tools:"));
        let path = dir.join("image.toml");
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("'ro'", "'rw'");
        std::fs::write(path, text).unwrap();
        let library = Library::scan(Some(&global));
        let c = outrig::image::compute_tag_for(
            "git-tools",
            &library.projects["git-tools"].image,
            Path::new("/repo-a"),
        )
        .await
        .unwrap();
        assert_ne!(a, c);
    }

    #[test]
    fn user_names_cannot_escape_the_library() {
        for name in ["../escape", "/absolute", "nested/name", "Upper", ""] {
            assert!(user_project(Path::new("/global/config.toml"), Path::new(name)).is_err());
        }
        assert_eq!(
            user_project(Path::new("/global/x.toml"), Path::new("git-tools")).unwrap(),
            Path::new("/global/images/git-tools")
        );
    }
    #[test]
    fn library_discovery_preserves_entrypoint_and_exec_semantics() {
        use outrig::config::McpServerSpec;
        use outrig::container::sidecar::plan_from_config;

        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("config.toml");
        project(&global, "git-tools", "[sidecar]\nworkspace = 'ro'\n");
        let mut cfg = Config::load_from_str(
            r#"
            [images.coding]
            image-name = "primary"
            [images.coding.mcp]
            git = { sidecar = "git" }
            [sidecars.git]
            image = "git-tools"
        "#,
        )
        .unwrap();
        Library::scan(Some(&global)).inject(&mut cfg);
        cfg.validate(None).unwrap();
        let plan = plan_from_config(&cfg, &cfg.images["coding"]);
        let sidecar = &plan.sidecars["git"];
        assert_eq!(sidecar.workspace, SidecarWorkspaceAccess::Ro);
        assert!(plan.entrypoint_server_in(sidecar).is_some());
        assert!(!plan.sidecar_honors_labels(sidecar));

        cfg.images.get_mut("coding").unwrap().mcp_mut().insert(
            "git".into(),
            McpServerSpec::exec(["mcp-server-git", "--repository", "/workspace"])
                .with_sidecar("git"),
        );
        cfg.validate(None).unwrap();
        let plan = plan_from_config(&cfg, &cfg.images["coding"]);
        let sidecar = &plan.sidecars["git"];
        assert_eq!(sidecar.workspace, SidecarWorkspaceAccess::Ro);
        assert!(plan.entrypoint_server_in(sidecar).is_none());
        assert!(plan.sidecar_honors_labels(sidecar));
    }
}
