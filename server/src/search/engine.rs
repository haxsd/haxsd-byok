//! Coordinates search and fetch operations.
use std::{borrow::Cow, time::Duration};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use url::Url;

use crate::store::{CustomSearchMethod, CustomSearchProvider};

#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub chunk: String,
    pub engines: Vec<String>,
    pub(crate) score: f64,
}

impl SearchHit {
    pub fn new(
        title: impl Into<String>,
        url: impl Into<String>,
        chunk: impl Into<String>,
        engines: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            title: title.into(),
            url: url.into(),
            chunk: chunk.into(),
            engines: engines.into_iter().map(Into::into).collect(),
            score: 0.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct HtmlEngine {
    pub(crate) id: &'static str,
    url: String,
    result: String,
    title: String,
    link: String,
    snippet: String,
}

#[derive(Clone, Debug)]
pub struct JsonEngine {
    id: &'static str,
    url: String,
    items: &'static str,
    title: &'static str,
    link: &'static str,
    snippet: &'static str,
    link_template: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub enum SearchEngine {
    Html(HtmlEngine),
    Json(JsonEngine),
    /// A hosted search API (POST/GET JSON with optional or required credentials).
    Api(ApiEngine),
}

fn clamp_query(query: &str, max_chars: usize) -> &str {
    let trimmed = query.trim();
    let end = trimmed
        .char_indices()
        .nth(max_chars)
        .map_or(trimmed.len(), |(idx, _)| idx);
    trimmed[..end].trim_end()
}

/// How an API provider authenticates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthKind {
    /// The request is refused without a key (the provider has no anonymous tier).
    Required,
    /// Anonymous requests are allowed on a tighter quota; send the saved key when present.
    Optional,
    /// No credential is involved at all (HTML / JSON scrapers).
    None,
}

/// Request body an API provider expects. `None` means no body (GET search).
#[derive(Clone, Debug, PartialEq)]
pub enum ApiBody {
    None,
    /// Firecrawl `/v2/search`: `{"query": q, "limit": 10}`.
    Firecrawl,
    /// DeepSeek Search `/v1/tools/search`: `{"query": q, "count": 10}`.
    DeepSeek,
    /// Tavily `/search`: `{"query": q, "max_results": 10, "search_depth": "basic"}`.
    Tavily,
    /// Exa `/search`: `{"query": q, "type": "auto", "numResults": 10, "contents": {"highlights": true}}`.
    Exa,
    /// Serper `/search`: `{"q": q, "num": 10}`.
    Serper,
    /// Bocha `/v1/web-search`: `{"query": q, "summary": true, "count": 10}`.
    Bocha,
    /// Zhipu BigModel `/api/paas/v4/web_search`: `{"search_query": q, "search_engine": "search_std", "count": 10}`.
    Zhipu,
    /// User-defined JSON object template parsed as JSON AST; `{{query}}` is substituted inside string leaves.
    JsonTemplate(Value),
}

/// A hosted search API. `header`/`prefix` describe where the credential goes;
/// `items`/`title`/`link`/`snippet` are JSON pointers into one result item.
#[derive(Clone)]
pub struct ApiEngine {
    pub(crate) id: Cow<'static, str>,
    url: String,
    auth: AuthKind,
    header: Cow<'static, str>,
    prefix: Cow<'static, str>,
    body: ApiBody,
    /// Stored credential attached at build time; never serialized or logged.
    credential: Option<String>,
    items: Cow<'static, str>,
    title: Cow<'static, str>,
    link: Cow<'static, str>,
    snippet: Cow<'static, str>,
    snippet_fallback: Option<Cow<'static, str>>,
}

impl std::fmt::Debug for ApiEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiEngine")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("auth", &self.auth)
            .field("header", &self.header)
            .field("prefix", &self.prefix)
            .field("body", &self.body)
            .field(
                "credential",
                &self.credential.as_ref().map(|_| "[REDACTED]"),
            )
            .field("items", &self.items)
            .field("title", &self.title)
            .field("link", &self.link)
            .field("snippet", &self.snippet)
            .field("snippet_fallback", &self.snippet_fallback)
            .finish()
    }
}

