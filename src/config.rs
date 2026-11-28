use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub agent: AgentConfig,
    pub ui: UiConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub provider: String,
    pub approval_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub max_steps: usize,
    pub max_parallel_agents: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: String,
    pub show_timestamps: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            agent: AgentConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            provider: "auto".into(),
            approval_mode: "on-request".into(),
        }
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 80,
            max_parallel_agents: 3,
        }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            show_timestamps: true,
        }
    }
}

pub fn config_path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("dev", "drakoncli", "drakon")
        .context("could not determine the user config directory")?;
    Ok(dirs.config_dir().join("config.toml"))
}

pub fn load() -> Result<Config> {
    let path = config_path()?;
    if !path.exists() {
        return Ok(Config::default());
    }

    let contents = fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    toml::from_str(&contents)
        .with_context(|| format!("invalid configuration in {}", path.display()))
}

pub fn write_default() -> Result<PathBuf> {
    let path = config_path()?;
    if path.exists() {
        anyhow::bail!("configuration already exists at {}", path.display());
    }

    let parent = path.parent().context("config path has no parent")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;

    let contents = toml::to_string_pretty(&Config::default())
        .context("failed to serialize default configuration")?;
    fs::write(&path, contents)
        .with_context(|| format!("failed to write {}", path.display()))?;

    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_serializes_and_deserializes() {
        let config = Config::default();
        let serialized = toml::to_string(&config).expect("serialize config");
        let parsed: Config = toml::from_str(&serialized).expect("parse config");

        assert_eq!(parsed.agent.max_steps, 80);
        assert_eq!(parsed.general.provider, "auto");
    }
}
