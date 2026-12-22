//! 提交信息生成设置：模型与提示词（默认提示词自动跟随应用语言）。

use serde::{Deserialize, Deserializer, Serialize};

use crate::store::{now_ms, Store};
use crate::Result;

use super::{
    COMMIT_SETTINGS_KEY, DEFAULT_COMMIT_PROMPT_EN_US, DEFAULT_COMMIT_PROMPT_RU_RU,
    DEFAULT_COMMIT_PROMPT_ZH_CN,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum CommitPromptLocale {
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[default]
    #[serde(rename = "en-US")]
    EnUs,
    #[serde(rename = "ru-RU")]
    RuRu,
}

impl CommitPromptLocale {
    pub fn from_language_tag(value: &str) -> Self {
        let primary = value.split(',').next().unwrap_or("");
        let cleaned = primary
            .split(';')
            .next()
            .unwrap_or("")
            .split('.')
            .next()
            .unwrap_or("")
            .split('@')
            .next()
            .unwrap_or("")
            .trim()
            .replace('_', "-")
            .to_ascii_lowercase();
        if cleaned == "zh" || cleaned.starts_with("zh-") {
            Self::ZhCn
        } else if cleaned == "ru" || cleaned.starts_with("ru-") {
            Self::RuRu
        } else {
            Self::EnUs
        }
    }

    pub fn from_preference(preference: Option<&str>) -> Self {
        if let Some(pref) = preference.map(str::trim).filter(|value| !value.is_empty()) {
            if !pref.eq_ignore_ascii_case("system") {
                return Self::from_language_tag(pref);
            }
        }
        match detect_system_locale_tag() {
            Some(tag) => Self::from_language_tag(&tag),
            None => Self::EnUs,
        }
    }

    pub fn default_prompt(self) -> &'static str {
        match self {
            Self::ZhCn => DEFAULT_COMMIT_PROMPT_ZH_CN.trim(),
            Self::EnUs => DEFAULT_COMMIT_PROMPT_EN_US.trim(),
            Self::RuRu => DEFAULT_COMMIT_PROMPT_RU_RU.trim(),
        }
    }
}

impl<'de> Deserialize<'de> for CommitPromptLocale {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::from_language_tag(&value))
    }
}

#[cfg(windows)]
fn detect_system_locale_tag() -> Option<String> {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
    let mut buffer = [0u16; 85];
    // SAFETY: `buffer` is a valid writable UTF-16 slice; Windows expects capacity in WCHARs.
    let len = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
    if len > 1 {
        let tag = String::from_utf16_lossy(&buffer[..(len as usize - 1)]);
        let trimmed = tag.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

#[cfg(not(windows))]
fn detect_system_locale_tag() -> Option<String> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("c")
                && !trimmed.eq_ignore_ascii_case("posix")
            {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// User preferences for Git commit message generation.
///
/// Empty `model_id` means 官方: forward the original Cursor RPC unchanged.
/// A non-empty value is the stable identifier of a configured built-in or
/// plugin model, and the request is generated locally through that model.
/// When `prompt` is empty, the built-in default prompt is chosen automatically
/// from the active application language (see `Store::commit_prompt_locale`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct CommitSettings {
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub prompt: String,
}

impl CommitSettings {
    pub fn is_direct(&self) -> bool {
        self.model_id.trim().is_empty()
    }

    pub fn effective_prompt(&self, locale: CommitPromptLocale) -> &str {
        let trimmed = self.prompt.trim();
        if trimmed.is_empty() {
            locale.default_prompt()
        } else {
            trimmed
        }
    }
}

impl Store {
    pub async fn commit_settings(&self) -> Result<CommitSettings> {
        let value = sqlx::query_scalar::<_, String>(
            "SELECT value_json FROM service_settings WHERE setting_key = ?",
        )
        .bind(COMMIT_SETTINGS_KEY)
        .fetch_optional(&self.pool)
        .await?;
        value
            .map(|value| serde_json::from_str(&value).map_err(Into::into))
            .unwrap_or_else(|| Ok(CommitSettings::default()))
    }

    pub async fn commit_prompt_locale(&self) -> Result<CommitPromptLocale> {
        let desktop = self.desktop_settings().await?;
        Ok(CommitPromptLocale::from_preference(
            desktop.locale.as_deref(),
        ))
    }

    pub async fn set_commit_settings(&self, settings: CommitSettings) -> Result<CommitSettings> {
        let settings = CommitSettings {
            model_id: settings.model_id.trim().to_owned(),
            prompt: settings.prompt.trim().to_owned(),
        };
        let value_json = serde_json::to_string(&settings)?;
        let _write = self.writes.lock().await;
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, ?) ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
        )
        .bind(COMMIT_SETTINGS_KEY)
        .bind(value_json)
        .bind(now_ms())
        .execute(&self.pool)
        .await?;
        Ok(settings)
    }
}