/// Static request shape of a hosted search API row. Data, not behaviour, so the catalog
/// can hand it to the settings panel and tests can rebuild a row against a local stub
/// without reaching the real provider.
#[derive(Clone, Debug)]
pub struct ApiConfig {
    pub id: &'static str,
    pub url: &'static str,
    pub auth: AuthKind,
    /// Header that carries the credential; empty when `auth` is `None`.
    pub header: &'static str,
    /// Prefix before the credential, e.g. `Bearer ` or empty.
    pub prefix: &'static str,
    pub body: ApiBody,
    pub items: &'static str,
    pub title: &'static str,
    pub link: &'static str,
    pub snippet: &'static str,
    pub snippet_fallback: Option<&'static str>,
}

impl ApiEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: &'static str,
        url: impl Into<String>,
        auth: AuthKind,
        header: &'static str,
        prefix: &'static str,
        body: ApiBody,
        items: &'static str,
        title: &'static str,
        link: &'static str,
        snippet: &'static str,
    ) -> Self {
        Self {
            id: Cow::Borrowed(id),
            url: url.into(),
            auth,
            header: Cow::Borrowed(header),
            prefix: Cow::Borrowed(prefix),
            body,
            credential: None,
            items: Cow::Borrowed(items),
            title: Cow::Borrowed(title),
            link: Cow::Borrowed(link),
            snippet: Cow::Borrowed(snippet),
            snippet_fallback: None,
        }
    }

    /// Build from catalog data; `endpoint` overrides the URL's origin+path (tests point
    /// a row at a loopback stub; production passes `None`). When `endpoint` has no query
    /// string and the catalog URL carries a query template, preserve that template.
    pub fn from_config(config: &ApiConfig, endpoint: Option<&str>, key: Option<&str>) -> Self {
        let url = resolve_endpoint(config.url, endpoint);
        let mut engine = Self::new(
            config.id,
            url,
            config.auth,
            config.header,
            config.prefix,
            config.body.clone(),
            config.items,
            config.title,
            config.link,
            config.snippet,
        );
        engine.snippet_fallback = config.snippet_fallback.map(Cow::Borrowed);
        engine.set_key(key.map(str::to_owned));
        engine
    }

    /// Build from a user-defined `CustomSearchProvider`. Validates configuration before use.
    pub fn from_custom(
        provider: &CustomSearchProvider,
        endpoint: Option<&str>,
        key: Option<&str>,
    ) -> Result<Self, String> {
        let config = provider.clone().normalized();
        config.validate().map_err(|error| error.to_string())?;
        let url = resolve_endpoint(&config.url, endpoint);
        let body = match config.method {
            CustomSearchMethod::Get => ApiBody::None,
            CustomSearchMethod::Post => {
                let parsed = serde_json::from_str::<Value>(&config.body_template)
                    .map_err(|error| format!("invalid body_template: {error}"))?;
                ApiBody::JsonTemplate(parsed)
            }
        };
        let auth = config.auth_kind();
        let mut engine = Self {
            id: Cow::Owned(config.id.clone()),
            url,
            auth,
            header: Cow::Owned(config.auth_header.clone()),
            prefix: Cow::Owned(config.auth_prefix.clone()),
            body,
            credential: None,
            items: Cow::Owned(config.items_path.clone()),
            title: Cow::Owned(config.title_path.clone()),
            link: Cow::Owned(config.link_path.clone()),
            snippet: Cow::Owned(config.snippet_path.clone()),
            snippet_fallback: None,
        };
        engine.set_key(key.map(str::to_owned));
        Ok(engine)
    }

    /// The configured URL template. Used by tests asserting a row points where its docs say.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn set_key(&mut self, key: Option<String>) {
        self.credential = key
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());
    }

    fn request_body(&self, query: &str) -> Value {
        match &self.body {
            ApiBody::None => Value::Null,
            ApiBody::Firecrawl => serde_json::json!({ "query": query, "limit": 10 }),
            ApiBody::DeepSeek => serde_json::json!({ "query": query, "count": 10 }),
            ApiBody::Tavily => serde_json::json!({
                "query": query,
                "max_results": 10,
                "search_depth": "basic"
            }),
            ApiBody::Exa => serde_json::json!({
                "query": query,
                "type": "auto",
                "numResults": 10,
                "contents": { "highlights": true }
            }),
            ApiBody::Serper => serde_json::json!({ "q": query, "num": 10 }),
            ApiBody::Bocha => serde_json::json!({
                "query": query,
                "summary": true,
                "count": 10
            }),
            ApiBody::Zhipu => serde_json::json!({
                "search_query": clamp_query(query, 70),
                "search_engine": "search_std",
                "count": 10
            }),
            ApiBody::JsonTemplate(template) => render_json_template(template, query),
        }
    }

    /// Run one search against this provider. Missing required credential fails before
    /// any request.
    pub async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
    ) -> Result<Vec<SearchHit>, String> {
        let key = self.credential.as_deref();
        if self.auth == AuthKind::Required && key.is_none() {
            return Err(format!("{} requires an API key", self.id));
        }
        // 和 HTML/JSON 引擎一样，实际出网的请求才占用一个名额。
        let _permit = super::outbound::permit().await;
        let mut request = match self.body {
            ApiBody::None => client
                .get(search_url(&self.url, query))
                .header(reqwest::header::ACCEPT, "application/json"),
            _ => client
                .post(&self.url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, "application/json")
                .json(&self.request_body(query)),
        };
        request = request.header(reqwest::header::USER_AGENT, user_agent());
        if let Some(key) = key {
            if self.auth != AuthKind::None && !self.header.is_empty() {
                request = request.header(self.header.as_ref(), format!("{}{}", self.prefix, key));
            }
        }
        let response = request
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(|error| format!("request failed: {error}"))?;
        let status = response.status();
        if !status.is_success() {
            // 不回显服务商错误正文：它可能带账号或限额细节，只保留状态与一句可行动的原因。
            return Err(format!(
                "HTTP {} ({})",
                status.as_u16(),
                status_hint(status.as_u16())
            ));
        }
        let body = super::fetch::limited_body(response)
            .await
            .map_err(|error| format!("response failed: {error}"))?;
        let value = serde_json::from_slice::<Value>(&body)
            .map_err(|error| format!("response failed: {error}"))?;
        self.check_envelope(&value)?;
        let Some(items) = value.pointer(self.items.as_ref()).and_then(Value::as_array) else {
            if self.is_valid_empty_envelope(&value) {
                return Ok(Vec::new());
            }
            return Err(missing_items_error(self.items.as_ref(), &value));
        };
        Ok(items
            .iter()
            .filter_map(|item| self.parse_item(item))
            .take(10)
            .collect())
    }

    /// Provider-level success markers that are not implied by HTTP 200.
    fn check_envelope(&self, value: &Value) -> Result<(), String> {
        match self.id.as_ref() {
            "bocha"
                if value
                    .get("code")
                    .and_then(Value::as_i64)
                    .is_some_and(|code| code != 200) =>
            {
                return Err(format!(
                    "provider returned code {}",
                    value.get("code").and_then(Value::as_i64).unwrap_or(0)
                ));
            }
            "firecrawl" if value.get("success").and_then(Value::as_bool) == Some(false) => {
                return Err("provider reported success=false".into());
            }
            _ => {}
        }
        if value.get("error").is_some_and(|error| match error {
            Value::Null => false,
            Value::Bool(flag) => *flag,
            Value::String(text) => !text.trim().is_empty(),
            _ => true,
        }) {
            return Err("provider returned an error response".into());
        }
        Ok(())
    }

    /// Some providers omit the nested result array on a legitimate zero-hit response
    /// (e.g. Brave without `web`, Serper without `organic`, Bocha with `webPages: null`).
    fn is_valid_empty_envelope(&self, value: &Value) -> bool {
        match self.id.as_ref() {
            "brave_api" => value.get("type").and_then(Value::as_str) == Some("search"),
            "serper" => value.get("searchParameters").is_some(),
            "bocha" => value.get("code").and_then(Value::as_i64) == Some(200),
            "firecrawl" => value.get("success").and_then(Value::as_bool) == Some(true),
            "zhipu" => value.get("id").is_some(),
            _ => false,
        }
    }

    fn parse_item(&self, item: &Value) -> Option<SearchHit> {
        let url = canonical_url(&json_value_text(item.pointer(self.link.as_ref())?))?;
        let title = (!self.title.is_empty())
            .then(|| item.pointer(self.title.as_ref()))
            .flatten()
            .map(json_value_text)
            .map(|value| plain_text(&value))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| host_label(&url));
        // Passage-like fields (Exa highlights, DeepSeek summaries) are markdown/plain
        // text, not HTML fragments: collapse whitespace but keep literal characters.
        let chunk = (!self.snippet.is_empty())
            .then(|| item.pointer(self.snippet.as_ref()))
            .flatten()
            .map(json_value_text)
            .map(|value| collapse_whitespace(&value))
            .filter(|chunk| !chunk.is_empty())
            .or_else(|| {
                self.snippet_fallback
                    .as_deref()
                    .filter(|pointer| !pointer.is_empty())
                    .and_then(|pointer| item.pointer(pointer))
                    .map(json_value_text)
                    .map(|value| collapse_whitespace(&value))
                    .filter(|chunk| !chunk.is_empty())
            })
            .unwrap_or_default();
        Some(SearchHit::new(title, url, chunk, [self.id.as_ref()]))
    }
}

