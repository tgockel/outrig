//! Location rows shared by the legacy run and MCP startup banners.

use std::fmt::Write;
use std::path::Path;

use outrig::error::IoPathExt;

use crate::error::Result;
use crate::paths::RepoConfig;

/// Capture beside config loading, not after image work that may take minutes.
/// An absent default file contributes no config; an empty file still counts.
pub(super) fn config_row(repo: &RepoConfig, global: Option<&Path>) -> Result<String> {
    let repo_path = repo.config_path();
    let mut row = String::from("[outrig] config:            ");
    if repo_path.exists() {
        let path = std::path::absolute(&repo_path).path_ctx("resolve", &repo_path)?;
        let _ = write!(row, "{}", path.display());
    } else {
        row.push_str("none");
    }
    if let Some(global) = global.filter(|path| path.exists()) {
        let path = std::path::absolute(global).path_ctx("resolve", global)?;
        let _ = write!(row, " (+ {})", path.display());
    }
    row.push('\n');
    Ok(row)
}

/// The primary's resolved mount, not a fresh resolution of the config.
/// Attaching creates no mount, and the borrowed container's mounts are not inspected.
pub(super) fn workspace_row(workspace: Option<(&Path, &Path)>) -> String {
    match workspace {
        Some((host, container)) => format!(
            "[outrig] workspace:         {} -> {} (rw)\n",
            host.display(),
            container.display()
        ),
        None => "[outrig] workspace:         not inspected (attached container)\n".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Empty files count as read, even though they contribute no settings.
        std::fs::write(path, "").unwrap();
    }

    #[test]
    fn config_rows_cover_present_and_absent_repo_and_global_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = RepoConfig::at_root(dir.path().join("repo"));
        let repo_path = repo.config_path();
        let global = dir.path().join("global/config.toml");
        assert_eq!(
            config_row(&repo, None).unwrap(),
            "[outrig] config:            none\n"
        );
        assert_eq!(
            config_row(&repo, Some(&global)).unwrap(),
            "[outrig] config:            none\n"
        );
        write(&global);
        assert_eq!(
            config_row(&repo, Some(&global)).unwrap(),
            format!(
                "[outrig] config:            none (+ {})\n",
                global.display()
            )
        );
        write(&repo_path);
        assert_eq!(
            config_row(&repo, None).unwrap(),
            format!("[outrig] config:            {}\n", repo_path.display())
        );
        assert_eq!(
            config_row(&repo, Some(&global)).unwrap(),
            format!(
                "[outrig] config:            {} (+ {})\n",
                repo_path.display(),
                global.display()
            )
        );
    }

    #[test]
    fn explicit_config_replaces_the_repo_file_and_paths_are_absolute() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let root = dir.path().join("repo");
        let own = RepoConfig::at_root(root.clone()).config_path();
        write(&own);
        let explicit = dir.path().join("elsewhere/custom.toml");
        let global = dir.path().join("global.toml");
        write(&explicit);
        write(&global);
        let cwd = std::env::current_dir().unwrap();
        let repo = RepoConfig {
            root,
            file: Some(explicit.strip_prefix(&cwd).unwrap().to_path_buf()),
        };
        let row = config_row(&repo, Some(global.strip_prefix(&cwd).unwrap())).unwrap();
        assert_eq!(
            row,
            format!(
                "[outrig] config:            {} (+ {})\n",
                explicit.display(),
                global.display()
            )
        );
        assert!(!row.contains(&own.display().to_string()));
    }

    #[test]
    fn a_global_config_need_not_be_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let repo = RepoConfig::at_root(dir.path().to_path_buf());
        assert_eq!(
            config_row(&repo, Some(Path::new("/dev/null"))).unwrap(),
            "[outrig] config:            none (+ /dev/null)\n"
        );
    }

    #[test]
    fn workspace_row_uses_both_resolved_paths() {
        assert_eq!(
            workspace_row(Some((Path::new("/host/my project"), Path::new("/src")))),
            "[outrig] workspace:         /host/my project -> /src (rw)\n"
        );
    }

    #[test]
    fn attaching_does_not_claim_a_mount_was_created_or_inspected() {
        assert_eq!(
            workspace_row(None),
            "[outrig] workspace:         not inspected (attached container)\n"
        );
    }
}
