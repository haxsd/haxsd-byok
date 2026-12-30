//! Web search settings + API provider shapes, end to end through the same `WebSearch`
//! production uses (`WebSearch::managed(store)`).
//!
//! What this pins:
//! - The catalog exposes the 8 mainstream commercial providers; keyed providers are off
//!   by default and are not eligible without a stored key.
//! - "Disable all" is silent: `search()` returns a typed disabled error with zero
//!   outbound requests and no cache entry for the disabled state.
//! - Single-engine mode picks the preferred eligible engine (or falls back to the first);
//!   multiple mode keeps catalog order and skips ineligible ids.
//! - A settings change (built-in or custom provider config) changes the plan fingerprint,
//!   so the same query is re-searched.
//! - Each built-in commercial provider sends the documented method/header/body and
//!   parses the documented response shape.
//! - User-defined custom search APIs support GET/POST, custom auth headers/prefix,
//!   AST-level `{{query}}` template substitution, JSON Pointer extraction, top-level
//!   key diagnostics, validation, and unsaved preview testing without leaking keys.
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
use cursor_server::search::{
    build_api_engine, build_custom_api_engine, catalog_entries, resolve_plan, resolve_plan_ids,
    test_provider, WebSearch,
};
use cursor_server::store::{
    CustomSearchMethod, CustomSearchProvider, ProxyMode, ProxySettingsInput, SearchStrategy, Store,
    WebSearchSettingsInput,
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
    x_custom_auth: String,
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
        x_custom_auth: header_text("x-custom-auth"),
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
        custom_providers: None,
    }
}

fn strs(ids: &[String]) -> Vec<&str> {
    ids.iter().map(String::as_str).collect()
}

fn sample_custom_post() -> CustomSearchProvider {
    CustomSearchProvider {
        id: "custom:acme".into(),
        name: "Acme Search".into(),
        method: CustomSearchMethod::Post,
        url: "https://api.acme.test/v1/search".into(),
        auth_header: "x-custom-auth".into(),
        auth_prefix: "Token ".into(),
        body_template: r#"{"query": "{{query}}", "nested": {"q": "{{query}}", "limit": 5}}"#.into(),
        items_path: "/data/items".into(),
        title_path: "/headline".into(),
        link_path: "/href".into(),
        snippet_path: "/body".into(),
    }
}

fn sample_custom_searxng(url: &str) -> CustomSearchProvider {
    CustomSearchProvider {
        id: "custom:searxng".into(),
        name: "Self-hosted SearXNG".into(),
        method: CustomSearchMethod::Get,
        url: url.into(),
        auth_header: String::new(),
        auth_prefix: String::new(),
        body_template: String::new(),
        items_path: "/results".into(),
        title_path: "/title".into(),
        link_path: "/url".into(),
        snippet_path: "/content".into(),
    }
}

// ── catalog & eligibility ───────────────────────────────────────────────────────

