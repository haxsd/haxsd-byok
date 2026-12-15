//! External OpenAI and Anthropic compatible API.
mod models;
mod output;
mod protocol;
mod replay;

use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::{
    model::ModelInvocation, plugin::PluginRegistry, provider::Provider, store::Store, Error,
};

use self::protocol::Protocol;

#[derive(Clone)]
struct ApiState {
    store: Store,
    plugins: PluginRegistry,
    provider: Arc<dyn Provider>,
}

pub fn router(store: Store, plugins: PluginRegistry, provider: Arc<dyn Provider>) -> Router {
    Router::new()
        .route("/byok/v1/models", get(list_models))
        .route("/byok/v1/chat/completions", post(chat))
        .route("/byok/v1/responses", post(responses))
        .route("/byok/v1/messages", post(messages))
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(ApiState {
            store,
            plugins,
            provider,
        })
}

fn api_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({"error":{"message":message.to_string(),"type":if status.is_client_error() { "invalid_request_error" } else { "server_error" }}}))).into_response()
}

fn api_failure(status: StatusCode, error: &Error) -> Response {
    tracing::warn!(
        code = error.code(),
        status = ?error.upstream_status(),
        detail = %error.diagnostic_message(),
        "external BYOK API request failed; returning safe summary only"
    );
    api_error(status, error.public_message())
}

async fn authorized(
    state: &ApiState,
    headers: &HeaderMap,
) -> std::result::Result<(), Box<Response>> {
    let settings = state
        .store
        .external_api_settings()
        .await
        .map_err(|error| Box::new(api_failure(StatusCode::INTERNAL_SERVER_ERROR, &error)))?;
    if !settings.enabled {
        return Err(Box::new(api_error(
            StatusCode::FORBIDDEN,
            "external API is disabled",
        )));
    }
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
        })
        .unwrap_or_default();
    if supplied.is_empty() || !constant_time_eq(supplied.as_bytes(), settings.api_key.as_bytes()) {
        return Err(Box::new(api_error(
            StatusCode::UNAUTHORIZED,
            "invalid API key",
        )));
    }
    Ok(())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let difference = left
        .iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        });
    difference == 0
}

async fn list_models(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if let Err(error) = authorized(&state, &headers).await {
        return *error;
    }
    match models::list(&state.store, &state.plugins).await {
        Ok(models) => Json(models::response(&models)).into_response(),
        Err(error @ Error::Config(_)) => api_error(StatusCode::CONFLICT, error),
        Err(error) => api_failure(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

async fn chat(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    generate(state, headers, body, Protocol::Chat).await
}

async fn responses(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    generate(state, headers, body, Protocol::Responses).await
}

async fn messages(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    generate(state, headers, body, Protocol::Messages).await
}

async fn generate(
    state: ApiState,
    headers: HeaderMap,
    body: Value,
    protocol: Protocol,
) -> Response {
    if let Err(error) = authorized(&state, &headers).await {
        return *error;
    }
    let Some(public_model_id) = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return api_error(StatusCode::BAD_REQUEST, "model is required");
    };
    let models = match models::list(&state.store, &state.plugins).await {
        Ok(models) => models,
        Err(error @ Error::Config(_)) => return api_error(StatusCode::CONFLICT, error),
        Err(error) => {
            return api_failure(StatusCode::INTERNAL_SERVER_ERROR, &error);
        }
    };
    let Some(model) = models
        .iter()
        .find(|model| model.public_id == public_model_id)
    else {
        return api_error(StatusCode::NOT_FOUND, "model not found");
    };
    let parsed = match protocol::parse(protocol, &body) {
        Ok(parsed) => parsed,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, error),
    };
    let id = format!("external-api:{}", uuid::Uuid::new_v4());
    let mut request = parsed.request;
    request.model.model_id = model.internal_id.clone();
    let cancellation = CancellationToken::new();
    if let Err(error) = crate::run::vision::prepare_for_request(
        &state.store,
        state.provider.as_ref(),
        &id,
        &request.model,
        &mut request.history,
        &cancellation,
    )
    .await
    {
        let status = match error {
            Error::Config(_) | Error::Protocol(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::BAD_GATEWAY,
        };
        return match error {
            Error::Config(message) | Error::Protocol(message) => api_error(status, message),
            error => api_failure(status, &error),
        };
    }
    let invocation = ModelInvocation {
        client_source: crate::model::CallClient::ExternalApi,
        call_id: id.clone(),
        run_id: id.clone(),
        conversation_id: id.clone(),
        provider_call_index: 0,
        purpose: crate::model::CallPurpose::Chat,
        request,
    };
    let stream = state.provider.stream(invocation, cancellation.clone());
    if parsed.stream {
        output::streamed(protocol, stream, cancellation, id, parsed.public_model_id)
    } else {
        match output::complete(protocol, stream, &id, &parsed.public_model_id).await {
            Ok(response) => response.into_response(),
            Err(Error::Protocol(message)) => api_error(StatusCode::BAD_REQUEST, message),
            Err(error) => api_failure(StatusCode::BAD_GATEWAY, &error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{api_failure, constant_time_eq};
    use crate::Error;
    use axum::{
        body::to_bytes,
        http::{header, StatusCode},
        response::IntoResponse,
    };

    #[test]
    fn external_api_keys_are_compared_without_early_exit() {
        assert!(constant_time_eq(b"same-key", b"same-key"));
        assert!(!constant_time_eq(b"same-key", b"other-key"));
        assert!(!constant_time_eq(b"same-key", b"same-key-longer"));
        assert!(!constant_time_eq(b"", b"non-empty"));
    }

    #[tokio::test]
    async fn api_failure_redacts_upstream_body_and_keeps_stable_code() {
        let error = Error::UpstreamRejected {
            label: "upstream HTTP".into(),
            status: 502,
            body: "secret-body sk-live-123".into(),
            retry_after_secs: None,
        };
        let response = api_failure(StatusCode::BAD_GATEWAY, &error).into_response();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = value["error"]["message"].as_str().unwrap();
        assert!(message.contains("BYOK-UPSTREAM_HTTP"), "{message}");
        assert!(!message.contains("secret-body"), "{message}");
        assert!(!message.contains("sk-live-123"), "{message}");
        assert_eq!(value["error"]["type"], "server_error");
    }
}
