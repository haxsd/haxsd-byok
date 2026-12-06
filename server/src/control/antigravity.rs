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

pub async fn launch(State(service): State<ControlService>) -> Result<Json<AntigravityStatus>> {
    service.launch_antigravity().await?;
    Ok(Json(service.antigravity_status().await?))
}
