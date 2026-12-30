//! Web search settings: which engines are enabled, the strategy, and per-provider keys.
//!
//! Stored as one JSON row in `service_settings` under `web_search`. Defaults apply when
//! the row is absent (old databases) or unreadable — an unparseable row must never make
//! the settings page or the search tool unusable; it falls back to the shipped defaults
//! and logs a warning, same reasoning as `read_proxy_settings`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    search::{catalog_entries, default_enabled_ids, AuthKind},
    store::{
        now_ms, CustomSearchProvider, SearchStrategy, Store, WebSearchProviderView,
        WebSearchSettingsInput, WebSearchSettingsView,
    },
    Error, Result,
};

const WEB_SEARCH_SETTINGS_KEY: &str = "web_search";

/// Persisted form. `keys` holds plaintext provider credentials and stays server-side:
/// `web_search_settings()` keeps it in `WebSearchSettings` for the search path, while
/// the control API only ever returns `WebSearchSettingsView` (booleans per provider).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchSettings {
    #[serde(default)]
    pub strategy: SearchStrategy,
    /// Enabled catalog ids, in no particular order.
    #[serde(default)]
    pub enabled: Vec<String>,
    /// Preferred engine for single-engine mode. Falls back to the first eligible
    /// enabled engine when absent or not eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_provider: Option<String>,
    /// Provider id → API key. Only providers that accept a key have entries here.
    #[serde(default)]
    pub keys: BTreeMap<String, String>,
    /// 用户自定义的 REST 搜索源列表（按用户顺序）。
    #[serde(default)]
    pub custom_providers: Vec<CustomSearchProvider>,
}

impl std::fmt::Debug for WebSearchSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSearchSettings")
            .field("strategy", &self.strategy)
            .field("enabled", &self.enabled)
            .field("single_provider", &self.single_provider)
            .field("key_providers", &self.keys.keys().collect::<Vec<_>>())
            .field("custom_providers", &self.custom_providers)
            .finish()
    }
}

impl WebSearchSettings {
    fn with_defaults() -> Self {
        Self {
            strategy: SearchStrategy::default(),
            enabled: default_enabled_ids()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            single_provider: None,
            keys: BTreeMap::new(),
            custom_providers: Vec::new(),
        }
    }

    fn is_known(&self, id: &str) -> bool {
        catalog_entries().iter().any(|entry| entry.id == id)
            || self.custom_providers.iter().any(|entry| entry.id == id)
    }

    /// Validate and normalise. Unknown ids are errors, not silently dropped: a typo in a
    /// settings write should be loud.
    fn validated(mut self) -> Result<Self> {
        if self.custom_providers.len() > 32 {
            return Err(Error::Config(
                "at most 32 custom web search providers are supported".into(),
            ));
        }
        let mut custom_ids = std::collections::HashSet::new();
        let mut normalized = Vec::with_capacity(self.custom_providers.len());
        for provider in self.custom_providers {
            let provider = provider.normalized();
            provider.validate()?;
            if !custom_ids.insert(provider.id.clone()) {
                return Err(Error::Config(format!(
                    "duplicate custom web search provider id: {}",
                    provider.id
                )));
            }
            normalized.push(provider);
        }
        self.custom_providers = normalized;
        let entries = catalog_entries();
        for id in &self.enabled {
            if !self.is_known(id) {
                return Err(Error::Config(format!("unknown web search engine: {id}")));
            }
        }
        if let Some(provider) = &self.single_provider {
            if !self.is_known(provider) {
                return Err(Error::Config(format!(
                    "unknown single web search engine: {provider}"
                )));
            }
        }
        // An engine that never takes a key must not accumulate one.
        self.keys.retain(|id, key| {
            !key.trim().is_empty()
                && (entries.iter().any(|e| e.id == id && e.accepts_key)
                    || self
                        .custom_providers
                        .iter()
                        .any(|e| e.id == *id && e.accepts_key()))
        });
        for key in self.keys.values_mut() {
            *key = key.trim().to_owned();
        }
        self.enabled.sort();
        self.enabled.dedup();
        Ok(self)
    }

    /// Stored plaintext credential for one provider. Server-side callers only; never
    /// expose in a view or log.
    pub fn key(&self, id: &str) -> Option<&str> {
        self.keys
            .get(id)
            .map(|key| key.trim())
            .filter(|key| !key.is_empty())
    }

