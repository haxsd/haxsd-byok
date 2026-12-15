//! Antigravity integration control endpoints.

use axum::{extract::State, Json};

use crate::{
    antigravity::{AntigravitySettings, AntigravityStatus},
    Result,
};

use super::ControlService;

pub async fn status(State(service): State<ControlService>) -> Result<Json<AntigravityStatus>> {
    Ok(Json(service.antigravity_status().await?))
}

pub async fn update(
    State(service): State<ControlService>,
    Json(settings): Json<AntigravitySettings>,
) -> Result<Json<AntigravityStatus>> {
    Ok(Json(service.update_antigravity(settings).await?))
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchAntigravityInput {
    #[serde(default)]
    pub force_restart: bool,
}

pub async fn launch(
    State(service): State<ControlService>,
    payload: Option<Json<LaunchAntigravityInput>>,
) -> Result<Json<AntigravityStatus>> {
    let force_restart = payload
        .map(|Json(input)| input.force_restart)
        .unwrap_or(false);
    service.launch_antigravity(force_restart).await?;
    Ok(Json(service.antigravity_status().await?))
}
