//! Typed configuration schema, loading, and validation.
//!
//! Configuration lives in a single TOML file in the user's config directory and
//! can be overridden with environment variables for credentials. Secrets are
//! never read from the project tree by default; only from the environment or an
//! explicitly referenced file, so a cloned repository cannot inject keys.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths;

/// The complete DRAKON configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub general: GeneralConfig,
    pub agent: AgentConfig,
    pub ui: UiConfig,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    pub permissions: PermissionConfig,
    pub memory: MemoryConfig,
    pub browser: BrowserConfig,
    pub tools: ToolsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    /// Default model, either `provider/model` or a bare model name.
    pub model: String,
    /// Provider used when `model` does not name one. May be `auto`.
    pub provider: String,
    /// How sensitive actions are approved.
    pub approval_mode: ApprovalMode,
    /// Workspace root. Defaults to the current directory, resolved to a canonical path.
    pub workspace: Option<PathBuf>,
    /// Extra context files appended to the system prompt, relative to the workspace.
    pub instructions: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// Hard cap on model/tool round trips per task.
    pub max_steps: usize,
    /// Hard cap on concurrently running sub-agents.
    pub max_parallel_agents: usize,
    /// Requested response token budget.
    pub max_output_tokens: u32,
    /// Soft budget for the whole conversation before compaction kicks in.
    pub context_budget_tokens: usize,
    /// Sampling temperature.
    pub temperature: f32,
    /// Enable dynamic sub-agent delegation.
    pub delegation: bool,
    /// Optional cap on total tool calls across a task.
    pub max_tool_calls: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub theme: String,
    pub show_timestamps: bool,
    pub mouse: bool,
    /// Collapse tool output longer than this many lines.
    pub tool_output_lines: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    /// Allow any action the static policy permits.
    Auto,
    /// Ask for confirmation on actions the policy marks as sensitive.
    #[default]
    OnRequest,
    /// Never ask; deny anything that would require confirmation.
    Strict,
}

impl ApprovalMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "allow" => Some(ApprovalMode::Auto),
            "on-request" | "ask" | "on_request" => Some(ApprovalMode::OnRequest),
            "strict" | "deny" | "never" => Some(ApprovalMode::Strict),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionLevel {
    Allow,
    #[default]
    Ask,
    Deny,
}

