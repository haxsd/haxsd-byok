//! Orchestrator++（Antigravity 自定义执行模型）的桌面管理接口。

use axum::{
    extract::State,
    middleware,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;

use crate::antigravity_executor::{
    AntigravityExecutorService, AntigravityExecutorSettings, DEFAULT_PORT,
};

use super::{desktop_cors, reject_cross_site};

pub fn router(service: AntigravityExecutorService) -> Router {
    Router::new()
        .route(
            "/__byok-api__/api/antigravity-executor/settings",
            get(settings).put(save),
        )
        .route("/__byok-api__/api/antigravity-executor/status", get(status))
        .route(
            "/__byok-api__/api/antigravity-executor/launch",
            post(launch),
        )
        .route(
            "/__byok-api__/api/antigravity-executor/cleanup",
            post(cleanup),
        )
        .with_state(service)
        .layer(desktop_cors())
        .layer(middleware::from_fn(reject_cross_site))
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct SaveExecutorRequest {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    model_id: String,
    #[serde(default)]
    restart_hub: bool,
}

#[derive(Default, Deserialize)]
struct LaunchExecutorRequest {
    #[serde(default = "default_true")]
    restart: bool,
    #[serde(default)]
    direct: bool,
}

async fn settings(
    State(service): State<AntigravityExecutorService>,
) -> crate::Result<Json<AntigravityExecutorSettings>> {
    Ok(Json(service.settings().await?))
}

async fn save(
    State(service): State<AntigravityExecutorService>,
    Json(request): Json<SaveExecutorRequest>,
) -> crate::Result<Json<crate::antigravity_executor::AntigravityExecutorStatus>> {
    let settings = AntigravityExecutorSettings {
        enabled: request.enabled,
        port: request.port,
        model_id: request.model_id,
    };
    super::ports::ensure_antigravity_executor_port_usable(
        service.store(),
        &settings,
        service.listening_port(),
    )
    .await?;
    Ok(Json(
        service
            .save_and_apply(settings, request.restart_hub)
            .await?,
    ))
}

async fn status(
    State(service): State<AntigravityExecutorService>,
) -> Json<crate::antigravity_executor::AntigravityExecutorStatus> {
    Json(service.status().await)
}

async fn launch(
    State(service): State<AntigravityExecutorService>,
    request: Option<Json<LaunchExecutorRequest>>,
) -> crate::Result<Json<crate::antigravity_executor::AntigravityExecutorStatus>> {
    let request = request.map(|Json(value)| value).unwrap_or_default();
    Ok(Json(
        service.launch_hub(request.restart, request.direct).await?,
    ))
}

async fn cleanup(
    State(service): State<AntigravityExecutorService>,
) -> crate::Result<Json<crate::antigravity_executor::AntigravityExecutorStatus>> {
    Ok(Json(service.cleanup_residual().await?))
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{header, Method, Request, StatusCode},
    };
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt;

    use super::*;
    use crate::{network::NetworkClients, plugin::PluginRegistry, store::Store};

    async fn fixture() -> (tempfile::TempDir, Router) {
        static ISOLATE: std::sync::Once = std::sync::Once::new();
        ISOLATE.call_once(|| {
            let directory = Box::leak(Box::new(tempfile::tempdir().unwrap()));
            std::env::set_var("HAXSD_BYOK_DATA_DIR", directory.path());
        });
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory
                .path()
                .join("antigravity-executor-control.db")
                .display()
        ))
        .await
        .unwrap();
        let clients = NetworkClients::new(store.clone());
        let plugins = PluginRegistry::managed(
            store.clone(),
            crate::plugin::PluginRuntime::managed().unwrap(),
            "antigravity-executor-test".into(),
        )
        .unwrap();
        let provider = Arc::new(crate::provider::ProviderRouter::new(
            store.clone(),
            plugins.clone(),
            clients.clone(),
            Duration::from_secs(30),
            Duration::from_secs(30),
        ));
        let service = AntigravityExecutorService::new(store, plugins, provider, clients);
        (directory, router(service))
    }

    #[tokio::test]
    async fn default_settings_are_disabled_and_default_port() {
        let (_directory, app) = fixture().await;
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/__byok-api__/api/antigravity-executor/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["enabled"], false);
        assert_eq!(value["port"], DEFAULT_PORT);
        assert_eq!(value["model_id"], "");
    }

    #[tokio::test]
    async fn antigravity_executor_writes_refuse_cross_site_callers() {
        let (_directory, app) = fixture().await;
        for (path, method) in [
            (
                "/__byok-api__/api/antigravity-executor/settings",
                Method::PUT,
            ),
            (
                "/__byok-api__/api/antigravity-executor/launch",
                Method::POST,
            ),
            (
                "/__byok-api__/api/antigravity-executor/cleanup",
                Method::POST,
            ),
            ("/__byok-api__/api/antigravity-executor/status", Method::GET),
        ] {
            for (name, value) in [
                (header::ORIGIN.as_str(), "https://evil.example"),
                ("sec-fetch-site", "cross-site"),
                (header::ORIGIN.as_str(), "null"),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method.clone())
                            .uri(path)
                            .header(name, value)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "{path} {name}: {value}"
                );
            }
        }
    }

    #[tokio::test]
    async fn antigravity_executor_reads_allow_local_callers() {
        let (_directory, app) = fixture().await;
        for origin in [
            None,
            Some("http://127.0.0.1:19387"),
            Some("tauri://localhost"),
        ] {
            let mut request = Request::builder()
                .method(Method::GET)
                .uri("/__byok-api__/api/antigravity-executor/status");
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{origin:?}");
        }
    }
}