impl HtmlEngine {
    pub fn new(
        id: &'static str,
        url: String,
        result: impl Into<String>,
        title: impl Into<String>,
        link: impl Into<String>,
        snippet: impl Into<String>,
    ) -> Self {
        Self {
            id,
            url,
            result: result.into(),
            title: title.into(),
            link: link.into(),
            snippet: snippet.into(),
        }
    }

    pub(crate) async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
    ) -> Result<Vec<SearchHit>, String> {
        let url = search_url(&self.url, query);
        let _permit = super::outbound::permit().await;
        let response = client
            .get(&url)
            .header(reqwest::header::USER_AGENT, user_agent())
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1",
            )
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(|error| format!("request failed: {error}"))?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        let response_url = response.url().clone();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        // 与网页抓取共用 5 MiB 上限与同一套字符集解码(含 meta 嗅探与有损解码)。
        let body = super::fetch::limited_body(response)
            .await
            .map_err(|error| format!("response failed: {error}"))?;
        let body = super::fetch::decode(&body, &content_type)
            .map_err(|error| format!("response decoding failed: {error}"))?;
        self.parse(&body, &response_url)
    }

    fn parse(&self, body: &str, response_url: &Url) -> Result<Vec<SearchHit>, String> {
        let result = selector(&self.result)?;
        let title = selector(&self.title)?;
        let link = selector(&self.link)?;
        let snippet = selector(&self.snippet)?;
        let document = Html::parse_document(body);
        Ok(document
            .select(&result)
            .filter_map(|item| self.parse_item(item, &title, &link, &snippet, response_url))
            .take(10)
            .collect())
    }

    fn parse_item(
        &self,
        item: ElementRef<'_>,
        title: &Selector,
        link: &Selector,
        snippet: &Selector,
        response_url: &Url,
    ) -> Option<SearchHit> {
        let title = text(item.select(title).next()?);
        let href = item
            .select(link)
            .next()
            .and_then(|element| element.value().attr("href"))
            .or_else(|| item.value().attr("href"))?;
        let url = result_url(response_url, href)?;
        let chunk = item.select(snippet).next().map(text).unwrap_or_default();
        (!title.is_empty()).then_some(SearchHit::new(title, url, chunk, vec![self.id]))
    }
}