impl PermissionLevel {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "allow" | "yes" | "true" => Some(PermissionLevel::Allow),
            "ask" | "on-request" => Some(PermissionLevel::Ask),
            "deny" | "no" | "false" => Some(PermissionLevel::Deny),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionConfig {
    /// Tools may create or modify files inside the workspace.
    pub write: PermissionLevel,
    /// Tools may modify files outside the workspace (still requires confirmation).
    pub write_outside_workspace: bool,
    /// Arbitrary shell commands.
    pub shell: PermissionLevel,
    /// Commands that are always permitted regardless of `shell`.
    pub allow_commands: Vec<String>,
    /// Commands that are always denied.
    pub deny_commands: Vec<String>,
    /// Outgoing network access from tools (browser, HTTP fetch).
    pub network: PermissionLevel,
    /// Git operations that modify repository state (commit, checkout, reset, push).
    pub git_write: PermissionLevel,
    /// Reading files matching these globs is refused (relative to workspace root).
    pub deny_paths: Vec<String>,
    /// Absolute audit log path. Defaults to the data directory.
    pub audit_log: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    pub enabled: bool,
    /// Database path. Defaults to `<data dir>/memory.db`.
    pub path: Option<PathBuf>,
    /// Number of days to keep session memory; `0` disables pruning.
    pub retention_days: u32,
    /// Maximum number of memory rows injected into a single prompt.
    pub max_recall: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrowserConfig {
    pub enabled: bool,
    /// Executable name or absolute path. Defaults to `chromium`, then `google-chrome`.
    pub executable: Option<PathBuf>,
    /// Extra Chromium flags.
    pub args: Vec<String>,
    /// Seconds to wait for the DevTools endpoint.
    pub startup_timeout_secs: u64,
    /// Default command timeout in seconds.
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// Default tool execution timeout in seconds.
    pub timeout_secs: u64,
    /// Maximum bytes a single read/grep tool call may return.
    pub max_output_bytes: usize,
    /// Maximum file size the read tool will open.
    pub max_file_bytes: u64,
    /// Respect `.gitignore` when walking the workspace.
    pub respect_gitignore: bool,
    /// Allow tools to spawn sub-agents.
    pub delegation: bool,
}

/// A single model provider entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderConfig {
    /// Wire protocol: `openai`, `anthropic`, `gemini`, `ollama`.
    pub kind: ProviderKind,
    /// Base URL of the API.
    pub base_url: String,
    /// Environment variable holding the credential.
    pub api_key_env: Option<String>,
    /// Model to use when this provider is selected without an explicit model.
    pub default_model: String,
    /// Models known to work. Used for capability detection and auto-selection.
    pub models: Vec<String>,
    /// Per-request timeout in seconds.
    pub timeout_secs: u64,
    /// Number of retries for transient failures.
    pub max_retries: u32,
    /// Optional extra HTTP headers.
    pub headers: BTreeMap<String, String>,
    /// Whether the provider supports native tool calling.
    pub tool_calls: bool,
    /// Whether the provider reports token usage.
    pub usage: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[default]
    OpenAi,
    Anthropic,
    Gemini,
    Ollama,
}

impl ProviderKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai-compatible" | "openrouter" | "groq" | "deepseek" | "xai"
            | "mistral" | "together" | "lmstudio" => Some(ProviderKind::OpenAi),
            "anthropic" | "claude" => Some(ProviderKind::Anthropic),
            "gemini" | "google" | "google-gemini" => Some(ProviderKind::Gemini),
            "ollama" | "local" => Some(ProviderKind::Ollama),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::OpenAi => "openai",
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::Gemini => "gemini",
            ProviderKind::Ollama => "ollama",
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            agent: AgentConfig::default(),
            ui: UiConfig::default(),
            providers: default_providers(),
            permissions: PermissionConfig::default(),
            memory: MemoryConfig::default(),
            browser: BrowserConfig::default(),
            tools: ToolsConfig::default(),
        }
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            provider: "auto".into(),
            approval_mode: ApprovalMode::OnRequest,
            workspace: None,
            instructions: vec![PathBuf::from("AGENTS.md"), PathBuf::from("DRAKON.md")],
        }
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 80,
            max_parallel_agents: 3,
            max_output_tokens: 8192,
            context_budget_tokens: 96_000,
            temperature: 0.2,
            delegation: true,
            max_tool_calls: 200,
        }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            show_timestamps: true,
            mouse: true,
            tool_output_lines: 12,
        }
    }
}

impl Default for PermissionConfig {
    fn default() -> Self {
        Self {
            write: PermissionLevel::Allow,
            write_outside_workspace: false,
            shell: PermissionLevel::Ask,
            allow_commands: vec![
                "cargo *".into(),
                "rustc *".into(),
                "rustfmt *".into(),
                "git status*".into(),
                "git diff*".into(),
                "git log*".into(),
                "git show*".into(),
                "ls *".into(),
                "pwd".into(),
                "cat *".into(),
                "head *".into(),
                "tail *".into(),
                "wc *".into(),
                "rg *".into(),
                "grep *".into(),
                "find *".into(),
                "echo *".into(),
            ],
            deny_commands: vec![
                "rm -rf /*".into(),
                "rm -rf ~*".into(),
                ":(){*".into(),
                "shutdown*".into(),
                "reboot*".into(),
                "mkfs*".into(),
                "dd if=*of=/dev/*".into(),
            ],
            network: PermissionLevel::Ask,
            git_write: PermissionLevel::Ask,
            deny_paths: vec![
                ".git/objects/**".into(),
                ".env".into(),
                ".env.local".into(),
                "id_rsa".into(),
                "id_ed25519".into(),
            ],
            audit_log: None,
        }
    }
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: None,
            retention_days: 90,
            max_recall: 8,
        }
    }
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            executable: None,
            args: vec!["--headless=new".into()],
            startup_timeout_secs: 15,
            timeout_secs: 30,
        }
    }
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 120,
            max_output_bytes: 256 * 1024,
            max_file_bytes: 4 * 1024 * 1024,
            respect_gitignore: true,
            delegation: true,
        }
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: ProviderKind::OpenAi,
            base_url: "https://api.openai.com/v1".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
            default_model: "gpt-4o-mini".into(),
            models: vec!["gpt-4o".into(), "gpt-4o-mini".into()],
            timeout_secs: 120,
            max_retries: 3,
            headers: BTreeMap::new(),
            tool_calls: true,
            usage: true,
        }
    }
}

