//! Persists application settings.

use serde::{Deserialize, Serialize};

mod capabilities;
mod commit;
mod compaction;
mod desktop;
mod devin;
mod external_api;
mod ports;
mod pricing;
mod proxy;
mod vision;
mod web_search;

pub use capabilities::{ModelCapabilities, ModelCapabilitySettings};
pub use commit::{CommitPromptLocale, CommitSettings};
pub use compaction::CompactionSettings;
pub use desktop::{DesktopSettings, DesktopSettingsPatch, PendingUpdate};
pub(crate) use devin::DevinSettingsCache;
pub use external_api::ExternalApiSettings;

pub(crate) use ports::migrate_cursor_mode;
pub use ports::{CursorMode, PortSettings, TabMode, TabSettings};
pub use pricing::{
    CurrencyPricing, ModelTokenPricing, PricingMode, TokenPrice, TokenPricingSettings,
};
#[cfg(test)]
pub(crate) use proxy::read_proxy_settings;
pub(crate) use proxy::ProxySettingsSecret;
pub use proxy::{ProxyMode, ProxySettings, ProxySettingsInput};
pub use vision::VisionSettings;
pub use web_search::WebSearchSettings;

/// Which engines `WebSearch` tries for one call.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchStrategy {
    /// Local federation: every enabled and eligible engine, merged by reciprocal rank.
    #[default]
    Multiple,
    /// Exactly one enabled and eligible engine (preferred engine, else first in catalog order).
    Single,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CustomSearchMethod {
    Get,
    #[default]
    Post,
}

/// 用户自定义的 REST 搜索源配置（非凭据字段；Key 仍存在 `WebSearchSettings::keys`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomSearchProvider {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub method: CustomSearchMethod,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub auth_header: String,
    #[serde(default)]
    pub auth_prefix: String,
    #[serde(default)]
    pub body_template: String,
    #[serde(default)]
    pub items_path: String,
    #[serde(default)]
    pub title_path: String,
    #[serde(default)]
    pub link_path: String,
    #[serde(default)]
    pub snippet_path: String,
}

impl CustomSearchProvider {
    pub fn accepts_key(&self) -> bool {
        !self.auth_header.trim().is_empty()
    }

    pub fn auth_kind(&self) -> crate::search::AuthKind {
        if self.accepts_key() {
            crate::search::AuthKind::Required
        } else {
            crate::search::AuthKind::None
        }
    }

    pub fn normalized(mut self) -> Self {
        self.id = self.id.trim().to_ascii_lowercase();
        self.name = self.name.trim().to_owned();
        self.url = self.url.trim().to_owned();
        self.auth_header = self.auth_header.trim().to_ascii_lowercase();
        // 保留 auth_prefix 尾部空格（如 "Bearer "），否则拼接出来的 Header 值会缺分隔符。
        if self.auth_header.is_empty() {
            self.auth_prefix.clear();
        } else {
            self.auth_prefix = self.auth_prefix.trim_start().to_owned();
        }
        self.body_template = self.body_template.trim().to_owned();
        self.items_path = self.items_path.trim().to_owned();
        self.title_path = self.title_path.trim().to_owned();
        self.link_path = self.link_path.trim().to_owned();
        self.snippet_path = self.snippet_path.trim().to_owned();
        if self.method == CustomSearchMethod::Get {
            self.body_template.clear();
        }
        self
    }

