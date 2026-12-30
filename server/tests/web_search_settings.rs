//! Web search settings + API provider shapes, end to end through the same `WebSearch`
//! production uses (`WebSearch::managed(store)`).
//!
//! What this pins:
//! - The catalog exposes the new providers; keyed providers are off by default and are
//!   not eligible without a stored key.
//! - "Disable all" is silent: `search()` returns a typed disabled error with zero
//!   outbound requests and no cache entry for the disabled state.
//! - Single-engine mode picks the preferred eligible engine (or falls back to the first);
//!   multiple mode keeps catalog order and skips ineligible ids.
//! - A settings change changes the plan fingerprint, so the same query is re-searched.
//! - Each API provider sends the documented method/header/body and parses the
//!   documented response shape (TinyFish / AnySearch / Firecrawl / Parallel / OpenCode).
//! - Missing keys and provider HTTP errors never reach the network / echo the body.
//!
//! The stub servers listen on loopback; the managed client follows the store's proxy
//! settings, which `test_store` sets to Direct.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use cursor_server::search::{build_api_engine, catalog_entries, resolve_plan_ids, WebSearch};
use cursor_server::store::{
    ProxyMode, ProxySettingsInput, SearchStrategy, Store, WebSearchSettingsInput,
};

async fn test_store() -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", directory.path().join("test.db").display());
    let store = Store::connect(&url).await.unwrap();
    store
        .set_proxy_settings(ProxySettingsInput {
            mode: ProxyMode::Direct,
            ..Default::default()
        })
        .await
        .unwrap();
    (directory, store)
}

#[derive(Clone, Default)]
struct Stub {
    hits: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Seen>>>,
    respond: Arc<Mutex<Vec<u8>>>,
}

#[derive(Clone)]
struct Seen {
    path: String,
    authorization: String,
    x_api_key: String,
    x_subscription_token: String,
    body: String,
}

impl Stub {
    async fn start(json: serde_json::Value) -> (Self, String) {
        let stub = Self::default();
        *stub.respond.lock().unwrap() = json.to_string().into_bytes();
        let router = Router::new().fallback(echo).with_state(stub.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (stub, format!("http://{address}"))
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }

    fn count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn reset_count(&self) {
        self.hits.store(0, Ordering::SeqCst);
    }
}

async fn echo(
    State(stub): State<Stub>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    stub.hits.fetch_add(1, Ordering::SeqCst);
    let header_text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    stub.seen.lock().unwrap().push(Seen {
        path: uri.to_string(),
        authorization: header_text("authorization"),
        x_api_key: header_text("x-api-key"),
        x_subscription_token: header_text("x-subscription-token"),
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    let json = stub.respond.lock().unwrap().clone();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        json,
    )
        .into_response()
}

fn input(strategy: SearchStrategy, enabled: &[&str]) -> WebSearchSettingsInput {
    WebSearchSettingsInput {
        strategy,
        enabled: enabled.iter().map(|id| id.to_string()).collect(),
        single_provider: None,
        keys: Default::default(),
        clear_keys: vec![],
    }
}

// ── catalog & eligibility ───────────────────────────────────────────────────────

#[test]
fn catalog_exposes_original_23_rows_plus_the_six_new_ones_without_duplicates() {
    let entries = catalog_entries();
    let ids: Vec<&str> = entries.iter().map(|entry| entry.id).collect();
    assert_eq!(ids.len(), 37, "{ids:?}");
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), ids.len(), "duplicate ids: {ids:?}");
    for id in [
        "deepseek",
        "tavily",
        "brave_api",
        "exa",
        "serper",
        "bocha",
        "zhipu",
        "tinyfish",
        "anysearch",
        "firecrawl",
        "parallel",
        "opencode",
        "duckduckgo_lite",
    ] {
        assert!(ids.contains(&id), "missing {id}");
    }
    let by_id = |id: &str| entries.iter().find(|entry| entry.id == id).unwrap();
    for id in [
        "deepseek",
        "tavily",
        "brave_api",
        "exa",
        "serper",
        "bocha",
        "zhipu",
        "tinyfish",
        "firecrawl",
        "parallel",
        "opencode",
    ] {
        assert!(
            !by_id(id).eligible(false) && by_id(id).eligible(true),
            "{id} requires a key"
        );
    }
    assert!(by_id("anysearch").eligible(false) && by_id("anysearch").eligible(true));
    assert!(by_id("bing").eligible(false));
    // Keyed commercial providers and fragile general scrapers are off at first boot;
    // the durable JSON scrapers are on.
    for id in [
        "deepseek",
        "tavily",
        "brave_api",
        "exa",
        "serper",
        "bocha",
        "zhipu",
        "tinyfish",
        "anysearch",
        "firecrawl",
        "parallel",
        "opencode",
        "google",
        "duckduckgo",
        "duckduckgo_lite",
    ] {
        assert!(
            !by_id(id).default_enabled,
            "{id} must not be enabled by default"
        );
    }
    assert!(by_id("bing").default_enabled);
    assert!(by_id("wikipedia").default_enabled);
    // Twelve commercial API rows carry an ApiConfig, with mainstream providers first.
    let apis: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.api.is_some())
        .map(|entry| entry.id)
        .collect();
    assert_eq!(
        apis,
        vec![
            "deepseek",
            "tavily",
            "brave_api",
            "exa",
            "serper",
            "bocha",
            "zhipu",
            "firecrawl",
            "parallel",
            "tinyfish",
            "keenable",
            "anysearch",
            "opencode",
        ]
    );
    assert_eq!(
        by_id("brave_api").api.unwrap().header,
        "x-subscription-token"
    );
    assert_eq!(by_id("exa").api.unwrap().header, "x-api-key");
    assert_eq!(by_id("serper").api.unwrap().header, "x-api-key");
    assert_eq!(by_id("tinyfish").api.unwrap().header, "x-api-key");
    assert_eq!(by_id("parallel").api.unwrap().header, "x-api-key");
    assert_eq!(by_id("deepseek").api.unwrap().header, "authorization");
    assert_eq!(by_id("tavily").api.unwrap().header, "authorization");
    assert_eq!(by_id("bocha").api.unwrap().header, "authorization");
    assert_eq!(by_id("zhipu").api.unwrap().header, "authorization");
    assert_eq!(by_id("opencode").api.unwrap().header, "authorization");
    assert_eq!(by_id("opencode").api.unwrap().prefix, "Bearer ");
}