fn default_providers() -> BTreeMap<String, ProviderConfig> {
    let mut providers = BTreeMap::new();
    providers.insert(
        "openai".into(),
        ProviderConfig {
            kind: ProviderKind::OpenAi,
            base_url: "https://api.openai.com/v1".into(),
            api_key_env: Some("OPENAI_API_KEY".into()),
            default_model: "gpt-4o".into(),
            models: vec!["gpt-4o".into(), "gpt-4o-mini".into(), "gpt-4.1".into()],
            ..ProviderConfig::default()
        },
    );
    providers.insert(
        "anthropic".into(),
        ProviderConfig {
            kind: ProviderKind::Anthropic,
            base_url: "https://api.anthropic.com/v1".into(),
            api_key_env: Some("ANTHROPIC_API_KEY".into()),
            default_model: "claude-sonnet-4-20250514".into(),
            models: vec![
                "claude-sonnet-4-20250514".into(),
                "claude-opus-4-20250514".into(),
                "claude-3-5-haiku-20241022".into(),
            ],
            ..ProviderConfig::default()
        },
    );
    providers.insert(
        "deepseek".into(),
        ProviderConfig {
            kind: ProviderKind::OpenAi,
            base_url: "https://api.deepseek.com/v1".into(),
            api_key_env: Some("DEEPSEEK_API_KEY".into()),
            default_model: "deepseek-chat".into(),
            models: vec!["deepseek-chat".into(), "deepseek-reasoner".into()],
            ..ProviderConfig::default()
        },
    );
    providers.insert(
        "gemini".into(),
        ProviderConfig {
            kind: ProviderKind::Gemini,
            base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            api_key_env: Some("GEMINI_API_KEY".into()),
            default_model: "gemini-2.0-flash".into(),
            models: vec!["gemini-2.0-flash".into(), "gemini-1.5-pro".into()],
            ..ProviderConfig::default()
        },
    );
    providers.insert(
        "ollama".into(),
        ProviderConfig {
            kind: ProviderKind::Ollama,
            base_url: "http://localhost:11434/v1".into(),
            api_key_env: None,
            default_model: "qwen2.5-coder:7b".into(),
            models: vec![],
            tool_calls: true,
            usage: false,
            ..ProviderConfig::default()
        },
    );
    providers
}

/// Resolved, validated configuration with the workspace root pinned.
#[derive(Debug, Clone)]
pub struct Settings {
    pub config: Config,
    pub workspace: PathBuf,
    pub config_file: Option<PathBuf>,
}