    /// Enabled and eligible engines: built-in in catalog order, then custom in user order.
    pub(crate) fn eligible_ids(&self) -> Vec<String> {
        let entries = catalog_entries();
        let mut ids = entries
            .into_iter()
            .filter(|entry| self.enabled.iter().any(|id| id == entry.id))
            .filter(|entry| entry.eligible(self.key(entry.id).is_some()))
            .map(|entry| entry.id.to_owned())
            .collect::<Vec<_>>();
        for provider in &self.custom_providers {
            if self.enabled.iter().any(|id| id == &provider.id)
                && (!provider.accepts_key() || self.key(&provider.id).is_some())
            {
                ids.push(provider.id.clone());
            }
        }
        ids
    }

    /// The view returned to the desktop: credentials become booleans.
    pub(crate) fn view(&self) -> WebSearchSettingsView {
        let entries = catalog_entries();
        let mut providers = entries
            .iter()
            .map(|entry| WebSearchProviderView {
                id: entry.id.to_owned(),
                name: entry.id.to_owned(),
                kind: entry.kind.to_owned(),
                requires_key: entry.auth == AuthKind::Required,
                keyless_allowed: matches!(entry.auth, AuthKind::Optional | AuthKind::None),
                accepts_key: entry.accepts_key,
                key_configured: entry.accepts_key && self.key(entry.id).is_some(),
                enabled: self.enabled.iter().any(|id| id == entry.id),
                docs_url: entry.docs_url.to_owned(),
                default_enabled: entry.default_enabled,
                custom: false,
            })
            .collect::<Vec<_>>();
        providers.extend(self.custom_providers.iter().map(|provider| {
            let accepts_key = provider.accepts_key();
            WebSearchProviderView {
                id: provider.id.clone(),
                name: provider.name.clone(),
                kind: "api".to_owned(),
                requires_key: accepts_key,
                keyless_allowed: !accepts_key,
                accepts_key,
                key_configured: accepts_key && self.key(&provider.id).is_some(),
                enabled: self.enabled.iter().any(|id| id == &provider.id),
                docs_url: provider.url.clone(),
                default_enabled: false,
                custom: true,
            }
        }));
        WebSearchSettingsView {
            strategy: self.strategy,
            enabled: entries
                .iter()
                .map(|entry| entry.id)
                .chain(self.custom_providers.iter().map(|entry| entry.id.as_str()))
                .filter(|id| self.enabled.iter().any(|enabled| enabled == id))
                .map(str::to_owned)
                .collect(),
            single_provider: self
                .single_provider
                .as_deref()
                .filter(|id| self.is_known(id))
                .map(str::to_owned),
            providers,
            custom_providers: self.custom_providers.clone(),
        }
    }
}

fn read_settings(value: &str) -> WebSearchSettings {
    serde_json::from_str(value).unwrap_or_else(|error| {
        tracing::warn!(%error, "ignoring unreadable web search settings; using defaults");
        WebSearchSettings::with_defaults()
    })
}

/// What actually goes into `service_settings.value_json`. Separate from the deserialization
/// struct so the write side is explicit and can never accidentally serialise a view.
#[derive(Serialize)]
struct PersistedWebSearch<'a> {
    strategy: SearchStrategy,
    enabled: &'a [String],
    single_provider: Option<&'a str>,
    keys: &'a BTreeMap<String, String>,
    custom_providers: &'a [CustomSearchProvider],
}

impl<'a> From<&'a WebSearchSettings> for PersistedWebSearch<'a> {
    fn from(settings: &'a WebSearchSettings) -> Self {
        Self {
            strategy: settings.strategy,
            enabled: &settings.enabled,
            single_provider: settings.single_provider.as_deref(),
            keys: &settings.keys,
            custom_providers: &settings.custom_providers,
        }
    }
}

