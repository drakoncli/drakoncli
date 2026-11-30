//! Filesystem locations used by DRAKON.
//!
//! All persistent state lives outside the project tree by default so that a
//! cloned repository cannot redirect DRAKON into writing somewhere unexpected.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;

fn project_dirs() -> Result<ProjectDirs> {
    ProjectDirs::from("dev", "drakoncli", "drakon")
        .context("could not determine user configuration directories")
}

/// Global configuration file, e.g. `~/.config/drakon/config.toml`.
pub fn config_file() -> Result<PathBuf> {
    Ok(project_dirs()?.config_dir().join("config.toml"))
}

/// Global data directory, e.g. `~/.local/share/drakon`.
pub fn data_dir() -> Result<PathBuf> {
    Ok(project_dirs()?.data_dir().to_path_buf())
}

/// Global state directory used for logs and caches.
pub fn state_dir() -> Result<PathBuf> {
    let dirs = project_dirs()?;
    Ok(dirs
        .state_dir()
        .map(Path::to_path_buf)
        .unwrap_or(dirs.data_dir().to_path_buf()))
}

/// Default memory database location.
pub fn memory_db() -> Result<PathBuf> {
    Ok(data_dir()?.join("memory.db"))
}

/// Default tool audit log location.
pub fn audit_log() -> Result<PathBuf> {
    Ok(state_dir()?.join("audit.log"))
}

/// Default application log location.
pub fn app_log() -> Result<PathBuf> {
    Ok(state_dir()?.join("drakon.log"))
}

/// Project-local directory holding session state for a workspace.
pub fn project_dir(workspace: &Path) -> PathBuf {
    workspace.join(".drakon")
}

/// Session transcript storage for a workspace.
pub fn sessions_dir(workspace: &Path) -> PathBuf {
    project_dir(workspace).join("sessions")
}

/// Browser profile directory, isolated per workspace.
pub fn browser_profile(workspace: &Path) -> PathBuf {
    project_dir(workspace).join("browser-profile")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_paths_are_namespaced() {
        let workspace = Path::new("/tmp/project");
        assert!(sessions_dir(workspace).starts_with("/tmp/project/.drakon"));
        assert!(browser_profile(workspace).starts_with("/tmp/project/.drakon"));
    }

    #[test]
    fn config_path_resolves() {
        let path = config_file().expect("config path");
        assert!(path.ends_with("config.toml"));
    }
}