impl Settings {
    /// Load configuration from disk (or defaults) and resolve the workspace.
    pub fn load() -> Result<Self> {
        let path = paths::config_file()?;
        let mut config = if path.exists() {
            let contents = fs::read_to_string(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            toml::from_str(&contents)
                .with_context(|| format!("invalid configuration in {}", path.display()))?
        } else {
            Config::default()
        };

        config.apply_env_overrides()?;
        config.validate()?;

        let workspace = match config.general.workspace.clone() {
            Some(path) => path,
            None => env::current_dir().context("could not determine the current directory")?,
        };
        let workspace = canonical_workspace(&workspace)?;

        Ok(Self {
            config,
            workspace,
            config_file: path.exists().then_some(path),
        })
    }

    /// Load from an explicit config file, for tests and `--config`.
    pub fn load_from(path: &Path, workspace: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut config: Config = toml::from_str(&contents)
            .with_context(|| format!("invalid configuration in {}", path.display()))?;
        config.apply_env_overrides()?;
        config.validate()?;
        Ok(Self {
            config,
            workspace: canonical_workspace(workspace)?,
            config_file: Some(path.to_path_buf()),
        })
    }

    /// Persist the current configuration back to `config_file`, if one is set.
    ///
    /// Returns `Ok(true)` if written, or `Ok(false)` when running from defaults
    /// without a backing file.
    pub fn save(&self) -> Result<bool> {
        let Some(path) = &self.config_file else {
            return Ok(false);
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let contents = self.config.to_toml()?;
        fs::write(path, contents).with_context(|| format!("failed to write {}", path.display()))?;
        Ok(true)
    }

    pub fn providers(&self) -> &BTreeMap<String, ProviderConfig> {
        &self.config.providers
    }

    /// Build settings with defaults rooted at `workspace`, for sub-agents and
    /// tests that do not need a config file.
    pub fn from_workspace(workspace: &Path) -> Self {
        Self {
            config: Config::default(),
            workspace: workspace.to_path_buf(),
            config_file: None,
        }
    }

    /// Resolve which provider/model pair to use.
    ///
    /// Resolution order:
    /// 1. `provider/model` in `general.model`
    /// 2. `general.provider` when it names a concrete provider
    /// 3. the first provider that has credentials available
    pub fn resolve_target(&self) -> Result<(String, String)> {
        let model = self.config.general.model.trim();
        if let Some((provider, rest)) = model.split_once('/') {
            if self.config.providers.contains_key(provider) {
                return Ok((provider.to_string(), rest.to_string()));
            }
        }

        let provider_hint = self.config.general.provider.trim();
        if !provider_hint.is_empty() && provider_hint != "auto" {
            if let Some(entry) = self.config.providers.get(provider_hint) {
                let model = if model.is_empty() {
                    entry.default_model.clone()
                } else {
                    model.to_string()
                };
                return Ok((provider_hint.to_string(), model));
            }
            // A bare model name may have been supplied as the provider field.
            if model.is_empty() {
                return Err(anyhow::anyhow!(
                    "unknown provider `{provider_hint}`; run `drakon providers` to list configured providers"
                ));
            }
        }

        if !model.is_empty() {
            // Find the provider that advertises this model.
            for (name, entry) in &self.config.providers {
                if entry.models.iter().any(|m| m == model) {
                    return Ok((name.clone(), model.to_string()));
                }
            }
        }

        for (name, entry) in &self.config.providers {
            if entry.credential().is_some() || entry.kind == ProviderKind::Ollama {
                let model = if model.is_empty() {
                    entry.default_model.clone()
                } else {
                    model.to_string()
                };
                return Ok((name.clone(), model));
            }
        }

        Err(anyhow::anyhow!(
            "no provider credentials found; set OPENAI_API_KEY, ANTHROPIC_API_KEY, GEMINI_API_KEY or DEEPSEEK_API_KEY, or configure a local Ollama endpoint"
        ))
    }
}

impl ProviderConfig {
    /// Look up the credential from the configured environment variable.
    pub fn credential(&self) -> Option<String> {
        let var = self.api_key_env.as_ref()?;
        env::var(var).ok().filter(|value| !value.trim().is_empty())
    }
}

impl Config {
    /// Environment overrides for credentials-free operations and CI.
    fn apply_env_overrides(&mut self) -> Result<()> {
        if let Ok(model) = env::var("DRAKON_MODEL") {
            if !model.trim().is_empty() {
                self.general.model = model;
            }
        }
        if let Ok(provider) = env::var("DRAKON_PROVIDER") {
            if !provider.trim().is_empty() {
                self.general.provider = provider;
            }
        }
        if let Ok(mode) = env::var("DRAKON_APPROVAL") {
            match ApprovalMode::parse(&mode) {
                Some(parsed) => self.general.approval_mode = parsed,
                None => anyhow::bail!(
                    "DRAKON_APPROVAL must be one of auto, on-request, strict (got `{mode}`)"
                ),
            }
        }

        // Generic OpenAI-compatible endpoint override.
        if let Ok(base_url) = env::var("OPENAI_BASE_URL") {
            if let Some(entry) = self.providers.get_mut("openai") {
                entry.base_url = base_url;
            }
        }

        Ok(())
    }

    /// Reject configurations that cannot work, with actionable messages.
    pub fn validate(&mut self) -> Result<()> {
        if self.agent.max_steps == 0 {
            anyhow::bail!("agent.max_steps must be greater than 0");
        }
        if self.agent.max_parallel_agents == 0 {
            anyhow::bail!("agent.max_parallel_agents must be greater than 0");
        }
        if self.agent.max_output_tokens == 0 {
            anyhow::bail!("agent.max_output_tokens must be greater than 0");
        }
        if !(0.0..=2.0).contains(&self.agent.temperature) {
            anyhow::bail!("agent.temperature must be between 0.0 and 2.0");
        }
        if self.tools.timeout_secs == 0 {
            anyhow::bail!("tools.timeout_secs must be greater than 0");
        }

        for (name, provider) in &self.providers {
            if provider.base_url.trim().is_empty() {
                anyhow::bail!("providers.{name}.base_url must not be empty");
            }
            if provider.timeout_secs == 0 {
                anyhow::bail!("providers.{name}.timeout_secs must be greater than 0");
            }
            if provider.default_model.trim().is_empty() {
                anyhow::bail!("providers.{name}.default_model must not be empty");
            }
        }

        if self.providers.is_empty() {
            anyhow::bail!("at least one provider must be configured");
        }

        Ok(())
    }

    /// Serialize for `drakon config show` and `drakon init`.
    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }
}

fn canonical_workspace(path: &Path) -> Result<PathBuf> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("workspace `{}` does not exist", path.display()))?;
    if !canonical.is_dir() {
        anyhow::bail!("workspace `{}` is not a directory", canonical.display());
    }
    Ok(canonical)
}

