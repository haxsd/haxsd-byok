//! 持久化 Orchestrator++（Antigravity 自定义执行模型）设置。
use crate::antigravity_executor::AntigravityExecutorSettings;
use crate::store::{now_ms, Store};
use crate::Result;

const ANTIGRAVITY_EXECUTOR_SETTINGS_KEY: &str = "antigravity_executor";

impl Store {
    pub async fn antigravity_executor_settings(&self) -> Result<AntigravityExecutorSettings> {
        let raw: Option<String> =
            sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key = ?")
                .bind(ANTIGRAVITY_EXECUTOR_SETTINGS_KEY)
                .fetch_optional(&self.pool)
                .await?;
        raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
            .unwrap_or_else(|| Ok(AntigravityExecutorSettings::default()))
    }

    pub async fn set_antigravity_executor_settings(
        &self,
        settings: AntigravityExecutorSettings,
    ) -> Result<()> {
        settings.validate()?;
        let value_json = serde_json::to_string(&settings)?;
        let _write = self.writes.lock().await;
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, ?) ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
        )
        .bind(ANTIGRAVITY_EXECUTOR_SETTINGS_KEY)
        .bind(value_json)
        .bind(now_ms())
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