#[tokio::test]
async fn first_boot_defaults_keep_durable_scrapers_and_no_keys() {
    let (_dir, store) = test_store().await;
    let settings = store.web_search_settings().await.unwrap();
    assert!(settings.keys.is_empty());
    let enabled = resolve_plan_ids(&settings).unwrap();
    assert!(
        enabled.contains(&"bing")
            && enabled.contains(&"wikipedia")
            && enabled.contains(&"stackoverflow")
    );
    for id in [
        "tinyfish",
        "anysearch",
        "firecrawl",
        "parallel",
        "opencode",
        "google",
        "duckduckgo",
        "duckduckgo_lite",
    ] {
        assert!(
            !enabled.contains(&id),
            "{id} must not be enabled by default: {enabled:?}"
        );
    }
}

// ── settings persistence ────────────────────────────────────────────────────────

#[tokio::test]
async fn view_exposes_the_new_providers_and_never_plaintext_keys() {
    let (_dir, store) = test_store().await;
    let view = store.web_search_settings_view().await.unwrap();
    let ids: Vec<&str> = view.providers.iter().map(|p| p.id.as_str()).collect();
    for id in [
        "tinyfish",
        "anysearch",
        "firecrawl",
        "parallel",
        "opencode",
        "duckduckgo_lite",
        "bing",
    ] {
        assert!(ids.contains(&id), "missing {id} in {ids:?}");
    }
    let by_id = |id: &str| view.providers.iter().find(|p| p.id == id).unwrap();
    assert!(by_id("tinyfish").requires_key && by_id("tinyfish").accepts_key);
    assert!(!by_id("anysearch").requires_key);
    assert!(by_id("anysearch").keyless_allowed && by_id("anysearch").accepts_key);
    assert!(by_id("opencode").requires_key);
    assert!(!by_id("bing").accepts_key);

    let mut with_key = input(SearchStrategy::Multiple, &["tinyfish"]);
    with_key
        .keys
        .insert("tinyfish".into(), "tf-secret-key".into());
    store.set_web_search_settings(with_key).await.unwrap();
    let json = serde_json::to_string(&store.web_search_settings_view().await.unwrap()).unwrap();
    assert!(
        !json.contains("tf-secret-key"),
        "plaintext key leaked: {json}"
    );
    let tinyfish = store
        .web_search_settings_view()
        .await
        .unwrap()
        .providers
        .into_iter()
        .find(|p| p.id == "tinyfish")
        .unwrap();
    assert!(tinyfish.key_configured && tinyfish.enabled);
}

#[tokio::test]
async fn saving_with_an_empty_key_keeps_the_stored_one_and_clear_keys_removes_it() {
    let (_dir, store) = test_store().await;
    let mut saved = input(SearchStrategy::Multiple, &["tinyfish"]);
    saved.keys.insert("tinyfish".into(), "tf-key".into());
    store.set_web_search_settings(saved).await.unwrap();

    let mut keep = input(SearchStrategy::Multiple, &["tinyfish"]);
    keep.keys.insert("tinyfish".into(), "   ".into());
    store.set_web_search_settings(keep).await.unwrap();
    assert_eq!(
        store.web_search_settings().await.unwrap().key("tinyfish"),
        Some("tf-key")
    );

    let mut clear = input(SearchStrategy::Multiple, &["tinyfish"]);
    clear.clear_keys.push("tinyfish".into());
    store.set_web_search_settings(clear).await.unwrap();
    assert!(store
        .web_search_settings()
        .await
        .unwrap()
        .key("tinyfish")
        .is_none());

    // A key for a scraper that never authenticates is dropped, not stored.
    let mut stray = input(SearchStrategy::Multiple, &["bing"]);
    stray.keys.insert("bing".into(), "should-not-stick".into());
    store.set_web_search_settings(stray).await.unwrap();
    assert!(store
        .web_search_settings()
        .await
        .unwrap()
        .key("bing")
        .is_none());
}

