//! Keenable search provider: catalog row and documented request/response shape.

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use cursor_server::search::{api_config, build_api_engine, catalog_entries};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Seen {
    hits: Arc<Mutex<Vec<(String, String)>>>,
}

async fn echo(State(seen): State<Seen>, headers: HeaderMap, body: Bytes) -> Response {
    let key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    seen.hits
        .lock()
        .unwrap()
        .push((key, String::from_utf8_lossy(&body).into_owned()));
    let json = serde_json::json!({
        "query": "rust async",
        "mode": "pro",
        "results": [
            {"title": "Async in Rust", "url": "https://example.com/async", "snippet": "Futures and executors"}
        ]
    });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        json.to_string(),
    )
        .into_response()
}

#[test]
fn keenable_is_a_keyed_catalog_row_that_is_off_by_default() {
    let entries = catalog_entries();
    let row = entries
        .iter()
        .find(|entry| entry.id == "keenable")
        .expect("keenable row");
    assert!(row.accepts_key);
    assert!(!row.default_enabled);
    assert!(!row.eligible(false) && row.eligible(true));
    let config = api_config("keenable").expect("keenable api config");
    assert_eq!(config.url, "https://api.keenable.ai/v1/search");
    assert_eq!(config.header, "x-api-key");
    assert_eq!(config.prefix, "");
}

#[tokio::test]
async fn keenable_posts_query_with_x_api_key_and_reads_snippet() {
    let seen = Seen::default();
    let router = Router::new().fallback(echo).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let origin = format!("http://{address}");

    let missing = build_api_engine("keenable", &origin, None)
        .unwrap()
        .search(&reqwest::Client::new(), "rust async")
        .await;
    assert!(missing.is_err(), "no key must not send a request");
    assert!(seen.hits.lock().unwrap().is_empty());

    let hits = build_api_engine("keenable", &origin, Some("keen-test"))
        .unwrap()
        .search(&reqwest::Client::new(), "rust async")
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Async in Rust");
    assert_eq!(hits[0].url, "https://example.com/async");
    assert_eq!(hits[0].chunk, "Futures and executors");
    let recorded = seen.hits.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "keen-test");
    let body: serde_json::Value = serde_json::from_str(&recorded[0].1).unwrap();
    assert_eq!(body["query"], "rust async");
    assert_eq!(body["max_results"], 10);
}