impl JsonEngine {
    pub fn new(
        id: &'static str,
        url: String,
        items: &'static str,
        title: &'static str,
        link: &'static str,
        snippet: &'static str,
        link_template: Option<&'static str>,
    ) -> Self {
        Self {
            id,
            url,
            items,
            title,
            link,
            snippet,
            link_template,
        }
    }

    async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
    ) -> Result<Vec<SearchHit>, String> {
        let _permit = super::outbound::permit().await;
        let response = client
            .get(search_url(&self.url, query))
            .header(reqwest::header::USER_AGENT, user_agent())
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(|error| format!("request failed: {error}"))?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        let body = super::fetch::limited_body(response)
            .await
            .map_err(|error| format!("response failed: {error}"))?;
        let body = serde_json::from_slice::<Value>(&body)
            .map_err(|error| format!("response failed: {error}"))?;
        let items = body
            .pointer(self.items)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("missing result array: {}", self.items))?;
        Ok(items
            .iter()
            .filter_map(|item| self.parse_item(item))
            .take(10)
            .collect())
    }

    fn parse_item(&self, item: &Value) -> Option<SearchHit> {
        let title = plain_text(&json_text(item.pointer(self.title)?));
        let link = json_text(item.pointer(self.link)?);
        let link = match self.link_template {
            Some(template) => template.replace(
                "{value}",
                &url::form_urlencoded::byte_serialize(link.as_bytes()).collect::<String>(),
            ),
            None => link,
        };
        let url = canonical_url(&link)?;
        let chunk = item
            .pointer(self.snippet)
            .map(json_text)
            .map(|value| plain_text(&value))
            .unwrap_or_default();
        (!title.is_empty()).then_some(SearchHit::new(title, url, chunk, vec![self.id]))
    }
}