#[test]
fn catalog_exposes_21_curated_rows_with_eight_mainstream_commercial_apis_without_duplicates() {
    let entries = catalog_entries();
    let ids: Vec<&str> = entries.iter().map(|entry| entry.id).collect();
    assert_eq!(ids.len(), 21, "{ids:?}");
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), ids.len(), "duplicate ids: {ids:?}");
    for id in [
        "bing",
        "brave",
        "yahoo",
        "mojeek",
        "baidu",
        "duckduckgo_lite",
        "wikipedia",
        "github",
        "stackoverflow",
        "crates_io",
        "npm",
        "pypi",
        "arxiv",
        "deepseek",
        "tavily",
        "brave_api",
        "exa",
        "serper",
        "bocha",
        "zhipu",
        "firecrawl",
    ] {
        assert!(ids.contains(&id), "missing {id}");
    }
    for removed in [
        "tinyfish",
        "anysearch",
        "parallel",
        "opencode",
        "google",
        "duckduckgo",
        "startpage",
        "qwant",
        "ecosia",
        "yandex",
        "sogou",
        "so360",
        "naver",
        "seznam",
        "crossref",
    ] {
        assert!(
            !ids.contains(&removed),
            "removed provider {removed} must not remain in catalog"
        );
        assert!(
            cursor_server::search::api_config(removed).is_none(),
            "removed provider {removed} must not have api_config"
        );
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
        "firecrawl",
    ] {
        assert!(
            !by_id(id).eligible(false) && by_id(id).eligible(true),
            "{id} requires a key"
        );
    }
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
        "firecrawl",
        "brave",
        "baidu",
        "duckduckgo_lite",
    ] {
        assert!(
            !by_id(id).default_enabled,
            "{id} must not be enabled by default"
        );
    }
    let default_enabled: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.default_enabled)
        .map(|entry| entry.id)
        .collect();
    assert_eq!(default_enabled.len(), 10, "{default_enabled:?}");
    assert!(by_id("bing").default_enabled);
    assert!(by_id("wikipedia").default_enabled);
    // Exactly 8 commercial API rows with mainstream providers in order.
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
        ]
    );
    assert_eq!(
        by_id("brave_api").api.as_ref().unwrap().header,
        "x-subscription-token"
    );
    assert_eq!(by_id("exa").api.as_ref().unwrap().header, "x-api-key");
    assert_eq!(by_id("serper").api.as_ref().unwrap().header, "x-api-key");
    assert_eq!(
        by_id("deepseek").api.as_ref().unwrap().header,
        "authorization"
    );
    assert_eq!(
        by_id("tavily").api.as_ref().unwrap().header,
        "authorization"
    );
    assert_eq!(by_id("bocha").api.as_ref().unwrap().header, "authorization");
    assert_eq!(by_id("zhipu").api.as_ref().unwrap().header, "authorization");
    assert_eq!(
        by_id("firecrawl").api.as_ref().unwrap().header,
        "authorization"
    );
    assert_eq!(by_id("firecrawl").api.as_ref().unwrap().prefix, "Bearer ");
}

#[tokio::test]
async fn first_boot_defaults_keep_durable_scrapers_and_no_keys() {
    let (_dir, store) = test_store().await;
    let settings = store.web_search_settings().await.unwrap();
    assert!(settings.keys.is_empty());
    assert!(settings.custom_providers.is_empty());
    let enabled = resolve_plan_ids(&settings).unwrap();
    assert!(
        enabled.iter().any(|id| id == "bing")
            && enabled.iter().any(|id| id == "wikipedia")
            && enabled.iter().any(|id| id == "stackoverflow")
    );
    for id in [
        "deepseek",
        "tavily",
        "brave_api",
        "exa",
        "serper",
        "bocha",
        "zhipu",
        "firecrawl",
        "brave",
        "baidu",
        "duckduckgo_lite",
    ] {
        assert!(
            !enabled.iter().any(|entry| entry == id),
            "{id} must not be enabled by default: {enabled:?}"
        );
    }
}

// ── settings persistence ────────────────────────────────────────────────────────

#[tokio::test]
async fn view_exposes_the_mainstream_providers_and_never_plaintext_keys() {
    let (_dir, store) = test_store().await;
    let view = store.web_search_settings_view().await.unwrap();
    let ids: Vec<&str> = view.providers.iter().map(|p| p.id.as_str()).collect();
    for id in [
        "deepseek",
        "tavily",
        "brave_api",
        "exa",
        "serper",
        "bocha",
        "zhipu",
        "firecrawl",
        "duckduckgo_lite",
        "bing",
    ] {
        assert!(ids.contains(&id), "missing {id} in {ids:?}");
    }
    for removed in [
        "tinyfish",
        "anysearch",
        "parallel",
        "opencode",
        "google",
        "duckduckgo",
        "startpage",
        "qwant",
        "ecosia",
        "yandex",
        "sogou",
        "so360",
        "naver",
        "seznam",
        "crossref",
    ] {
        assert!(
            !ids.contains(&removed),
            "removed provider still in view: {ids:?}"
        );
    }
    let by_id = |id: &str| view.providers.iter().find(|p| p.id == id).unwrap();
    assert!(by_id("tavily").requires_key && by_id("tavily").accepts_key);
    assert!(by_id("brave_api").requires_key && by_id("brave_api").accepts_key);
    assert!(by_id("firecrawl").requires_key);
    assert!(!by_id("bing").accepts_key);
    assert!(!by_id("tavily").custom);

    let mut with_key = input(SearchStrategy::Multiple, &["tavily"]);
    with_key
        .keys
        .insert("tavily".into(), "tv-secret-key".into());
    store.set_web_search_settings(with_key).await.unwrap();
    let json = serde_json::to_string(&store.web_search_settings_view().await.unwrap()).unwrap();
    assert!(
        !json.contains("tv-secret-key"),
        "plaintext key leaked: {json}"
    );
    let tavily = store
        .web_search_settings_view()
        .await
        .unwrap()
        .providers
        .into_iter()
        .find(|p| p.id == "tavily")
        .unwrap();
    assert!(tavily.key_configured && tavily.enabled);
}

