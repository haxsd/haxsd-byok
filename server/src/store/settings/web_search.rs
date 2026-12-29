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
        now_ms, SearchStrategy, Store, WebSearchProviderView, WebSearchSettingsInput,
        WebSearchSettingsView,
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
}

impl std::fmt::Debug for WebSearchSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSearchSettings")
            .field("strategy", &self.strategy)
            .field("enabled", &self.enabled)
            .field("single_provider", &self.single_provider)
            .field("key_providers", &self.keys.keys().collect::<Vec<_>>())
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
        }
    }

    fn is_known(id: &str) -> bool {
        catalog_entries().iter().any(|entry| entry.id == id)
    }

    /// Validate and normalise. Unknown ids are errors, not silently dropped: a typo in a
    /// settings write should be loud.
    fn validated(mut self) -> Result<Self> {
        let entries = catalog_entries();
        for id in &self.enabled {
            if !Self::is_known(id) {
                return Err(Error::Config(format!("unknown web search engine: {id}")));
            }
        }
        if let Some(provider) = &self.single_provider {
            if !Self::is_known(provider) {
                return Err(Error::Config(format!(
                    "unknown single web search engine: {provider}"
                )));
            }
        }
        // An engine that never takes a key must not accumulate one.
        self.keys.retain(|id, key| {
            !key.trim().is_empty() && entries.iter().any(|e| e.id == id && e.accepts_key)
        });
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

    /// Enabled and eligible engines, in catalog order.
    pub(crate) fn eligible_ids(&self) -> Vec<&'static str> {
        let entries = catalog_entries();
        entries
            .into_iter()
            .filter(|entry| self.enabled.iter().any(|id| id == entry.id))
            .filter(|entry| entry.eligible(self.key(entry.id).is_some()))
            .map(|entry| entry.id)
            .collect()
    }

    /// The view returned to the desktop: credentials become booleans.
    pub(crate) fn view(&self) -> WebSearchSettingsView {
        let entries = catalog_entries();
        WebSearchSettingsView {
            strategy: self.strategy,
            enabled: entries
                .iter()
                .filter(|entry| self.enabled.iter().any(|id| id == entry.id))
                .map(|entry| entry.id.to_owned())
                .collect(),
            single_provider: self
                .single_provider
                .as_deref()
                .filter(|id| entries.iter().any(|entry| entry.id == *id))
                .map(str::to_owned),
            providers: entries
                .into_iter()
                .map(|entry| WebSearchProviderView {
                    id: entry.id.to_owned(),
                    name: entry.id.to_owned(),
                    kind: entry.kind.to_owned(),
                    requires_key: entry.auth == AuthKind::Required,
                    keyless_allowed: matches!(entry.auth, AuthKind::Optional | AuthKind::None),
                    accepts_key: entry.accepts_key,
                    key_configured: self.key(entry.id).is_some(),
                    enabled: self.enabled.iter().any(|id| id == entry.id),
                    docs_url: entry.docs_url.to_owned(),
                    default_enabled: entry.default_enabled,
                })
                .collect(),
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
}

impl<'a> From<&'a WebSearchSettings> for PersistedWebSearch<'a> {
    fn from(settings: &'a WebSearchSettings) -> Self {
        Self {
            strategy: settings.strategy,
            enabled: &settings.enabled,
            single_provider: settings.single_provider.as_deref(),
            keys: &settings.keys,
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
        let mut keys = existing.keys.clone();
        for id in &input.clear_keys {
            if !WebSearchSettings::is_known(id) {
                return Err(Error::Config(format!("unknown web search engine: {id}")));
            }
            keys.remove(id);
        }
        for (id, key) in &input.keys {
            if !WebSearchSettings::is_known(id) {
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
            enabled.contains(&"bing") && enabled.contains(&"wikipedia"),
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
            "tinyfish",
            "opencode",
            "anysearch",
            "firecrawl",
            "parallel",
            "google",
        ] {
            assert!(
                !enabled.contains(&id),
                "{id} must not be enabled by default: {enabled:?}"
            );
        }
        assert!(settings.keys.is_empty());
    }

    #[test]
    fn keyed_provider_is_not_eligible_without_a_key() {
        let mut settings = WebSearchSettings::with_defaults();
        settings.enabled = vec!["tinyfish".into(), "bing".into()];
        assert_eq!(settings.eligible_ids(), vec!["bing"]);
        settings.keys.insert("tinyfish".into(), "tf-key".into());
        assert_eq!(settings.eligible_ids(), vec!["bing", "tinyfish"]);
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
        keys.insert("tinyfish".into(), "tf-key".into());
        let cleaned = WebSearchSettings {
            enabled: vec!["bing".into()],
            keys,
            ..Default::default()
        }
        .validated()
        .unwrap();
        assert!(cleaned.key("bing").is_none());
        assert_eq!(cleaned.key("tinyfish"), Some("tf-key"));
    }

    #[test]
    fn view_never_carries_plaintext_keys() {
        let mut settings = WebSearchSettings::with_defaults();
        settings.keys.insert("tinyfish".into(), "tf-secret".into());
        let json = serde_json::to_string(&settings.view()).unwrap();
        assert!(!json.contains("tf-secret"), "{json}");
        let tinyfish = settings
            .view()
            .providers
            .into_iter()
            .find(|p| p.id == "tinyfish")
            .unwrap();
        assert!(tinyfish.key_configured && tinyfish.requires_key);
    }
}