/// Write the default configuration, refusing to clobber an existing file.
pub fn write_default(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        anyhow::bail!("configuration already exists at {}", path.display());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let contents = Config::default().to_toml()?;
    fs::write(path, contents).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_round_trips() {
        let config = Config::default();
        let serialized = config.to_toml().expect("serialize config");
        let parsed: Config = toml::from_str(&serialized).expect("parse config");

        assert_eq!(parsed.agent.max_steps, 80);
        assert_eq!(parsed.general.provider, "auto");
        assert!(parsed.providers.contains_key("openai"));
        assert_eq!(parsed.general.approval_mode, ApprovalMode::OnRequest);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let text = r#"
[general]
provider = "openai"
typo_field = true
"#;
        assert!(toml::from_str::<Config>(text).is_err());
    }

    #[test]
    fn approval_mode_parses_variants() {
        assert_eq!(ApprovalMode::parse("auto"), Some(ApprovalMode::Auto));
        assert_eq!(ApprovalMode::parse("ASK"), Some(ApprovalMode::OnRequest));
        assert_eq!(ApprovalMode::parse("strict"), Some(ApprovalMode::Strict));
        assert_eq!(ApprovalMode::parse("bogus"), None);
    }

    #[test]
    fn permission_level_parses_variants() {
        assert_eq!(
            PermissionLevel::parse("allow"),
            Some(PermissionLevel::Allow)
        );
        assert_eq!(PermissionLevel::parse("ask"), Some(PermissionLevel::Ask));
        assert_eq!(PermissionLevel::parse("deny"), Some(PermissionLevel::Deny));
        assert_eq!(PermissionLevel::parse("maybe"), None);
    }

    #[test]
    fn resolve_target_prefers_explicit_provider_model() {
        let config = Config {
            general: GeneralConfig {
                model: "anthropic/claude-sonnet-4-20250514".into(),
                ..GeneralConfig::default()
            },
            ..Config::default()
        };
        let settings = Settings {
            config,
            workspace: PathBuf::from("/tmp"),
            config_file: None,
        };
        let (provider, model) = settings.resolve_target().expect("resolve");
        assert_eq!(provider, "anthropic");
        assert_eq!(model, "claude-sonnet-4-20250514");
    }

    #[test]
    fn validate_rejects_zero_steps() {
        let mut config = Config::default();
        config.agent.max_steps = 0;
        assert!(config.validate().is_err());
    }
}