impl SearchEngine {
    pub fn id(&self) -> &str {
        match self {
            Self::Html(engine) => engine.id,
            Self::Json(engine) => engine.id,
            Self::Api(engine) => engine.id.as_ref(),
        }
    }

    /// Run one search. API credentials are attached to the engine when it is built
    /// from settings (see `set_key`); scrapers ignore them.
    pub async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
    ) -> Result<Vec<SearchHit>, String> {
        match self {
            Self::Html(engine) => engine.search(client, query).await,
            Self::Json(engine) => engine.search(client, query).await,
            Self::Api(engine) => engine.search(client, query).await,
        }
    }
}

impl From<HtmlEngine> for SearchEngine {
    fn from(value: HtmlEngine) -> Self {
        Self::Html(value)
    }
}

impl From<JsonEngine> for SearchEngine {
    fn from(value: JsonEngine) -> Self {
        Self::Json(value)
    }
}

impl From<ApiEngine> for SearchEngine {
    fn from(value: ApiEngine) -> Self {
        Self::Api(value)
    }
}

/// Collapse every run of whitespace to one space and trim. Used for plain-text
/// passages (markdown); unlike `plain_text` it does not parse tags or decode entities.
fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A short, non-echoing reason for a failed HTTP status.
fn status_hint(status: u16) -> &'static str {
    match status {
        400 => "invalid request",
        401 => "invalid API key",
        402 => "quota or balance exhausted",
        403 => "access denied or the key lacks permission",
        404 => "provider or endpoint unavailable",
        415 => "unsupported content type",
        422 => "request rejected by provider",
        429 => "rate limit exceeded",
        451 => "unavailable in this region",
        500 | 502 | 503 | 504 => "provider temporarily unavailable",
        _ => "request rejected",
    }
}

/// Host portion of an already-canonicalized URL, used when a provider omits titles.
fn host_label(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .host_str()
                .map(|host| host.trim_start_matches("www.").to_owned())
        })
        .unwrap_or_else(|| url.to_owned())
}

fn resolve_endpoint(template_url: &str, endpoint: Option<&str>) -> String {
    match endpoint {
        Some(base) => match (base.contains('?'), template_url.split_once('?')) {
            (false, Some((_, query))) => format!("{base}?{query}"),
            _ => base.to_owned(),
        },
        None => template_url.to_owned(),
    }
}

fn render_json_template(template: &Value, query: &str) -> Value {
    match template {
        Value::String(text) => Value::String(text.replace("{{query}}", query)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| render_json_template(item, query))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), render_json_template(value, query)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn missing_items_error(pointer: &str, value: &Value) -> String {
    if let Some(object) = value.as_object() {
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        const MAX_KEYS: usize = 12;
        let truncated = keys.len() > MAX_KEYS;
        keys.truncate(MAX_KEYS);
        if keys.is_empty() {
            return format!("missing result array: {pointer} (top-level keys: <empty object>)");
        }
        let suffix = if truncated { ", ..." } else { "" };
        return format!(
            "missing result array: {pointer} (top-level keys: {}{suffix})",
            keys.join(", ")
        );
    }
    format!("missing result array: {pointer}")
}

/// Text form of a JSON value: strings as-is, numbers as decimal, arrays of scalars
/// joined by newlines (Exa highlights / string arrays), everything else empty.
fn json_value_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn selector(value: &str) -> Result<Selector, String> {
    Selector::parse(value).map_err(|_| format!("invalid selector: {value}"))
}

fn text(element: ElementRef<'_>) -> String {
    element
        .text()
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

fn search_url(template: &str, query: &str) -> String {
    template.replace(
        "{query}",
        &url::form_urlencoded::byte_serialize(query.as_bytes()).collect::<String>(),
    )
}

fn user_agent() -> &'static str {
    // Identifies this product, not the sibling Cursor BYOK one it was forked from.
    "Mozilla/5.0 (compatible; haxsd-byok/0.1; +https://github.com)"
}

fn json_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => String::new(),
    }
}

