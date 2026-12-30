//! Implements settings management endpoints.
use crate::Result;
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap},
    Json,
};
use serde::{Deserialize, Serialize};

use crate::store::{
    CommitPromptLocale, CommitSettings, CompactionSettings, CustomSearchProvider, DesktopSettings,
    DesktopSettingsPatch, ModelTokenPricing, PortSettings, ProxySettings, ProxySettingsInput,
    StatisticsStorage, StatisticsStorageScope, TabSettings, TokenPricingSettings,
    WebSearchSettingsInput, WebSearchSettingsView, WebSearchTestResult,
};

use super::{ControlService, ObservabilitySettings};

/// 出网的**运行时**状态：设置里存的是"该怎么走"，这里回答"此刻实际怎么走"。
#[derive(Clone, Copy, Debug, Serialize)]
pub struct OutboundStatus {
    /// 系统代理刚被判定连不上，出网临时绕开它直连；兜底窗口到期后自动放回。
    pub system_proxy_bypassed: bool,
}

pub async fn get(State(service): State<ControlService>) -> Result<Json<ObservabilitySettings>> {
    Ok(Json(service.observability().await?))
}

pub async fn update(
    State(service): State<ControlService>,
    Json(settings): Json<ObservabilitySettings>,
) -> Result<Json<ObservabilitySettings>> {
    Ok(Json(service.set_observability(settings).await?))
}

pub async fn get_ports(State(service): State<ControlService>) -> Result<Json<PortSettings>> {
    Ok(Json(service.ports().await?))
}

pub async fn update_ports(
    State(service): State<ControlService>,
    Json(settings): Json<PortSettings>,
) -> Result<Json<PortSettings>> {
    Ok(Json(service.set_ports(settings).await?))
}

pub async fn get_storage(State(service): State<ControlService>) -> Result<Json<StatisticsStorage>> {
    Ok(Json(service.statistics_storage().await?))
}

pub async fn clear_storage(
    State(service): State<ControlService>,
    input: Option<Json<ClearStorageInput>>,
) -> Result<Json<StatisticsStorage>> {
    let scope = input.map(|Json(input)| input.scope).unwrap_or_default();
    // 立刻返回：删除在后台分批跑，响应里的 `clearing` 说明"已经在清理"，界面轮询
    // `GET /api/storage` 直到它消失再显示清理后的数字。
    Ok(Json(service.start_clear_statistics_storage(scope).await?))
}

pub async fn compact_storage(
    State(service): State<ControlService>,
) -> Result<Json<StatisticsStorage>> {
    // 与清理一样立刻返回：真正的 VACUUM 在维护循环确认空闲后执行，界面轮询统计。
    Ok(Json(service.start_storage_compaction().await?))
}

#[derive(Deserialize)]
pub struct ClearStorageInput {
    #[serde(default)]
    pub scope: StatisticsStorageScope,
}

pub async fn get_proxy(State(service): State<ControlService>) -> Result<Json<ProxySettings>> {
    Ok(Json(service.proxy_settings().await?))
}

pub async fn update_proxy(
    State(service): State<ControlService>,
    Json(settings): Json<ProxySettingsInput>,
) -> Result<Json<ProxySettings>> {
    Ok(Json(service.set_proxy_settings(settings).await?))
}

/// 出网的**运行时**状态：设置里存的是"该怎么走"，这里回答"此刻实际怎么走"。
pub async fn get_outbound(State(service): State<ControlService>) -> Result<Json<OutboundStatus>> {
    Ok(Json(service.outbound_status().await?))
}

pub async fn get_tab(State(service): State<ControlService>) -> Result<Json<TabSettings>> {
    Ok(Json(service.tab_settings().await?))
}

pub async fn update_tab(
    State(service): State<ControlService>,
    Json(settings): Json<TabSettings>,
) -> Result<Json<TabSettings>> {
    Ok(Json(service.set_tab_settings(settings).await?))
}

pub async fn get_desktop(State(service): State<ControlService>) -> Result<Json<DesktopSettings>> {
    Ok(Json(service.desktop_settings().await?))
}

pub async fn update_desktop(
    State(service): State<ControlService>,
    Json(patch): Json<DesktopSettingsPatch>,
) -> Result<Json<DesktopSettings>> {
    Ok(Json(service.update_desktop_settings(patch).await?))
}

/// Settings view for commit message generation. Empty `model_id` means 官方
/// (forward the original Cursor RPC). A non-empty value is a configured
/// built-in or plugin model identifier. Empty `prompt` means "use the built-in
/// default prompt for the active application language".
#[derive(Serialize)]
pub struct CommitSettingsView {
    pub model_id: String,
    pub prompt: String,
    pub default_prompt: &'static str,
}

impl CommitSettingsView {
    fn new(settings: CommitSettings, default_locale: CommitPromptLocale) -> Self {
        Self {
            model_id: settings.model_id,
            prompt: settings.prompt,
            default_prompt: default_locale.default_prompt(),
        }
    }
}

pub async fn get_commit(
    State(service): State<ControlService>,
    headers: HeaderMap,
) -> Result<Json<CommitSettingsView>> {
    let settings = service.commit_settings().await?;
    let default_locale = match requested_commit_locale(&headers) {
        Some(locale) => locale,
        None => service.commit_prompt_locale().await?,
    };
    Ok(Json(CommitSettingsView::new(settings, default_locale)))
}

