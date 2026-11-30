//! Provider registry: construction, selection and fallback.
//!
//! ## Fallback semantics
//!
//! Fallback is deliberately conservative. The gateway falls back to a backup
//! provider only when a turn has not yet produced *any* streamed output. Once
//! text has been shown to the user or a tool call has been parsed, switching
//! providers mid-turn would corrupt the conversation, so the error is surfaced
//! instead. This keeps behaviour predictable and avoids duplicated side effects.

use std::{collections::BTreeMap, sync::Arc};

use crate::{
    config::{Config, ProviderConfig, ProviderKind},
    error::ProviderError,
};

use super::{
    client::Provider,
    providers::{AnthropicProvider, GeminiProvider, OpenAiProvider},
};

/// A concrete provider paired with the model to use.
#[derive(Debug, Clone)]
pub struct Target {
    pub provider: String,
    pub model: String,
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

/// Holds constructed provider instances and the fallback ordering.
#[derive(Debug)]
pub struct Registry {
    providers: BTreeMap<String, Box<dyn Provider>>,
    /// Providers that can be used as fallback, in preference order.
    fallback_order: Vec<String>,
}

impl Registry {
    /// Build every provider declared in configuration.
    ///
    /// Constructing a provider never fails: missing credentials produce an
    /// instance that reports `has_credentials() == false`, which keeps
    /// `drakon providers` informative without requiring secrets.
    pub fn from_config(config: &Config) -> Self {
        let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();

        for (name, entry) in &config.providers {
            let provider = build(name, entry);
            providers.insert(name.clone(), provider);
        }

        // Prefer providers with credentials, then configured order.
        let mut fallback_order: Vec<String> = providers.keys().cloned().collect();
        fallback_order.sort_by_key(|name| {
            let has_creds = providers
                .get(name)
                .map(|provider| provider.has_credentials())
                .unwrap_or(false);
            (!has_creds, name.clone())
        });

        Self {
            providers,
            fallback_order,
        }
    }

    pub fn get(&self, name: &str) -> Option<&dyn Provider> {
        self.providers.get(name).map(Box::as_ref)
    }

    /// Build a registry from pre-constructed providers, keyed by their names.
    ///
    /// Used by tests and by extension points that register providers outside
    /// the configuration file (for example an MCP bridge).
    pub fn from_providers(providers: Vec<Arc<dyn Provider>>) -> Self {
        let mut map: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
        for provider in providers {
            map.insert(provider.name().to_string(), Box::new(provider));
        }
        let mut fallback_order: Vec<String> = map.keys().cloned().collect();
        fallback_order.sort();
        Self {
            providers: map,
            fallback_order,
        }
    }

    pub fn names(&self) -> Vec<&str> {
        self.providers.keys().map(String::as_str).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &dyn Provider)> {
        self.providers
            .iter()
            .map(|(name, provider)| (name.as_str(), provider.as_ref()))
    }

    /// Look up a provider or produce a structured error.
    pub fn require(&self, name: &str) -> Result<&dyn Provider, ProviderError> {
        self.providers
            .get(name)
            .map(Box::as_ref)
            .ok_or_else(|| ProviderError::UnknownProvider(name.to_string()))
    }

    /// Providers to try after `primary` fails before emitting output.
    pub fn fallbacks_for(&self, primary: &str, limit: usize) -> Vec<&dyn Provider> {
        self.fallback_order
            .iter()
            .filter(|name| name.as_str() != primary)
            .filter_map(|name| self.providers.get(name).map(Box::as_ref))
            .filter(|provider| provider.has_credentials())
            .take(limit)
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

/// Construct a single provider from its configuration entry.
pub fn build(name: &str, entry: &ProviderConfig) -> Box<dyn Provider> {
    let api_key = entry.credential();
    let headers = entry.headers.clone();

    match entry.kind {
        ProviderKind::OpenAi => {
            let provider = OpenAiProvider::new(
                name,
                &entry.base_url,
                api_key,
                &entry.default_model,
                entry.models.clone(),
                headers,
                entry.timeout_secs,
            );
            // Ollama-style local endpoints frequently reject stream_options.
            let provider =
                if entry.base_url.contains("11434") || entry.base_url.contains("localhost") {
                    provider.without_stream_options()
                } else {
                    provider
                };
            Box::new(provider)
        }
        ProviderKind::Anthropic => Box::new(AnthropicProvider::new(
            name,
            &entry.base_url,
            api_key,
            &entry.default_model,
            entry.models.clone(),
            headers,
            entry.timeout_secs,
        )),
        ProviderKind::Gemini => Box::new(GeminiProvider::new(
            name,
            &entry.base_url,
            api_key,
            &entry.default_model,
            entry.models.clone(),
            headers,
            entry.timeout_secs,
        )),
        ProviderKind::Ollama => {
            // Ollama exposes an OpenAI-compatible surface; reuse the adapter.
            let provider = OpenAiProvider::new(
                name,
                &entry.base_url,
                api_key,
                &entry.default_model,
                entry.models.clone(),
                headers,
                entry.timeout_secs,
            )
            .without_stream_options();
            Box::new(provider)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn builds_every_configured_provider() {
        let registry = Registry::from_config(&Config::default());
        assert!(registry.get("openai").is_some());
        assert!(registry.get("anthropic").is_some());
        assert!(registry.get("gemini").is_some());
        assert!(registry.get("ollama").is_some());
        assert_eq!(registry.get("openai").unwrap().kind(), "openai");
        assert_eq!(registry.get("anthropic").unwrap().kind(), "anthropic");
    }

    #[test]
    fn unknown_provider_is_structured_error() {
        let registry = Registry::from_config(&Config::default());
        let error = registry.require("nope").expect_err("should fail");
        assert!(matches!(error, ProviderError::UnknownProvider(_)));
    }

    #[test]
    fn fallbacks_exclude_primary() {
        let mut config = Config::default();
        // Give anthropic a credential so it becomes a fallback candidate.
        config.providers.get_mut("anthropic").unwrap().api_key_env = Some("PATH".into()); // PATH is almost always set

        let registry = Registry::from_config(&config);
        let fallbacks = registry.fallbacks_for("openai", 3);
        assert!(fallbacks.iter().all(|provider| provider.name() != "openai"));
    }
}