#[tokio::test]
async fn unknown_ids_and_unknown_keys_are_rejected_loudly() {
    let (_dir, store) = test_store().await;
    let error = store
        .set_web_search_settings(input(SearchStrategy::Multiple, &["not-an-engine"]))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("unknown web search engine"),
        "{error}"
    );

    let mut bad_single = input(SearchStrategy::Single, &["bing"]);
    bad_single.single_provider = Some("nope".into());
    let error = store.set_web_search_settings(bad_single).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unknown single web search engine"),
        "{error}"
    );

    let mut bad_key = input(SearchStrategy::Multiple, &[]);
    bad_key.keys.insert("not-an-engine".into(), "k".into());
    let error = store.set_web_search_settings(bad_key).await.unwrap_err();
    assert!(
        error.to_string().contains("unknown web search engine"),
        "{error}"
    );
}

// ── disable all / eligibility / strategies (pure plan resolution) ───────────────

#[tokio::test]
async fn disabled_settings_resolve_to_a_typed_disabled_error_not_an_engine_list() {
    let (_dir, store) = test_store().await;
    store
        .set_web_search_settings(input(SearchStrategy::Multiple, &[]))
        .await
        .unwrap();
    // Managed path: no outbound call, typed error.
    let search = WebSearch::managed(store.clone());
    let error = search
        .search("anything")
        .await
        .expect_err("disabled must be an error");
    assert!(error.is_disabled(), "{error}");
    assert!(error.to_string().contains("Settings"), "{error}");

    // Plan resolution agrees.
    let settings = store.web_search_settings().await.unwrap();
    let error = resolve_plan_ids(&settings).unwrap_err();
    assert!(error.is_disabled(), "{error}");

    // Saving enabled engines again makes the very next call work again (no cached
    // disabled state to get stuck on).
    let view = store
        .set_web_search_settings(input(SearchStrategy::Multiple, &["wikipedia"]))
        .await
        .unwrap();
    assert_eq!(view.enabled, vec!["wikipedia"]);
}

#[tokio::test]
async fn only_keyed_providers_enabled_without_keys_is_not_the_disabled_message_but_lists_them() {
    let (_dir, store) = test_store().await;
    store
        .set_web_search_settings(input(SearchStrategy::Multiple, &["tinyfish", "opencode"]))
        .await
        .unwrap();
    let search = WebSearch::managed(store.clone());
    let error = search
        .search("q")
        .await
        .expect_err("no keys, no eligible engines");
    assert!(!error.is_disabled(), "{error}");
    assert!(error.to_string().contains("needs an API key"), "{error}");
    assert!(
        error.to_string().contains("tinyfish") && error.to_string().contains("opencode"),
        "{error}"
    );
}

#[tokio::test]
async fn single_mode_uses_the_preferred_eligible_engine_or_falls_back_to_the_first() {
    let (_dir, store) = test_store().await;
    let mut settings = store.web_search_settings().await.unwrap();
    settings.strategy = SearchStrategy::Single;
    settings.enabled = vec!["bing".into(), "wikipedia".into(), "tinyfish".into()];
    settings.single_provider = Some("tinyfish".into());
    settings.keys.clear();
    // tinyfish is preferred but ineligible without a key -> first eligible enabled engine
    // in catalog order (bing precedes wikipedia).
    assert_eq!(resolve_plan_ids(&settings).unwrap(), vec!["bing"]);

    settings.keys.insert("tinyfish".into(), "tf".into());
    assert_eq!(resolve_plan_ids(&settings).unwrap(), vec!["tinyfish"]);

    // Preferred engine that is enabled but ineligible (firecrawl: no key, not enabled)
    // falls back to the first eligible enabled engine in catalog order (bing).
    settings.single_provider = Some("firecrawl".into());
    assert_eq!(resolve_plan_ids(&settings).unwrap(), vec!["bing"]);
    // Preferred engine that IS enabled and keyed is used.
    settings.single_provider = Some("tinyfish".into());
    assert_eq!(resolve_plan_ids(&settings).unwrap(), vec!["tinyfish"]);

    // No preferred engine -> first eligible enabled in catalog order; keys cleared -> bing.
    settings.single_provider = None;
    settings.keys.clear();
    assert_eq!(resolve_plan_ids(&settings).unwrap(), vec!["bing"]);

    settings.enabled.clear();
    let error = resolve_plan_ids(&settings).unwrap_err();
    assert!(error.is_disabled(), "{error}");
}

#[tokio::test]
async fn multiple_mode_keeps_catalog_order_and_only_eligible_ids() {
    let (_dir, store) = test_store().await;
    let mut settings = store.web_search_settings().await.unwrap();
    settings.strategy = SearchStrategy::Multiple;
    settings.enabled = vec![
        "wikipedia".into(),
        "tinyfish".into(),
        "bing".into(),
        "firecrawl".into(),
        "not-real".into(),
    ];
    settings.keys.clear();
    assert_eq!(
        resolve_plan_ids(&settings).unwrap(),
        vec!["bing", "wikipedia"]
    );
    settings.keys.insert("tinyfish".into(), "k".into());
    assert_eq!(
        resolve_plan_ids(&settings).unwrap(),
        vec!["bing", "wikipedia", "tinyfish"]
    );
    // Unknown ids are filtered by eligibility (they can never be saved via the API,
    // but a hand-edited row must not crash the search path).
    settings.enabled.push("anything-else".into());
    assert_eq!(resolve_plan_ids(&settings).unwrap().len(), 3);
}