fn plain_text(value: &str) -> String {
    let fragment = Html::parse_fragment(value);
    fragment
        .root_element()
        .text()
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

fn canonical_url(value: &str) -> Option<String> {
    canonicalize(Url::parse(value).ok()?)
}

fn result_url(base: &Url, href: &str) -> Option<String> {
    canonicalize(base.join(href).ok()?)
}

fn canonicalize(mut url: Url) -> Option<String> {
    if let Some(target) = redirected_target(&url) {
        url = target;
    }
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_fragment(None);
    let retained = url
        .query_pairs()
        .filter(|(key, _)| {
            !key.starts_with("utm_")
                && !matches!(key.as_ref(), "gclid" | "fbclid" | "mc_cid" | "mc_eid")
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    url.set_query(None);
    if !retained.is_empty() {
        url.query_pairs_mut().extend_pairs(retained);
    }
    Some(url.to_string().trim_end_matches('/').to_string())
}

fn redirected_target(url: &Url) -> Option<Url> {
    let host = url.host_str()?;
    if host.contains("bing.com") && url.path() == "/ck/a" {
        return url
            .query_pairs()
            .find(|(name, _)| name == "u")
            .and_then(|(_, value)| value.strip_prefix("a1").map(str::to_string))
            .and_then(|value| URL_SAFE_NO_PAD.decode(value).ok())
            .and_then(|value| String::from_utf8(value).ok())
            .and_then(|value| Url::parse(&value).ok());
    }
    let key = if host.contains("duckduckgo.com") {
        "uddg"
    } else if host.contains("google.") && url.path() == "/url" {
        "q"
    } else {
        return None;
    };
    url.query_pairs()
        .find(|(name, _)| name == key)
        .and_then(|(_, value)| Url::parse(&value).ok())
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;
    use crate::search::test_support::StubServer;

    fn html_engine(stub: &StubServer) -> HtmlEngine {
        HtmlEngine::new(
            "stub",
            stub.url("/search?q={query}"),
            "div.result",
            "a.title",
            "a.title",
            "span.snippet",
        )
    }

    /// 搜索引擎的响应以前是 `response.text()`,没有任何体积上限;一个超大响应就能把服务端
    /// 内存撑起来。抓取侧的 5 MiB 上限现在由两边共用。
    #[tokio::test]
    async fn an_oversized_search_response_is_rejected_instead_of_read_into_memory() {
        let stub = StubServer::fixed(
            StatusCode::OK,
            "text/html",
            vec![b'x'; super::super::fetch::MAX_RESPONSE_SIZE + 1],
        )
        .await;

        let error = html_engine(&stub)
            .search(&reqwest::Client::new(), "q")
            .await
            .unwrap_err();

        assert!(error.contains("5 MiB"), "{error}");
    }

    /// 正常大小的响应仍然照常解析(上限不是把搜索引擎关掉)。
    #[tokio::test]
    async fn a_search_response_within_the_limit_is_parsed() {
        let stub = StubServer::fixed(
            StatusCode::OK,
            "text/html",
            br#"<html><body><div class="result"><a class="title" href="https://example.com/a">Title</a><span class="snippet">snip</span></div></body></html>"#
                .to_vec(),
        )
        .await;

        let hits = html_engine(&stub)
            .search(&reqwest::Client::new(), "q")
            .await
            .unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://example.com/a");
        assert_eq!(hits[0].chunk, "snip");
    }

    /// 搜索结果里的跳转链接要还原成真实目标,并去掉跟踪参数与片段 —— 这些 URL 会被
    /// 模型当作后续 WebFetch 的输入。
    #[test]
    fn search_result_urls_are_unwrapped_and_cleaned() {
        let google =
            Url::parse("https://www.google.com/url?q=https://example.com/page&sa=U").unwrap();
        assert_eq!(canonicalize(google).unwrap(), "https://example.com/page");

        let duckduckgo =
            Url::parse("https://duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fpage").unwrap();
        assert_eq!(
            canonicalize(duckduckgo).unwrap(),
            "https://example.com/page"
        );

        let tracked = Url::parse("https://example.com/page?utm_source=x&keep=1#section").unwrap();
        assert_eq!(
            canonicalize(tracked).unwrap(),
            "https://example.com/page?keep=1"
        );

        let unsupported = Url::parse("ftp://example.com/file").unwrap();
        assert!(canonicalize(unsupported).is_none());
    }

    /// bing 的跳转把目标塞在 base64url 的 `u=a1...` 里。
    #[test]
    fn bing_redirect_targets_are_decoded_from_their_parameter() {
        let target = "https://example.com/bing-target";
        let encoded = URL_SAFE_NO_PAD.encode(target);
        let url = Url::parse(&format!("https://www.bing.com/ck/a?u=a1{encoded}")).unwrap();
        assert_eq!(canonicalize(url).unwrap(), target);
    }
}