impl Store {
    /// Resolved settings including plaintext keys — server-side only (search path and
    /// settings writers). The control API must use `web_search_settings_view()`.
    pub async fn web_search_settings(&self) -> Result<WebSearchSettings> {
        let row: Option<String> =
            sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key = ?")
                .bind(WEB_SEARCH_SETTINGS_KEY)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row
            .as_deref()
            .map_or_else(WebSearchSettings::with_defaults, read_settings))
    }

    pub async fn web_search_settings_view(&self) -> Result<WebSearchSettingsView> {
        Ok(self.web_search_settings().await?.view())
    }

    pub async fn set_web_search_settings(
        &self,
        input: WebSearchSettingsInput,
    ) -> Result<WebSearchSettingsView> {
        let _write = self.writes.lock().await;
        let existing = self.web_search_settings().await?;
        let next_custom = input
            .custom_providers
            .unwrap_or_else(|| existing.custom_providers.clone());
        let next_custom = WebSearchSettings {
            strategy: input.strategy,
            enabled: Vec::new(),
            single_provider: None,
            keys: BTreeMap::new(),
            custom_providers: next_custom,
        }
        .validated()?
        .custom_providers;
        let known_next = |id: &str| {
            catalog_entries().iter().any(|entry| entry.id == id)
                || next_custom.iter().any(|entry| entry.id == id)
        };
        let known_existing = |id: &str| {
            known_next(id) || existing.custom_providers.iter().any(|entry| entry.id == id)
        };
        let mut keys = existing.keys.clone();
        for id in &input.clear_keys {
            if !known_existing(id) {
                return Err(Error::Config(format!("unknown web search engine: {id}")));
            }
            keys.remove(id);
        }
        for (id, key) in &input.keys {
            if !known_next(id) {
                return Err(Error::Config(format!("unknown web search engine: {id}")));
            }
            let trimmed = key.trim();
            // Empty on update keeps the stored credential (same rule as model keys).
            if !trimmed.is_empty() {
                keys.insert(id.clone(), trimmed.to_owned());
            }
        }
        let settings = WebSearchSettings {
            strategy: input.strategy,
            enabled: input.enabled,
            single_provider: input.single_provider.filter(|id| !id.is_empty()),
            keys,
            custom_providers: next_custom,
        }
        .validated()?;
        let json = serde_json::to_string(&PersistedWebSearch::from(&settings))?;
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, ?) \
             ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
        )
        .bind(WEB_SEARCH_SETTINGS_KEY)
        .bind(json)
        .bind(now_ms())
        .execute(&self.pool)
        .await?;
        Ok(settings.view())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_keep_the_shipped_enabled_set_and_no_keys() {
        let settings = WebSearchSettings::with_defaults();
        let enabled = settings.eligible_ids();
        assert!(
            enabled.iter().any(|id| id == "bing") && enabled.iter().any(|id| id == "wikipedia"),
            "{enabled:?}"
        );
        // Keyed commercial providers and fragile scrapers are off at first boot.
        for id in [
            "deepseek",
            "tavily",
            "brave_api",
            "exa",
            "serper",
            "bocha",
            "zhipu",
            "firecrawl",
            "brave",
            "baidu",
            "duckduckgo_lite",
        ] {
            assert!(
                !enabled.iter().any(|entry| entry == id),
                "{id} must not be enabled by default: {enabled:?}"
            );
        }
        assert!(settings.keys.is_empty());
    }

    #[test]
    fn keyed_provider_is_not_eligible_without_a_key() {
        let mut settings = WebSearchSettings::with_defaults();
        settings.enabled = vec!["tavily".into(), "bing".into()];
        assert_eq!(settings.eligible_ids(), vec!["bing"]);
        settings.keys.insert("tavily".into(), "tv-key".into());
        assert_eq!(settings.eligible_ids(), vec!["bing", "tavily"]);
    }

    #[test]
    fn validation_rejects_unknown_ids_and_drops_keys_for_scrapers() {
        let bad = WebSearchSettings {
            enabled: vec!["not-a-real-engine".into()],
            ..Default::default()
        };
        assert!(bad.validated().is_err());

        let mut keys = BTreeMap::new();
        keys.insert("bing".into(), "should-not-be-stored".into());
        keys.insert("tavily".into(), "tv-key".into());
        let cleaned = WebSearchSettings {
            enabled: vec!["bing".into()],
            keys,
            ..Default::default()
        }
        .validated()
        .unwrap();
        assert!(cleaned.key("bing").is_none());
        assert_eq!(cleaned.key("tavily"), Some("tv-key"));
    }

    #[test]
    fn view_never_carries_plaintext_keys() {
        let mut settings = WebSearchSettings::with_defaults();
        settings.keys.insert("tavily".into(), "tv-secret".into());
        let json = serde_json::to_string(&settings.view()).unwrap();
        assert!(!json.contains("tv-secret"), "{json}");
        let tavily = settings
            .view()
            .providers
            .into_iter()
            .find(|p| p.id == "tavily")
            .unwrap();
        assert!(tavily.key_configured && tavily.requires_key);
    }
}