#[tokio::test]
async fn plan_fingerprint_changes_when_strategy_toggle_set_or_key_presence_changes() {
    let (_dir, store) = test_store().await;
    let mut settings = store.web_search_settings().await.unwrap();
    settings.strategy = SearchStrategy::Multiple;
    settings.enabled = vec!["bing".into(), "wikipedia".into()];
    settings.keys.clear();
    let base = cursor_server::search::resolve_plan(&settings)
        .unwrap()
        .fingerprint
        .clone();

    let mut more = settings.clone();
    more.enabled.push("stackoverflow".into());
    assert_ne!(
        base,
        cursor_server::search::resolve_plan(&more)
            .unwrap()
            .fingerprint
    );

    let mut single = settings.clone();
    single.strategy = SearchStrategy::Single;
    single.single_provider = Some("wikipedia".into());
    assert_ne!(
        base,
        cursor_server::search::resolve_plan(&single)
            .unwrap()
            .fingerprint
    );

    let mut keyed = settings.clone();
    keyed.enabled = vec!["tinyfish".into(), "bing".into()];
    let without_key = cursor_server::search::resolve_plan(&keyed)
        .unwrap()
        .fingerprint;
    keyed.keys.insert("tinyfish".into(), "k".into());
    let with_key = cursor_server::search::resolve_plan(&keyed)
        .unwrap()
        .fingerprint;
    assert_ne!(
        without_key, with_key,
        "gaining a key changes the effective engine set"
    );
}

// ── API provider request/response shapes against loopback stubs ─────────────────

#[tokio::test]
async fn opencode_request_and_response_match_the_documented_http_api() {
    // Docs: POST https://opencode.ai/console/api/websearch
    //   Authorization: Bearer oc_sk_…   body {"query": "…"}  (1–500 chars, trimmed, 4 KB body)
    //   response { providerID: "opencode", results: [{ url, title, content }] } (title may be missing)
    let (stub, origin) = Stub::start(serde_json::json!({
        "providerID": "opencode",
        "results": [
            {"url": "https://bun.sh/blog/bun-v1.3", "title": "Bun v1.3", "content": "Bun v1.3 adds ..."},
            {"url": "https://example.com/no-title", "content": "content only"}
        ]
    }))
    .await;
    let engine = build_api_engine("opencode", &origin, Some("oc_sk_testkey")).unwrap();
    let hits = engine
        .search(&reqwest::Client::new(), "latest Bun release notes")
        .await
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].title, "Bun v1.3");
    assert_eq!(hits[0].url, "https://bun.sh/blog/bun-v1.3");
    assert!(hits[0].chunk.contains("Bun v1.3 adds"));
    assert_eq!(hits[0].engines, vec!["opencode"]);
    assert_eq!(
        hits[1].title, "example.com",
        "missing title falls back to the host label"
    );
    let seen = stub.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].authorization, "Bearer oc_sk_testkey");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"query": "latest Bun release notes"})
    );
    // The stub origin has no path, so "/" is the only path observable; the Authorization
    // header + JSON body above are the request-shape contract.
    assert_eq!(seen[0].path, "/");
}

#[tokio::test]
async fn zhipu_and_opencode_clamp_overlong_queries_to_upstream_limits() {
    let (stub, origin) = Stub::start(serde_json::json!({
        "providerID": "opencode",
        "results": []
    }))
    .await;
    let client = reqwest::Client::new();
    let _ = build_api_engine("opencode", &origin, Some("oc_sk_testkey"))
        .unwrap()
        .search(&client, &"词".repeat(520))
        .await
        .unwrap();
    let seen = stub.take();
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["query"].as_str().unwrap().chars().count(), 500);

    *stub.respond.lock().unwrap() = serde_json::json!({
        "id": "req-1",
        "search_result": []
    })
    .to_string()
    .into_bytes();
    let _ = build_api_engine("zhipu", &origin, Some("zp-key"))
        .unwrap()
        .search(&client, &"字".repeat(85))
        .await
        .unwrap();
    let seen = stub.take();
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["search_query"].as_str().unwrap().chars().count(), 70);
}

#[tokio::test]
async fn anysearch_sends_bearer_only_when_a_key_is_saved_and_works_anonymously() {
    // Docs: POST https://api.anysearch.com/v1/search
    //   Authorization: Bearer optional; anonymous allowed on a per-IP daily quota.
    //   body {"query": "…", "max_results": 10}
    //   response { code: 0, data: { results: [{ title, url, snippet }] } }
    let (stub, origin) = Stub::start(serde_json::json!({
        "code": 0, "message": "success",
        "data": {"results": [{"title": "Example source", "url": "https://example.com/article", "snippet": "A short source summary."}], "metadata": {"total_results": 1}}
    }))
    .await;

    let anonymous = build_api_engine("anysearch", &origin, None).unwrap();
    let hits = anonymous
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Example source");
    let seen = stub.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].authorization, "",
        "anonymous must not send an Authorization header"
    );
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["max_results"], serde_json::json!(10));
    assert_eq!(body["query"], "q");

    let keyed = build_api_engine("anysearch", &origin, Some("as-key")).unwrap();
    let _ = keyed.search(&reqwest::Client::new(), "q").await.unwrap();
    let seen = stub.take();
    assert_eq!(seen[0].authorization, "Bearer as-key");
}