#[tokio::test]
async fn saving_with_an_empty_key_keeps_the_stored_one_and_clear_keys_removes_it() {
    let (_dir, store) = test_store().await;
    let mut saved = input(SearchStrategy::Multiple, &["tavily"]);
    saved.keys.insert("tavily".into(), "tv-key".into());
    store.set_web_search_settings(saved).await.unwrap();

    let mut keep = input(SearchStrategy::Multiple, &["tavily"]);
    keep.keys.insert("tavily".into(), "   ".into());
    store.set_web_search_settings(keep).await.unwrap();
    assert_eq!(
        store.web_search_settings().await.unwrap().key("tavily"),
        Some("tv-key")
    );

    let mut clear = input(SearchStrategy::Multiple, &["tavily"]);
    clear.clear_keys.push("tavily".into());
    store.set_web_search_settings(clear).await.unwrap();
    assert!(store
        .web_search_settings()
        .await
        .unwrap()
        .key("tavily")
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

// ── custom search provider persistence & validation ─────────────────────────────

#[tokio::test]
async fn custom_search_provider_persistence_validation_and_redaction() {
    let (_dir, store) = test_store().await;

    // Valid custom provider with auth header + key and single_provider selection.
    let custom = sample_custom_post();
    let mut save = input(SearchStrategy::Single, &["bing", "custom:acme"]);
    save.single_provider = Some("custom:acme".into());
    save.keys
        .insert("custom:acme".into(), "acme-secret-123".into());
    save.custom_providers = Some(vec![custom.clone()]);
    let view = store.set_web_search_settings(save).await.unwrap();
    let view_json = serde_json::to_string(&view).unwrap();
    assert!(
        !view_json.contains("acme-secret-123"),
        "custom key leaked in view: {view_json}"
    );
    assert_eq!(view.custom_providers.len(), 1);
    assert_eq!(view.custom_providers[0].auth_prefix, "Token ");
    let acme_row = view
        .providers
        .iter()
        .find(|p| p.id == "custom:acme")
        .unwrap();
    assert!(
        acme_row.custom && acme_row.requires_key && acme_row.key_configured && acme_row.enabled
    );
    assert_eq!(acme_row.name, "Acme Search");
    assert_eq!(view.single_provider.as_deref(), Some("custom:acme"));

    let debug_settings = format!("{:?}", store.web_search_settings().await.unwrap());
    assert!(
        !debug_settings.contains("acme-secret-123"),
        "debug leaked key: {debug_settings}"
    );

    // Deleting a custom provider also drops its orphaned stored key.
    let mut remove = input(SearchStrategy::Multiple, &["bing"]);
    remove.custom_providers = Some(vec![]);
    store.set_web_search_settings(remove).await.unwrap();
    let stored = store.web_search_settings().await.unwrap();
    assert!(stored.custom_providers.is_empty());
    assert!(
        stored.key("custom:acme").is_none(),
        "orphaned custom key must be dropped"
    );

    // Validation rejections.
    let bad_cases: Vec<(&str, CustomSearchProvider, &str)> = vec![
        (
            "missing prefix",
            CustomSearchProvider {
                id: "acme".into(),
                ..sample_custom_post()
            },
            "custom:",
        ),
        (
            "bad suffix",
            CustomSearchProvider {
                id: "custom:Bad ID".into(),
                ..sample_custom_post()
            },
            "id suffix",
        ),
        (
            "blank name",
            CustomSearchProvider {
                name: "   ".into(),
                ..sample_custom_post()
            },
            "name",
        ),
        (
            "non-http scheme",
            CustomSearchProvider {
                url: "ftp://api.acme.test/v1".into(),
                ..sample_custom_post()
            },
            "http or https",
        ),
        (
            "GET missing {query}",
            CustomSearchProvider {
                method: CustomSearchMethod::Get,
                url: "https://api.acme.test/v1/search".into(),
                body_template: String::new(),
                ..sample_custom_post()
            },
            "{query}",
        ),
        (
            "reserved header host",
            CustomSearchProvider {
                auth_header: "host".into(),
                ..sample_custom_post()
            },
            "reserved",
        ),
        (
            "reserved header content-type",
            CustomSearchProvider {
                auth_header: "content-type".into(),
                ..sample_custom_post()
            },
            "reserved",
        ),
        (
            "invalid auth header",
            CustomSearchProvider {
                auth_header: "bad header".into(),
                ..sample_custom_post()
            },
            "auth header",
        ),
        (
            "auth prefix CRLF",
            CustomSearchProvider {
                auth_prefix: "Bearer\r\n".into(),
                ..sample_custom_post()
            },
            "auth prefix",
        ),
        (
            "auth prefix non-ascii/control",
            CustomSearchProvider {
                auth_prefix: "Bearer \u{0007}".into(),
                ..sample_custom_post()
            },
            "auth prefix",
        ),
        (
            "POST invalid json body",
            CustomSearchProvider {
                body_template: "{not-json".into(),
                ..sample_custom_post()
            },
            "valid JSON",
        ),
        (
            "POST non-object body",
            CustomSearchProvider {
                body_template: r#"["{{query}}"]"#.into(),
                ..sample_custom_post()
            },
            "JSON object",
        ),
        (
            "POST missing placeholder",
            CustomSearchProvider {
                body_template: r#"{"query": "plain"}"#.into(),
                ..sample_custom_post()
            },
            "{{query}}",
        ),
        (
            "POST oversized template",
            CustomSearchProvider {
                body_template: format!(
                    r#"{{"query": "{{{{query}}}}", "pad": "{}"}}"#,
                    "a".repeat(17 * 1024)
                ),
                ..sample_custom_post()
            },
            "16 KiB",
        ),
        (
            "items_path missing slash",
            CustomSearchProvider {
                items_path: "data.items".into(),
                ..sample_custom_post()
            },
            "items_path",
        ),
        (
            "link_path missing slash",
            CustomSearchProvider {
                link_path: "href".into(),
                ..sample_custom_post()
            },
            "link_path",
        ),
        (
            "title_path missing slash",
            CustomSearchProvider {
                title_path: "headline".into(),
                ..sample_custom_post()
            },
            "title_path",
        ),
        (
            "snippet_path missing slash",
            CustomSearchProvider {
                snippet_path: "body".into(),
                ..sample_custom_post()
            },
            "snippet_path",
        ),
    ];
    for (label, provider, expected) in bad_cases {
        let err = provider.validate().expect_err(label);
        assert!(
            err.to_string().contains(expected),
            "{label}: expected {expected:?} in {err}"
        );
        let mut req = input(SearchStrategy::Multiple, &[]);
        req.custom_providers = Some(vec![provider]);
        assert!(store.set_web_search_settings(req).await.is_err(), "{label}");
    }

    // Duplicate custom provider id.
    let mut dup = input(SearchStrategy::Multiple, &[]);
    dup.custom_providers = Some(vec![sample_custom_post(), sample_custom_post()]);
    let err = store.set_web_search_settings(dup).await.unwrap_err();
    assert!(err.to_string().contains("duplicate"), "{err}");

    // More than 32 custom providers.
    let mut too_many = input(SearchStrategy::Multiple, &[]);
    too_many.custom_providers = Some(
        (0..33)
            .map(|index| CustomSearchProvider {
                id: format!("custom:p{index}"),
                name: format!("Provider {index}"),
                ..sample_custom_post()
            })
            .collect(),
    );
    let err = store.set_web_search_settings(too_many).await.unwrap_err();
    assert!(err.to_string().contains("32"), "{err}");
}

// ── disable all / eligibility / strategies (pure plan resolution) ───────────────

#[tokio::test]
async fn disabled_settings_resolve_to_a_typed_disabled_error_not_an_engine_list() {
    let (_dir, store) = test_store().await;
    store
        .set_web_search_settings(input(SearchStrategy::Multiple, &[]))
        .await
        .unwrap();
    let search = WebSearch::managed(store.clone());
    let error = search
        .search("anything")
        .await
        .expect_err("disabled must be an error");
    assert!(error.is_disabled(), "{error}");
    assert!(error.to_string().contains("Settings"), "{error}");

    let settings = store.web_search_settings().await.unwrap();
    let error = resolve_plan_ids(&settings).unwrap_err();
    assert!(error.is_disabled(), "{error}");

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
        .set_web_search_settings(input(SearchStrategy::Multiple, &["tavily", "firecrawl"]))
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
        error.to_string().contains("tavily") && error.to_string().contains("firecrawl"),
        "{error}"
    );
}

#[tokio::test]
async fn single_mode_uses_the_preferred_eligible_engine_or_falls_back_to_the_first() {
    let (_dir, store) = test_store().await;
    let mut settings = store.web_search_settings().await.unwrap();
    settings.strategy = SearchStrategy::Single;
    settings.enabled = vec!["bing".into(), "wikipedia".into(), "tavily".into()];
    settings.single_provider = Some("tavily".into());
    settings.keys.clear();
    // tavily is preferred but ineligible without a key -> first eligible enabled engine
    // in catalog order (bing precedes wikipedia).
    assert_eq!(strs(&resolve_plan_ids(&settings).unwrap()), vec!["bing"]);

    settings.keys.insert("tavily".into(), "tv".into());
    assert_eq!(strs(&resolve_plan_ids(&settings).unwrap()), vec!["tavily"]);

    // Preferred engine that is enabled but ineligible (firecrawl: no key, not enabled)
    // falls back to the first eligible enabled engine in catalog order (bing).
    settings.single_provider = Some("firecrawl".into());
    assert_eq!(strs(&resolve_plan_ids(&settings).unwrap()), vec!["bing"]);
    // Preferred engine that IS enabled and keyed is used.
    settings.single_provider = Some("tavily".into());
    assert_eq!(strs(&resolve_plan_ids(&settings).unwrap()), vec!["tavily"]);

    // No preferred engine -> first eligible enabled in catalog order; keys cleared -> bing.
    settings.single_provider = None;
    settings.keys.clear();
    assert_eq!(strs(&resolve_plan_ids(&settings).unwrap()), vec!["bing"]);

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
        "tavily".into(),
        "bing".into(),
        "firecrawl".into(),
        "not-real".into(),
    ];
    settings.keys.clear();
    assert_eq!(
        strs(&resolve_plan_ids(&settings).unwrap()),
        vec!["bing", "wikipedia"]
    );
    settings.keys.insert("tavily".into(), "k".into());
    assert_eq!(
        strs(&resolve_plan_ids(&settings).unwrap()),
        vec!["bing", "wikipedia", "tavily"]
    );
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
    let base = resolve_plan(&settings).unwrap().fingerprint.clone();

    let mut more = settings.clone();
    more.enabled.push("stackoverflow".into());
    assert_ne!(base, resolve_plan(&more).unwrap().fingerprint);

    let mut single = settings.clone();
    single.strategy = SearchStrategy::Single;
    single.single_provider = Some("wikipedia".into());
    assert_ne!(base, resolve_plan(&single).unwrap().fingerprint);

    let mut keyed = settings.clone();
    keyed.enabled = vec!["tavily".into(), "bing".into()];
    let without_key = resolve_plan(&keyed).unwrap().fingerprint;
    keyed.keys.insert("tavily".into(), "k".into());
    let with_key = resolve_plan(&keyed).unwrap().fingerprint;
    assert_ne!(
        without_key, with_key,
        "gaining a key changes the effective engine set"
    );
}