pub async fn update_commit(
    State(service): State<ControlService>,
    headers: HeaderMap,
    Json(settings): Json<CommitSettings>,
) -> Result<Json<CommitSettingsView>> {
    let saved = service.set_commit_settings(settings).await?;
    let default_locale = match requested_commit_locale(&headers) {
        Some(locale) => locale,
        None => service.commit_prompt_locale().await?,
    };
    Ok(Json(CommitSettingsView::new(saved, default_locale)))
}

pub async fn get_pricing_settings(
    State(service): State<ControlService>,
) -> Result<Json<TokenPricingSettings>> {
    Ok(Json(service.pricing_settings().await?))
}

/// Context-compaction policy: auto compaction, retention/reserve budgets and
/// the independent summarize model.
pub async fn get_compaction(
    State(service): State<ControlService>,
) -> Result<Json<CompactionSettings>> {
    Ok(Json(service.compaction_settings().await?))
}

pub async fn update_compaction(
    State(service): State<ControlService>,
    Json(settings): Json<CompactionSettings>,
) -> Result<Json<CompactionSettings>> {
    Ok(Json(service.set_compaction_settings(settings).await?))
}

pub async fn get_vision(
    State(service): State<ControlService>,
) -> Result<Json<crate::store::VisionSettings>> {
    Ok(Json(service.vision_settings().await?))
}

pub async fn update_vision(
    State(service): State<ControlService>,
    Json(settings): Json<crate::store::VisionSettings>,
) -> Result<Json<crate::store::VisionSettings>> {
    Ok(Json(service.set_vision_settings(settings).await?))
}

pub async fn get_external_api(
    State(service): State<ControlService>,
) -> Result<Json<crate::store::ExternalApiSettings>> {
    Ok(Json(service.external_api_settings().await?))
}

pub async fn update_external_api(
    State(service): State<ControlService>,
    Json(settings): Json<crate::store::ExternalApiSettings>,
) -> Result<Json<crate::store::ExternalApiSettings>> {
    Ok(Json(service.set_external_api_settings(settings).await?))
}

pub async fn update_model_pricing(
    State(service): State<ControlService>,
    Path(model_hash): Path<String>,
    Json(pricing): Json<ModelTokenPricing>,
) -> Result<Json<TokenPricingSettings>> {
    Ok(Json(service.set_model_pricing(&model_hash, pricing).await?))
}

pub async fn delete_model_pricing(
    State(service): State<ControlService>,
    Path(model_hash): Path<String>,
) -> Result<Json<TokenPricingSettings>> {
    Ok(Json(service.remove_model_pricing(&model_hash).await?))
}

fn requested_commit_locale(headers: &HeaderMap) -> Option<CommitPromptLocale> {
    headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .map(CommitPromptLocale::from_language_tag)
}

/// Web search settings view: strategy, enabled engine ids, and per-provider rows.
/// Credentials are never returned — only `key_configured` booleans.
pub async fn get_web_search(
    State(service): State<ControlService>,
) -> Result<Json<WebSearchSettingsView>> {
    Ok(Json(service.web_search_settings_view().await?))
}

pub async fn update_web_search(
    State(service): State<ControlService>,
    Json(input): Json<WebSearchSettingsInput>,
) -> Result<Json<WebSearchSettingsView>> {
    Ok(Json(service.set_web_search_settings(input).await?))
}

/// JSON body for the "test this provider" button: `{ id, key?, custom_provider? }`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchTestInput {
    #[serde(default)]
    pub id: String,
    /// Optional unsaved key typed in the panel; when absent the stored key is used.
    #[serde(default)]
    pub key: Option<String>,
    /// Optional unsaved custom provider draft for preview testing.
    #[serde(default)]
    pub custom_provider: Option<CustomSearchProvider>,
}

/// One real search with the named provider. The UI copy states keyed tests are
/// billable; this endpoint never echoes the key.
pub async fn test_web_search(
    State(service): State<ControlService>,
    Json(input): Json<WebSearchTestInput>,
) -> Result<Json<WebSearchTestResult>> {
    Ok(Json(
        service
            .test_web_search_provider(
                &input.id,
                input.key.as_deref(),
                input.custom_provider.as_ref(),
            )
            .await,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_default_prompt_locale_comes_from_accept_language_header() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_LANGUAGE, "zh-CN".parse().unwrap());
        assert_eq!(
            requested_commit_locale(&headers),
            Some(CommitPromptLocale::ZhCn)
        );

        headers.insert(header::ACCEPT_LANGUAGE, "en-US".parse().unwrap());
        assert_eq!(
            requested_commit_locale(&headers),
            Some(CommitPromptLocale::EnUs)
        );

        headers.insert(header::ACCEPT_LANGUAGE, "ru-RU".parse().unwrap());
        assert_eq!(
            requested_commit_locale(&headers),
            Some(CommitPromptLocale::RuRu)
        );

        headers.insert(
            header::ACCEPT_LANGUAGE,
            "ru-RU,ru;q=0.9,en-US;q=0.8".parse().unwrap(),
        );
        assert_eq!(
            requested_commit_locale(&headers),
            Some(CommitPromptLocale::RuRu)
        );

        headers.insert(header::ACCEPT_LANGUAGE, "ja-JP".parse().unwrap());
        assert_eq!(
            requested_commit_locale(&headers),
            Some(CommitPromptLocale::EnUs)
        );

        assert_eq!(requested_commit_locale(&HeaderMap::new()), None);
    }
}