#[tokio::test]
async fn firecrawl_parallel_tinyfish_shapes_and_missing_key_guard() {
    // Firecrawl: POST /v2/search, Bearer, {"query","limit"} -> data.web[{title,url,description}]
    let (stub, origin) = Stub::start(serde_json::json!({
        "success": true,
        "data": {"web": [{"title": "ML Survey", "url": "https://arxiv.org/abs/1", "description": "Latest advances"}]}
    }))
    .await;
    let hits = build_api_engine("firecrawl", &origin, Some("fc-key"))
        .unwrap()
        .search(&reqwest::Client::new(), "ml")
        .await
        .unwrap();
    assert_eq!(hits[0].title, "ML Survey");
    assert_eq!(hits[0].chunk, "Latest advances");
    let seen = stub.take();
    assert_eq!(seen[0].authorization, "Bearer fc-key");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&seen[0].body).unwrap()["limit"],
        10
    );

    // Parallel: POST /v1/search, x-api-key, objective + search_queries + mode + advanced_settings
    // -> results[{title,url,excerpts:[…]}]; excerpts are joined into the snippet.
    let (stub, origin) = Stub::start(serde_json::json!({
        "search_id": "s1",
        "results": [{"title": "Parallel raises", "url": "https://example.com/p", "excerpts": ["first excerpt", "second excerpt"]}]
    }))
    .await;
    let hits = build_api_engine("parallel", &origin, Some("par-key"))
        .unwrap()
        .search(&reqwest::Client::new(), "Parallel Web Systems funding")
        .await
        .unwrap();
    assert_eq!(hits[0].title, "Parallel raises");
    assert!(
        hits[0].chunk.contains("first excerpt") && hits[0].chunk.contains("second excerpt"),
        "{}",
        hits[0].chunk
    );
    let seen = stub.take();
    assert_eq!(seen[0].x_api_key, "par-key");
    assert_eq!(seen[0].authorization, "");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert!(body["objective"]
        .as_str()
        .unwrap()
        .contains("Parallel Web Systems funding"));
    assert_eq!(
        body["search_queries"],
        serde_json::json!(["Parallel Web Systems funding"])
    );
    assert_eq!(body["mode"], "fast");
    assert_eq!(body["advanced_settings"]["max_results"], 10);
    assert!(
        body.get("max_results").is_none(),
        "v1 rejects top-level max_results"
    );

    // TinyFish: GET /?query=…, X-API-Key required -> results[{title,url,snippet}]
    let (stub, origin) = Stub::start(serde_json::json!({
        "query": "q", "results": [{"position": 1, "title": "Tiny Hit", "url": "https://example.com/t", "snippet": "tiny snippet", "site_name": "example.com"}], "total_results": 1
    }))
    .await;
    let hits = build_api_engine("tinyfish", &origin, Some("tf-key"))
        .unwrap()
        .search(&reqwest::Client::new(), "tiny query")
        .await
        .unwrap();
    assert_eq!(hits[0].title, "Tiny Hit");
    assert_eq!(hits[0].chunk, "tiny snippet");
    let seen = stub.take();
    assert_eq!(seen[0].x_api_key, "tf-key");
    assert_eq!(
        seen[0].path, "/?query=tiny+query",
        "GET TinyFish must preserve its query parameter template"
    );
    assert!(
        seen[0].body.is_empty(),
        "GET TinyFish must not send a request body"
    );

    // Required key absent -> no request at all, an error naming the requirement.
    stub.reset_count();
    let error = build_api_engine("tinyfish", &origin, None)
        .unwrap()
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap_err();
    assert!(error.contains("requires an API key"), "{error}");
    assert_eq!(
        stub.count(),
        0,
        "a keyed provider without its key must not reach the network"
    );
}

#[tokio::test]
async fn provider_http_errors_map_to_short_reasons_without_echoing_the_body() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let app = Router::new().fallback(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"error":{"message":"secret detail from provider"}}"#,
                )
            }
        });
        let _ = axum::serve(listener, app).await;
    });
    let error = build_api_engine("opencode", &format!("http://{address}"), Some("oc_sk_x"))
        .unwrap()
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap_err();
    assert!(error.contains("429"), "{error}");
    assert!(error.contains("rate limit"), "{error}");
    assert!(
        !error.contains("secret detail"),
        "provider body must not be echoed: {error}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "no automatic retry on 429 (would re-bill)"
    );
}