// ── built-in API provider request/response shapes against loopback stubs ────────

#[tokio::test]
async fn zhipu_clamps_overlong_queries_to_upstream_limit() {
    let (stub, origin) = Stub::start(serde_json::json!({
        "id": "req-1",
        "search_result": []
    }))
    .await;
    let client = reqwest::Client::new();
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
async fn firecrawl_shapes_and_missing_key_guard() {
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

    // Required key absent -> no request at all, an error naming the requirement.
    stub.reset_count();
    let error = build_api_engine("firecrawl", &origin, None)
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
    let error = build_api_engine("tavily", &format!("http://{address}"), Some("tv_x"))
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
async fn malformed_or_missing_array_responses_are_errors_not_panics() {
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

    // 200 with an empty result array is legal (no error, zero hits).
    let (_stub, origin) = Stub::start(serde_json::json!({"results": []})).await;
    let hits = build_api_engine("tavily", &origin, Some("k"))
        .unwrap()
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap();
    assert!(hits.is_empty());

    // 200 missing the expected result array reports top-level keys without leaking values.
    let (_stub, origin) = Stub::start(serde_json::json!({
        "secret_value": "do-not-echo-this",
        "payload": [{"title": "wrong path"}]
    }))
    .await;
    let error = build_api_engine("tavily", &origin, Some("k"))
        .unwrap()
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap_err();
    assert!(error.contains("missing result array: /results"), "{error}");
    assert!(
        error.contains("top-level keys: payload, secret_value"),
        "{error}"
    );
    assert!(!error.contains("do-not-echo-this"), "{error}");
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

// ── custom user-defined search API tests ────────────────────────────────────────

#[tokio::test]
async fn custom_post_provider_ast_template_escaping_and_top_level_keys_diagnostic() {
    let (stub, origin) = Stub::start(serde_json::json!({
        "data": {
            "items": [
                {"headline": "Custom Hit", "href": "https://example.com/c1", "body": "custom snippet"}
            ]
        }
    }))
    .await;
    let mut provider = sample_custom_post();
    provider.url = format!("{origin}/v1/search");
    let engine = build_custom_api_engine(&provider, None, Some("secret-key")).unwrap();

    let tricky_query = r#"foo "quoted" \backslash\n{"injected": true}"#;
    let hits = engine
        .search(&reqwest::Client::new(), tricky_query)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Custom Hit");
    assert_eq!(hits[0].url, "https://example.com/c1");
    assert_eq!(hits[0].chunk, "custom snippet");
    assert_eq!(hits[0].engines, vec!["custom:acme"]);

    let seen = stub.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/search");
    assert_eq!(
        seen[0].x_custom_auth, "Token secret-key",
        "auth_prefix trailing space must be preserved"
    );
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body["query"], tricky_query);
    assert_eq!(body["nested"]["q"], tricky_query);
    assert_eq!(body["nested"]["limit"], 5);

    // 200 missing result array shows top-level keys but never values.
    *stub.respond.lock().unwrap() = serde_json::json!({
        "other_list": [{"headline": "Wrong"}],
        "secret_token": "never-echo-this-value"
    })
    .to_string()
    .into_bytes();
    let err = engine
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap_err();
    assert!(err.contains("missing result array: /data/items"), "{err}");
    assert!(
        err.contains("top-level keys: other_list, secret_token"),
        "{err}"
    );
    assert!(!err.contains("never-echo-this-value"), "{err}");

    // Empty JSON object diagnostic.
    *stub.respond.lock().unwrap() = b"{}".to_vec();
    let err = engine
        .search(&reqwest::Client::new(), "q")
        .await
        .unwrap_err();
    assert!(err.contains("<empty object>"), "{err}");
}

#[tokio::test]
async fn custom_get_searxng_keyless_and_optional_paths() {
    let (stub, origin) = Stub::start(serde_json::json!({
        "results": [
            {"title": "SearXNG Hit", "url": "https://example.com/sx", "content": "searxng snippet"},
            {"url": "https://example.com/no-title", "content": "fallback title snippet"}
        ]
    }))
    .await;
    let mut provider = sample_custom_searxng(&format!("{origin}/search?q={{query}}&format=json"));
    let engine = build_custom_api_engine(&provider, None, None).unwrap();
    let hits = engine
        .search(&reqwest::Client::new(), "rust lang")
        .await
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].title, "SearXNG Hit");
    assert_eq!(hits[0].url, "https://example.com/sx");
    assert_eq!(hits[0].chunk, "searxng snippet");
    assert_eq!(hits[1].title, "example.com");
    assert_eq!(hits[1].chunk, "fallback title snippet");
    let seen = stub.take();
    assert_eq!(seen[0].path, "/search?q=rust+lang&format=json");
    assert_eq!(seen[0].authorization, "");
    assert!(seen[0].body.is_empty(), "GET custom provider sends no body");

    // Optional empty title_path / snippet_path must not point at the root object.
    provider.title_path.clear();
    provider.snippet_path.clear();
    let (_stub2, origin2) = Stub::start(serde_json::json!({
        "results": [{"url": "https://example.com/only-url"}]
    }))
    .await;
    provider.url = format!("{origin2}/search?q={{query}}&format=json");
    let engine = build_custom_api_engine(&provider, None, None).unwrap();
    let hits = engine.search(&reqwest::Client::new(), "q").await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "example.com");
    assert_eq!(hits[0].chunk, "");
}

