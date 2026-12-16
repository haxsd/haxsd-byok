//! Implements provider call inspection endpoints.
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderValue},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use crate::{
    store::{CallPageQuery, CALL_PAGE_DEFAULT_LIMIT, CALL_PAGE_MAX_LIMIT},
    Error, Result,
};

use super::ControlService;

/// 这些响应带请求头、路径里的凭据与正文碎片：任何缓存都不该留一份。
fn uncached(json: impl IntoResponse) -> Response {
    let mut response = json.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
pub struct CallQuery {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    per_client: bool,
}

pub async fn list(
    State(service): State<ControlService>,
    Query(query): Query<CallQuery>,
) -> Result<Response> {
    let calls = if query.per_client {
        service.calls_per_client(query.limit).await?
    } else {
        service.calls(query.limit).await?
    };
    Ok(uncached(Json(calls)))
}

#[derive(Deserialize)]
pub struct CallPageParams {
    limit: Option<i64>,
    offset: Option<i64>,
    client: Option<String>,
    status: Option<String>,
    route: Option<String>,
    model: Option<String>,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    q: Option<String>,
    #[serde(default)]
    degraded_only: bool,
}

impl CallPageParams {
    /// 参数非法直接 400：静默改成默认值会让"我明明筛了却看到全部"这种事无声发生。
    fn into_query(self) -> Result<CallPageQuery> {
        let limit = self.limit.unwrap_or(CALL_PAGE_DEFAULT_LIMIT);
        if !(1..=CALL_PAGE_MAX_LIMIT).contains(&limit) {
            return Err(Error::Config(format!(
                "limit must be between 1 and {CALL_PAGE_MAX_LIMIT}"
            )));
        }
        let offset = self.offset.unwrap_or(0);
        if offset < 0 {
            return Err(Error::Config("offset must not be negative".into()));
        }
        if let Some(status) = self.status.as_deref() {
            if !matches!(status, "completed" | "failed" | "other") {
                return Err(Error::Config(format!("unknown status filter: {status}")));
            }
        }
        if let Some(route) = self.route.as_deref() {
            if !matches!(route, "byok" | "official") {
                return Err(Error::Config(format!("unknown route filter: {route}")));
            }
        }
        if let (Some(from), Some(to)) = (self.from_ms, self.to_ms) {
            if from > to {
                return Err(Error::Config("from_ms must not be later than to_ms".into()));
            }
        }
        Ok(CallPageQuery {
            limit,
            offset,
            client: non_empty(self.client),
            status: non_empty(self.status),
            route: non_empty(self.route),
            model: non_empty(self.model),
            from_ms: self.from_ms,
            to_ms: self.to_ms,
            q: non_empty(self.q),
            degraded_only: self.degraded_only,
        })
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// 一页调用记录 + 全匹配集统计 + 模型下拉项。
pub async fn page(
    State(service): State<ControlService>,
    Query(params): Query<CallPageParams>,
) -> Result<Response> {
    let query = params.into_query()?;
    Ok(uncached(Json(service.calls_page(&query).await?)))
}

pub async fn detail(
    State(service): State<ControlService>,
    Path(call_id): Path<String>,
) -> Result<Response> {
    Ok(uncached(Json(service.call(&call_id).await?)))
}

fn default_limit() -> i64 {
    100
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        routing::get,
        Router,
    };
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;

    fn params() -> CallPageParams {
        CallPageParams {
            limit: None,
            offset: None,
            client: None,
            status: None,
            route: None,
            model: None,
            from_ms: None,
            to_ms: None,
            q: None,
            degraded_only: false,
        }
    }

    #[test]
    fn page_parameters_are_validated_before_the_query_runs() {
        let bad_limit = CallPageParams {
            limit: Some(0),
            ..params()
        };
        assert!(matches!(bad_limit.into_query(), Err(Error::Config(_))));

        let over_max = CallPageParams {
            limit: Some(CALL_PAGE_MAX_LIMIT + 1),
            ..params()
        };
        assert!(matches!(over_max.into_query(), Err(Error::Config(_))));

        let bad_range = CallPageParams {
            from_ms: Some(10),
            to_ms: Some(5),
            ..params()
        };
        assert!(matches!(bad_range.into_query(), Err(Error::Config(_))));

        let bad_status = CallPageParams {
            status: Some("running".into()),
            ..params()
        };
        assert!(matches!(bad_status.into_query(), Err(Error::Config(_))));

        let good = CallPageParams {
            limit: Some(20),
            offset: Some(40),
            client: Some("  ".into()),
            status: Some("failed".into()),
            route: Some("byok".into()),
            q: Some("gpt".into()),
            ..params()
        }
        .into_query()
        .expect("valid parameters");
        assert_eq!(good.limit, 20);
        assert_eq!(good.offset, 40);
        assert_eq!(good.client, None);
        assert_eq!(good.q.as_deref(), Some("gpt"));
    }

    #[tokio::test]
    async fn a_rejected_filter_reaches_the_client_as_bad_request() {
        let app = Router::new().route(
            "/page",
            get(|Query(params): Query<CallPageParams>| async move {
                match params.into_query() {
                    Ok(_) => StatusCode::NO_CONTENT.into_response(),
                    Err(error) => error.into_response(),
                }
            }),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/page?limit=1000")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn call_payloads_are_never_cached() {
        let app = Router::new().route(
            "/cached",
            get(|| async { uncached(Json(json!({ "ok": true }))) }),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/cached")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
    }
}