#[tokio::test]
async fn malformed_or_wrong_envelope_responses_are_errors_not_panics() {
    // OpenCode 200 with a foreign providerID must not be accepted as results.
    let (_stub, origin) = Stub::start(serde_json::json!({
        "providerID": "someone-else",
        "results": [{"url": "https://example.com/a", "title": "A"}]
    }))
    .await;
    let error = build_api_engine("opencode", &origin, Some("k"))
        .unwrap()
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap_err();
    assert!(error.contains("providerID"), "{error}");

    // Non-JSON 200 body.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let app = Router::new().fallback(|| async { "this is not json" });
        let _ = axum::serve(listener, app).await;
    });
    let error = build_api_engine("firecrawl", &format!("http://{address}"), Some("k"))
        .unwrap()
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap_err();
    assert!(error.contains("response failed"), "{error}");

    // 200 with an empty result array is legal for OpenCode (no error, zero hits).
    let (_stub, origin) =
        Stub::start(serde_json::json!({"providerID": "opencode", "results": []})).await;
    let hits = build_api_engine("opencode", &origin, Some("k"))
        .unwrap()
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap();
    assert!(hits.is_empty());
}

#[tokio::test]
async fn mainstream_api_providers_send_documented_shapes_and_parse_results() {
    let client = reqwest::Client::new();

    // DeepSeek Search: POST /v1/tools/search, Authorization: Bearer, summary preferred with snippet fallback.
    let (stub, origin) = Stub::start(serde_json::json!({
        "type": "text",
        "results": [
            {"title": "DS Full", "url": "https://example.com/ds1", "summary": "ds summary", "snippet": "ds short"},
            {"title": "DS Fallback", "url": "https://example.com/ds2", "summary": "", "snippet": "ds fallback snippet"}
        ]
    }))
    .await;
    let hits = build_api_engine("deepseek", &origin, Some("ds-key"))
        .unwrap()
        .search(&client, "deepseek v4")
        .await
        .unwrap();
    assert_eq!(hits[0].title, "DS Full");
    assert_eq!(hits[0].chunk, "ds summary");
    assert_eq!(hits[1].chunk, "ds fallback snippet");
    let seen = stub.take();
    assert_eq!(seen[0].authorization, "Bearer ds-key");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["query"], "deepseek v4");
    assert_eq!(body["count"], 10);

    // Tavily: POST /search, Authorization: Bearer, results[].content.
    let (stub, origin) = Stub::start(serde_json::json!({
        "results": [{"title": "Tavily Hit", "url": "https://example.com/tv", "content": "tavily text"}]
    }))
    .await;
    let hits = build_api_engine("tavily", &origin, Some("tvly-key"))
        .unwrap()
        .search(&client, "rust async")
        .await
        .unwrap();
    assert_eq!(hits[0].chunk, "tavily text");
    let seen = stub.take();
    assert_eq!(seen[0].authorization, "Bearer tvly-key");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["query"], "rust async");
    assert_eq!(body["max_results"], 10);
    assert_eq!(body["search_depth"], "basic");

    // Brave Search API: GET /res/v1/web/search, X-Subscription-Token, empty web omits results cleanly.
    let (stub, origin) = Stub::start(serde_json::json!({
        "type": "search",
        "web": {"results": [{"title": "Brave Hit", "url": "https://example.com/br", "description": "brave desc"}]}
    }))
    .await;
    let hits = build_api_engine("brave_api", &origin, Some("brave-key"))
        .unwrap()
        .search(&client, "brave api")
        .await
        .unwrap();
    assert_eq!(hits[0].chunk, "brave desc");
    let seen = stub.take();
    assert_eq!(seen[0].x_subscription_token, "brave-key");
    assert_eq!(seen[0].path, "/?q=brave+api&count=10");
    assert!(seen[0].body.is_empty(), "GET Brave API sends no body");

    *stub.respond.lock().unwrap() = serde_json::json!({"type": "search"})
        .to_string()
        .into_bytes();
    let empty = build_api_engine("brave_api", &origin, Some("brave-key"))
        .unwrap()
        .search(&client, "empty")
        .await
        .unwrap();
    assert!(
        empty.is_empty(),
        "Brave zero-hit response without `web` is empty, not an error"
    );

    // Exa: POST /search, x-api-key, highlights array with text fallback.
    let (stub, origin) = Stub::start(serde_json::json!({
        "results": [
            {"title": "Exa One", "url": "https://example.com/ex1", "highlights": ["part a", "part b"]},
            {"title": "Exa Fallback", "url": "https://example.com/ex2", "highlights": [], "text": "full page text"}
        ]
    }))
    .await;
    let hits = build_api_engine("exa", &origin, Some("exa-key"))
        .unwrap()
        .search(&client, "neural search")
        .await
        .unwrap();
    assert_eq!(hits[0].chunk, "part a part b");
    assert_eq!(hits[1].chunk, "full page text");
    let seen = stub.take();
    assert_eq!(seen[0].x_api_key, "exa-key");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["query"], "neural search");
    assert_eq!(body["numResults"], 10);
    assert_eq!(body["contents"]["highlights"], true);

    // Serper: POST /search, X-API-KEY, organic array; empty searchParameters response is valid empty.
    let (stub, origin) = Stub::start(serde_json::json!({
        "searchParameters": {"q": "serper test"},
        "organic": [{"title": "Serper Hit", "link": "https://example.com/sp", "snippet": "serper snip"}]
    }))
    .await;
    let hits = build_api_engine("serper", &origin, Some("serper-key"))
        .unwrap()
        .search(&client, "serper test")
        .await
        .unwrap();
    assert_eq!(hits[0].url, "https://example.com/sp");
    assert_eq!(hits[0].chunk, "serper snip");
    let seen = stub.take();
    assert_eq!(seen[0].x_api_key, "serper-key");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["q"], "serper test");
    assert_eq!(body["num"], 10);

    *stub.respond.lock().unwrap() = serde_json::json!({"searchParameters": {"q": "empty"}})
        .to_string()
        .into_bytes();
    let empty = build_api_engine("serper", &origin, Some("serper-key"))
        .unwrap()
        .search(&client, "empty")
        .await
        .unwrap();
    assert!(
        empty.is_empty(),
        "Serper zero-hit response without `organic` is empty"
    );

    // Bocha: POST /v1/web-search, Authorization: Bearer, data.webPages.value, summary -> snippet fallback.
    let (stub, origin) = Stub::start(serde_json::json!({
        "code": 200,
        "data": {"webPages": {"value": [
            {"name": "Bocha Hit", "url": "https://example.com/bc1", "summary": "bocha summary", "snippet": "short"},
            {"name": "Bocha Fallback", "url": "https://example.com/bc2", "summary": null, "snippet": "bocha snip"}
        ]}}
    }))
    .await;
    let hits = build_api_engine("bocha", &origin, Some("bocha-key"))
        .unwrap()
        .search(&client, "bocha test")
        .await
        .unwrap();
    assert_eq!(hits[0].title, "Bocha Hit");
    assert_eq!(hits[0].chunk, "bocha summary");
    assert_eq!(hits[1].chunk, "bocha snip");
    let seen = stub.take();
    assert_eq!(seen[0].authorization, "Bearer bocha-key");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["query"], "bocha test");
    assert_eq!(body["summary"], true);
    assert_eq!(body["count"], 10);

    // Bocha with code=200 and webPages=null is empty; code != 200 is an error.
    *stub.respond.lock().unwrap() = serde_json::json!({"code": 200, "data": {"webPages": null}})
        .to_string()
        .into_bytes();
    let empty = build_api_engine("bocha", &origin, Some("bocha-key"))
        .unwrap()
        .search(&client, "empty")
        .await
        .unwrap();
    assert!(empty.is_empty());
    *stub.respond.lock().unwrap() = serde_json::json!({"code": 401, "msg": "unauthorized"})
        .to_string()
        .into_bytes();
    let err = build_api_engine("bocha", &origin, Some("bocha-key"))
        .unwrap()
        .search(&client, "err")
        .await
        .unwrap_err();
    assert!(err.contains("provider returned code 401"), "{err}");

    // Zhipu BigModel: POST /api/paas/v4/web_search, Authorization: Bearer, search_result.
    let (stub, origin) = Stub::start(serde_json::json!({
        "id": "req-1",
        "search_result": [{"title": "Zhipu Hit", "link": "https://example.com/zp", "content": "zhipu content"}]
    }))
    .await;
    let hits = build_api_engine("zhipu", &origin, Some("zp-key"))
        .unwrap()
        .search(&client, "zhipu search")
        .await
        .unwrap();
    assert_eq!(hits[0].url, "https://example.com/zp");
    assert_eq!(hits[0].chunk, "zhipu content");
    let seen = stub.take();
    assert_eq!(seen[0].authorization, "Bearer zp-key");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["search_query"], "zhipu search");
    assert_eq!(body["search_engine"], "search_std");
    assert_eq!(body["count"], 10);

    *stub.respond.lock().unwrap() = serde_json::json!({"id": "req-empty"})
        .to_string()
        .into_bytes();
    let empty = build_api_engine("zhipu", &origin, Some("zp-key"))
        .unwrap()
        .search(&client, "empty")
        .await
        .unwrap();
    assert!(
        empty.is_empty(),
        "Zhipu zero-hit response without `search_result` is empty"
    );

    // Generic non-null `error` field in an HTTP 200 body must fail without echoing details.
    *stub.respond.lock().unwrap() = serde_json::json!({"error": {"message": "secret detail"}})
        .to_string()
        .into_bytes();
    let err = build_api_engine("zhipu", &origin, Some("zp-key"))
        .unwrap()
        .search(&client, "error")
        .await
        .unwrap_err();
    assert_eq!(err, "provider returned an error response", "{err}");
}

