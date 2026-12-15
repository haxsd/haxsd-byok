//! Persists the Antigravity integration settings.

use std::collections::BTreeMap;

use crate::{
    antigravity::AntigravitySettings,
    store::{now_ms, Store},
    Result,
};

const ANTIGRAVITY_SETTINGS_KEY: &str = "antigravity";
const ANTIGRAVITY_SLOTS_KEY: &str = "antigravity_slots";

impl Store {
    pub async fn antigravity_settings(&self) -> Result<AntigravitySettings> {
        let row: Option<String> =
            sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key = ?")
                .bind(ANTIGRAVITY_SETTINGS_KEY)
                .fetch_optional(&self.pool)
                .await?;
        let settings = row
            .map(|json| serde_json::from_str::<AntigravitySettings>(&json))
            .transpose()?
            .unwrap_or_default()
            .normalized();
        settings.validate()?;
        Ok(settings)
    }

    pub async fn set_antigravity_settings(
        &self,
        settings: &AntigravitySettings,
    ) -> Result<AntigravitySettings> {
        settings.validate()?;
        let _write = self.writes.lock().await;
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, ?) \
             ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
        )
        .bind(ANTIGRAVITY_SETTINGS_KEY)
        .bind(serde_json::to_string(settings)?)
        .bind(now_ms())
        .execute(&self.pool)
        .await?;
        Ok(settings.clone())
    }

    pub async fn antigravity_slot_assignments(&self) -> Result<BTreeMap<String, u32>> {
        let row: Option<String> =
            sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key = ?")
                .bind(ANTIGRAVITY_SLOTS_KEY)
                .fetch_optional(&self.pool)
                .await?;
        let map = row
            .map(|json| serde_json::from_str::<BTreeMap<String, u32>>(&json))
            .transpose()?
            .unwrap_or_default();
        Ok(map)
    }

    pub async fn set_antigravity_slot_assignments(
        &self,
        assignments: &BTreeMap<String, u32>,
    ) -> Result<()> {
        let _write = self.writes.lock().await;
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, ?) \
             ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
        )
        .bind(ANTIGRAVITY_SLOTS_KEY)
        .bind(serde_json::to_string(assignments)?)
        .bind(now_ms())
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