    pub fn validate(&self) -> crate::Result<()> {
        let suffix = self.id.strip_prefix("custom:").ok_or_else(|| {
            crate::Error::Config("custom search provider id must start with 'custom:'".into())
        })?;
        if suffix.is_empty()
            || suffix.len() > 48
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(crate::Error::Config(
                "custom search provider id suffix must be 1-48 lowercase ASCII alphanumeric, '_' or '-' characters".into(),
            ));
        }
        if self.name.trim().is_empty() || self.name.chars().count() > 64 {
            return Err(crate::Error::Config(
                "custom search provider name must be 1-64 characters".into(),
            ));
        }
        let parsed = url::Url::parse(self.url.trim()).map_err(|error| {
            crate::Error::Config(format!("invalid custom search provider url: {error}"))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(crate::Error::Config(
                "custom search provider url must be http or https with a host".into(),
            ));
        }
        if self.method == CustomSearchMethod::Get && !self.url.contains("{query}") {
            return Err(crate::Error::Config(
                "GET custom search provider url must contain {query}".into(),
            ));
        }
        if !self.auth_header.is_empty() {
            let header = reqwest::header::HeaderName::from_bytes(self.auth_header.as_bytes())
                .map_err(|_| {
                    crate::Error::Config(format!(
                        "invalid custom search provider auth header: {}",
                        self.auth_header
                    ))
                })?;
            const FORBIDDEN_HEADERS: [&str; 7] = [
                "host",
                "content-length",
                "content-type",
                "transfer-encoding",
                "connection",
                "accept-encoding",
                "user-agent",
            ];
            if FORBIDDEN_HEADERS.contains(&header.as_str()) {
                return Err(crate::Error::Config(format!(
                    "custom search provider auth header '{}' is reserved",
                    self.auth_header
                )));
            }
        }
        if self.auth_prefix.len() > 32
            || self.auth_prefix.contains('\r')
            || self.auth_prefix.contains('\n')
            || reqwest::header::HeaderValue::from_str(&format!("{}k", self.auth_prefix)).is_err()
        {
            return Err(crate::Error::Config(
                "custom search provider auth prefix must be <=32 chars without CR/LF".into(),
            ));
        }
        if self.method == CustomSearchMethod::Post {
            if self.body_template.trim().is_empty() {
                return Err(crate::Error::Config(
                    "POST custom search provider requires body_template".into(),
                ));
            }
            if self.body_template.len() > 16 * 1024 {
                return Err(crate::Error::Config(
                    "custom search provider body_template exceeds 16 KiB".into(),
                ));
            }
            let parsed_body = serde_json::from_str::<serde_json::Value>(&self.body_template)
                .map_err(|error| {
                    crate::Error::Config(format!(
                        "custom search provider body_template must be valid JSON: {error}"
                    ))
                })?;
            if !parsed_body.is_object() {
                return Err(crate::Error::Config(
                    "custom search provider body_template must be a JSON object".into(),
                ));
            }
            if !json_contains_query_placeholder(&parsed_body) {
                return Err(crate::Error::Config(
                    "custom search provider body_template must contain {{query}}".into(),
                ));
            }
        }
        if self.items_path.is_empty() || !self.items_path.starts_with('/') {
            return Err(crate::Error::Config(
                "custom search provider items_path must be a JSON Pointer starting with '/'".into(),
            ));
        }
        if self.link_path.is_empty() || !self.link_path.starts_with('/') {
            return Err(crate::Error::Config(
                "custom search provider link_path must be a JSON Pointer starting with '/'".into(),
            ));
        }
        for (label, pointer) in [
            ("title_path", self.title_path.as_str()),
            ("snippet_path", self.snippet_path.as_str()),
        ] {
            if !pointer.is_empty() && !pointer.starts_with('/') {
                return Err(crate::Error::Config(format!(
                    "custom search provider {label} must be empty or start with '/'"
                )));
            }
        }
        Ok(())
    }
}

fn json_contains_query_placeholder(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => text.contains("{{query}}"),
        serde_json::Value::Array(items) => items.iter().any(json_contains_query_placeholder),
        serde_json::Value::Object(map) => map.values().any(json_contains_query_placeholder),
        _ => false,
    }
}

/// One row of the web search settings panel. Never carries a credential — only whether
/// one is stored (`key_configured`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchProviderView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub requires_key: bool,
    pub keyless_allowed: bool,
    pub accepts_key: bool,
    pub key_configured: bool,
    pub enabled: bool,
    pub docs_url: String,
    pub default_enabled: bool,
    #[serde(default)]
    pub custom: bool,
}

/// Public view returned by the control API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchSettingsView {
    pub strategy: SearchStrategy,
    pub enabled: Vec<String>,
    pub single_provider: Option<String>,
    pub providers: Vec<WebSearchProviderView>,
    #[serde(default)]
    pub custom_providers: Vec<CustomSearchProvider>,
}