#[tokio::test]
async fn provider_default_urls_point_at_the_documented_endpoints() {
    let cases = [
        ("deepseek", "https://api.deepseek.com/v1/tools/search"),
        ("tavily", "https://api.tavily.com/search"),
        (
            "brave_api",
            "https://api.search.brave.com/res/v1/web/search?q={query}&count=10",
        ),
        ("exa", "https://api.exa.ai/search"),
        ("serper", "https://google.serper.dev/search"),
        ("bocha", "https://api.bocha.cn/v1/web-search"),
        ("zhipu", "https://open.bigmodel.cn/api/paas/v4/web_search"),
        ("tinyfish", "https://api.search.tinyfish.ai/?query={query}"),
        ("anysearch", "https://api.anysearch.com/v1/search"),
        ("firecrawl", "https://api.firecrawl.dev/v2/search"),
        ("parallel", "https://api.parallel.ai/v1/search"),
        ("opencode", "https://opencode.ai/console/api/websearch"),
    ];
    for (id, url) in cases {
        let config = cursor_server::search::api_config(id).expect(id);
        assert_eq!(config.url, url, "{id}");
    }
    // Store-less built-in engines contain only HTML/JSON scrapers; commercial API rows
    // (including anonymous AnySearch) stay opt-in via saved settings.
    let ids: Vec<&str> = cursor_server::search::engines()
        .iter()
        .map(|engine| engine_id(engine))
        .collect();
    for id in [
        "deepseek",
        "tavily",
        "brave_api",
        "exa",
        "serper",
        "bocha",
        "zhipu",
        "tinyfish",
        "anysearch",
        "firecrawl",
        "parallel",
        "opencode",
    ] {
        assert!(
            !ids.contains(&id),
            "commercial API provider {id} must not appear in store-less built-in engines"
        );
    }
}