#[tokio::test]
async fn custom_provider_plan_integration_and_preview_test_provider() {
    let (_dir, store) = test_store().await;

    // Keyed custom provider enabled without key -> error names the missing custom id.
    let mut keyed = sample_custom_post();
    keyed.id = "custom:acme".into();
    store
        .set_web_search_settings(WebSearchSettingsInput {
            strategy: SearchStrategy::Multiple,
            enabled: vec!["custom:acme".into()],
            single_provider: None,
            keys: Default::default(),
            clear_keys: vec![],
            custom_providers: Some(vec![keyed.clone()]),
        })
        .await
        .unwrap();
    let error = resolve_plan_ids(&store.web_search_settings().await.unwrap()).unwrap_err();
    assert!(error.to_string().contains("needs an API key"), "{error}");
    assert!(error.to_string().contains("custom:acme"), "{error}");

    // With key -> resolves and sits after catalog built-ins in multiple mode.
    let mut settings = store.web_search_settings().await.unwrap();
    settings.strategy = SearchStrategy::Multiple;
    settings.enabled = vec!["custom:acme".into(), "bing".into()];
    settings.single_provider = None;
    settings.keys.clear();
    settings.custom_providers = vec![keyed.clone()];
    settings.keys.insert("custom:acme".into(), "k".into());
    assert_eq!(
        strs(&resolve_plan_ids(&settings).unwrap()),
        vec!["bing", "custom:acme"]
    );

    // Single mode respects preferred custom provider.
    settings.strategy = SearchStrategy::Single;
    settings.single_provider = Some("custom:acme".into());
    assert_eq!(
        strs(&resolve_plan_ids(&settings).unwrap()),
        vec!["custom:acme"]
    );

    // Fingerprint changes when non-credential custom provider config changes.
    let fp_before = resolve_plan(&settings).unwrap().fingerprint;
    let mut modified = settings.clone();
    modified.custom_providers[0].body_template = r#"{"query": "{{query}}", "count": 20}"#.into();
    let fp_after = resolve_plan(&modified).unwrap().fingerprint;
    assert_ne!(fp_before, fp_after);

    // Unsaved preview test with draft custom provider against loopback stub.
    let (stub, origin) = Stub::start(serde_json::json!({
        "data": {
            "items": [{"headline": "Preview Result", "href": "https://example.com/p", "body": "s"}]
        }
    }))
    .await;
    let mut draft = sample_custom_post();
    draft.url = format!("{origin}/v1/search");
    let (hits, first_title, _elapsed) =
        test_provider(&store, "custom:acme", Some("preview-key"), Some(&draft))
            .await
            .unwrap();
    assert_eq!(hits, 1);
    assert_eq!(first_title.as_deref(), Some("Preview Result"));
    let seen = stub.take();
    assert_eq!(seen[0].x_custom_auth, "Token preview-key");

    // Saved keyless SearXNG custom provider can be tested directly without a key.
    let (stub_searx, origin_searx) = Stub::start(serde_json::json!({
        "results": [{"title": "SearX Saved", "url": "https://example.com/ss", "content": "s"}]
    }))
    .await;
    let searx = sample_custom_searxng(&format!("{origin_searx}/search?q={{query}}&format=json"));
    store
        .set_web_search_settings(WebSearchSettingsInput {
            strategy: SearchStrategy::Multiple,
            enabled: vec!["custom:searxng".into()],
            single_provider: None,
            keys: Default::default(),
            clear_keys: vec![],
            custom_providers: Some(vec![searx]),
        })
        .await
        .unwrap();
    let (hits, first_title, _elapsed) = test_provider(&store, "custom:searxng", None, None)
        .await
        .unwrap();
    assert_eq!(hits, 1);
    assert_eq!(first_title.as_deref(), Some("SearX Saved"));
    assert_eq!(stub_searx.take()[0].path, "/search?q=Wikipedia&format=json");

    // Saved keyed custom provider reuses stored key during preview test when key is omitted.
    let (stub_saved, origin_saved) = Stub::start(serde_json::json!({
        "data": {
            "items": [{"headline": "Saved Key Turn", "href": "https://example.com/k", "body": "b"}]
        }
    }))
    .await;
    let mut saved_draft = sample_custom_post();
    saved_draft.url = format!("{origin_saved}/v1/search");
    store
        .set_web_search_settings(WebSearchSettingsInput {
            strategy: SearchStrategy::Multiple,
            enabled: vec!["custom:acme".into()],
            single_provider: None,
            keys: [("custom:acme".into(), "stored-secret".into())]
                .into_iter()
                .collect(),
            clear_keys: vec![],
            custom_providers: Some(vec![saved_draft.clone()]),
        })
        .await
        .unwrap();
    let (hits, first_title, _elapsed) =
        test_provider(&store, "custom:acme", None, Some(&saved_draft))
            .await
            .unwrap();
    assert_eq!(hits, 1);
    assert_eq!(first_title.as_deref(), Some("Saved Key Turn"));
    let seen = stub_saved.take();
    assert_eq!(seen[0].x_custom_auth, "Token stored-secret");

    // Same-origin path change may reuse the stored key for preview testing.
    *stub_saved.respond.lock().unwrap() = serde_json::json!({
        "data": {
            "items": [{"headline": "Same Origin V2", "href": "https://example.com/v2", "body": "b"}]
        }
    })
    .to_string()
    .into_bytes();
    let mut same_origin_draft = saved_draft.clone();
    same_origin_draft.url = format!("{origin_saved}/v2/search");
    let (hits, first_title, _elapsed) =
        test_provider(&store, "custom:acme", None, Some(&same_origin_draft))
            .await
            .unwrap();
    assert_eq!(hits, 1);
    assert_eq!(first_title.as_deref(), Some("Same Origin V2"));
    let seen = stub_saved.take();
    assert_eq!(seen[0].path, "/v2/search");
    assert_eq!(seen[0].x_custom_auth, "Token stored-secret");

    // Changing origin must NOT reuse the stored key or send any request to the new origin.
    let (stub_evil, origin_evil) = Stub::start(serde_json::json!({
        "data": {
            "items": [{"headline": "Should Not Receive Key", "href": "https://example.com/evil", "body": "b"}]
        }
    }))
    .await;
    let mut changed_origin_draft = saved_draft.clone();
    changed_origin_draft.url = format!("{origin_evil}/v1/search");
    let error = test_provider(&store, "custom:acme", None, Some(&changed_origin_draft))
        .await
        .unwrap_err();
    assert!(error.contains("requires an API key"), "{error}");
    assert_eq!(
        stub_evil.count(),
        0,
        "stored key must never be sent to a different URL origin"
    );

    // Changing auth_header must NOT reuse the stored key either.
    stub_saved.reset_count();
    let mut changed_header_draft = saved_draft.clone();
    changed_header_draft.auth_header = "x-api-key".into();
    let error = test_provider(&store, "custom:acme", None, Some(&changed_header_draft))
        .await
        .unwrap_err();
    assert!(error.contains("requires an API key"), "{error}");
    assert_eq!(
        stub_saved.count(),
        0,
        "stored key must never be sent under a different auth header"
    );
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
        ("firecrawl", "https://api.firecrawl.dev/v2/search"),
    ];
    for (id, url) in cases {
        let config = cursor_server::search::api_config(id).expect(id);
        assert_eq!(config.url, url, "{id}");
    }
    // Store-less built-in engines contain only HTML/JSON scrapers; commercial API rows
    // stay opt-in via saved settings.
    let engines = cursor_server::search::engines();
    let ids: Vec<&str> = engines.iter().map(|engine| engine.id()).collect();
    for id in [
        "deepseek",
        "tavily",
        "brave_api",
        "exa",
        "serper",
        "bocha",
        "zhipu",
        "firecrawl",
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
    assert_eq!(engine.id(), "firecrawl");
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
            custom_providers: None,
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