/// Request body for `PUT /api/settings/web-search`.
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchSettingsInput {
    #[serde(default)]
    pub strategy: SearchStrategy,
    #[serde(default)]
    pub enabled: Vec<String>,
    #[serde(default)]
    pub single_provider: Option<String>,
    /// Provider id → API key. Absent or empty keeps the stored credential.
    #[serde(default)]
    pub keys: std::collections::BTreeMap<String, String>,
    /// Provider ids whose stored credential should be removed.
    #[serde(default)]
    pub clear_keys: Vec<String>,
    /// 自定义搜索源列表；None 时沿用已保存列表，Some 时整体替换。
    #[serde(default)]
    pub custom_providers: Option<Vec<CustomSearchProvider>>,
}

impl std::fmt::Debug for WebSearchSettingsInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSearchSettingsInput")
            .field("strategy", &self.strategy)
            .field("enabled", &self.enabled)
            .field("single_provider", &self.single_provider)
            .field("key_providers", &self.keys.keys().collect::<Vec<_>>())
            .field("clear_keys", &self.clear_keys)
            .field(
                "custom_provider_count",
                &self.custom_providers.as_ref().map(Vec::len),
            )
            .finish()
    }
}

/// Outcome of the "test this provider" button. Never echoes keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebSearchTestResult {
    pub ok: bool,
    pub hits: usize,
    pub duration_ms: u64,
    pub first_title: Option<String>,
    pub error: Option<String>,
}

const PORT_SETTINGS_KEY: &str = "network_ports";
const PROXY_SETTINGS_KEY: &str = "outbound_proxy";
const TAB_SETTINGS_KEY: &str = "cursor_tab";
const DESKTOP_SETTINGS_KEY: &str = "desktop_lifecycle";
const COMMIT_SETTINGS_KEY: &str = "commit_settings";
const CURSOR_MODE_KEY: &str = "cursor_mode";
/// 旧版把"是否接管"存成一个布尔键。模式化之后它只剩一次性搬移的价值：
/// 读过一次就换算成 `cursor_mode` 并删掉，不再有第二处读它。
const LEGACY_CURSOR_TAKEOVER_KEY: &str = "cursor_takeover_enabled";
/// 每个模型的单价规则表。
const MODEL_PRICING_SETTINGS_KEY: &str = "model_token_pricing";
/// 每个模型偏离缺省值的能力声明（目前只有图片输入），见 `capabilities.rs`。
pub(super) const MODEL_CAPABILITIES_SETTINGS_KEY: &str = "model_capabilities";
/// 旧版的全套全局价。只读键已不存在；唯一剩下的用途是用户成功保存第一条
/// 按模型规则后把它删掉，见 `Store::set_model_pricing`。
const LEGACY_PRICING_SETTINGS_KEY: &str = "token_pricing";
const DEVIN_SETTINGS_KEY: &str = "devin_router";
/// Context-compaction policy: opt-out, independent summary model, output cap.
const COMPACTION_SETTINGS_KEY: &str = "compaction";
/// Upper bound on the summarize call's output cap. A summary competes with the
/// retained turns for the window, so a cap above this is a configuration error,
/// not a request the provider should be asked to accept.
const SUMMARY_OUTPUT_TOKENS_MAX: u64 = 32_768;
/// Upper bound on the absolute retained-tail cap. The percentage already scales
/// with the window; this only stops a typo from disabling the retention limit.
const MAX_RETAINED_TOKENS_MAX: u64 = 1_000_000;
/// The reserve and the retention share the same window; their effective sum has
/// to leave room for the prompt and for the next turn to happen at all.
const RESERVE_RETENTION_PERCENT_MAX: u64 = 80;
/// Shipped defaults, mirrored by `run::compaction`'s divisors. The getters below
/// and the cross-field check use these so "unset" has one meaning.
const RESERVE_PERCENT_DEFAULT: u64 = 10;
const RETENTION_PERCENT_DEFAULT: u64 = 20;

/// Embedded default system prompts for commit message generation.
pub const DEFAULT_COMMIT_PROMPT_ZH_CN: &str =
    include_str!("../../../prompt/cursor/commit/zh-CN.md");
pub const DEFAULT_COMMIT_PROMPT_EN_US: &str =
    include_str!("../../../prompt/cursor/commit/en-US.md");
pub const DEFAULT_COMMIT_PROMPT_RU_RU: &str =
    include_str!("../../../prompt/cursor/commit/ru-RU.md");

#[cfg(test)]
use crate::store::Store;

#[cfg(test)]
mod tests;