#[tokio::test]
async fn debug_output_redacts_api_credentials() {
    let engine = build_api_engine("firecrawl", "http://127.0.0.1:1", Some("fc-secret-key-123"))
        .expect("firecrawl engine");
    assert_eq!(engine_id(&engine), "firecrawl");
    let debug_engine = format!("{engine:?}");
    assert!(debug_engine.contains("[REDACTED]"), "{debug_engine}");
    assert!(
        !debug_engine.contains("fc-secret-key-123"),
        "{debug_engine}"
    );

    let (_dir, store) = test_store().await;
    store
        .set_web_search_settings(WebSearchSettingsInput {
            strategy: SearchStrategy::Multiple,
            enabled: vec!["firecrawl".into()],
            single_provider: None,
            keys: [("firecrawl".into(), "fc-secret-key-456".into())]
                .into_iter()
                .collect(),
            clear_keys: Vec::new(),
        })
        .await
        .unwrap();
    let settings = store.web_search_settings().await.unwrap();
    let debug_settings = format!("{settings:?}");
    assert!(debug_settings.contains("firecrawl"), "{debug_settings}");
    assert!(
        !debug_settings.contains("fc-secret-key-456"),
        "{debug_settings}"
    );
}

#[tokio::test]
async fn persisted_dirty_settings_sanitize_blank_keys_and_unknown_single_provider() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", directory.path().join("test.db").display());
    let store = Store::connect(&url).await.unwrap();
    let dirty = serde_json::json!({
        "strategy": "single",
        "enabled": ["firecrawl", "removed-engine"],
        "single_provider": "removed-engine",
        "keys": { "firecrawl": "   " }
    });
    let raw_pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query(
        "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES ('web_search', ?, 0)",
    )
    .bind(dirty.to_string())
    .execute(&raw_pool)
    .await
    .unwrap();
    raw_pool.close().await;
    let settings = store.web_search_settings().await.unwrap();
    assert_eq!(settings.key("firecrawl"), None);
    let view = store.web_search_settings_view().await.unwrap();
    assert_eq!(view.single_provider, None);
    assert_eq!(view.enabled, vec!["firecrawl"]);
    let firecrawl = view
        .providers
        .iter()
        .find(|provider| provider.id == "firecrawl")
        .unwrap();
    assert!(!firecrawl.key_configured);
}

fn engine_id(engine: &cursor_server::search::SearchEngine) -> &'static str {
    // Debug is the only cross-crate way to read the id; it prints `id: "..."`.
    let debug = format!("{engine:?}");
    let start = debug.find("id: \"").unwrap() + 5;
    let end = debug[start..].find('"').unwrap() + start;
    let id = &debug[start..end];
    match id {
        "google" => "google",
        "bing" => "bing",
        "brave" => "brave",
        "duckduckgo" => "duckduckgo",
        "duckduckgo_lite" => "duckduckgo_lite",
        "startpage" => "startpage",
        "yahoo" => "yahoo",
        "mojeek" => "mojeek",
        "qwant" => "qwant",
        "ecosia" => "ecosia",
        "yandex" => "yandex",
        "baidu" => "baidu",
        "sogou" => "sogou",
        "so360" => "so360",
        "naver" => "naver",
        "seznam" => "seznam",
        "wikipedia" => "wikipedia",
        "github" => "github",
        "stackoverflow" => "stackoverflow",
        "crates_io" => "crates_io",
        "npm" => "npm",
        "pypi" => "pypi",
        "arxiv" => "arxiv",
        "crossref" => "crossref",
        "deepseek" => "deepseek",
        "tavily" => "tavily",
        "brave_api" => "brave_api",
        "exa" => "exa",
        "serper" => "serper",
        "bocha" => "bocha",
        "zhipu" => "zhipu",
        "tinyfish" => "tinyfish",
        "anysearch" => "anysearch",
        "firecrawl" => "firecrawl",
        "parallel" => "parallel",
        "opencode" => "opencode",
        _ => "unknown",
    }
}
