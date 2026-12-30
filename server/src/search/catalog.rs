//! Defines available search services and configuration.
//!
//! Each row is a **source description**: how to build the request, where the results
//! live in the response, and what the settings panel needs to know before showing
//! it (does it need a key, can it run keyless, is it on at first boot). The runtime
//! never builds a row from persisted data — only the enabled set and per-provider
//! keys come from settings (`store::WebSearchSettings`).
use super::engine::{
    ApiBody, ApiConfig, ApiEngine, AuthKind, HtmlEngine, JsonEngine, SearchEngine,
};

macro_rules! html {
    ($id:literal, $url:literal, $item:literal, $title:literal, $link:literal, $snippet:literal) => {
        SearchEngine::Html(HtmlEngine::new(
            $id,
            $url.to_owned(),
            $item,
            $title,
            $link,
            $snippet,
        ))
    };
}

macro_rules! json {
    ($id:literal, $url:literal, $items:literal, $title:literal, $link:literal, $snippet:literal) => {
        SearchEngine::Json(JsonEngine::new(
            $id,
            $url.to_owned(),
            $items,
            $title,
            $link,
            $snippet,
            None,
        ))
    };
    ($id:literal, $url:literal, $items:literal, $title:literal, $link:literal, $snippet:literal, $template:literal) => {
        SearchEngine::Json(JsonEngine::new(
            $id,
            $url.to_owned(),
            $items,
            $title,
            $link,
            $snippet,
            Some($template),
        ))
    };
}

/// One built-in engine row: what the scheduler and the settings UI need.
#[derive(Clone, Debug)]
pub struct CatalogEntry {
    /// Stable id. Also the key under which its credential is stored.
    pub id: &'static str,
    /// `html`, `json` or `api`.
    pub kind: &'static str,
    /// Whether a credential can be stored for this provider at all.
    pub accepts_key: bool,
    /// Required / Optional / None.
    pub auth: AuthKind,
    /// Short doc link shown next to the row.
    pub docs_url: &'static str,
    /// Whether a first boot with no saved settings includes this row.
    pub default_enabled: bool,
    /// Request shape for `api` rows; `None` for HTML/JSON scrapers.
    pub api: Option<ApiConfig>,
}

impl CatalogEntry {
    /// Is the provider usable in this run given whether a key exists?
    pub fn eligible(&self, key_present: bool) -> bool {
        match self.auth {
            AuthKind::Required => key_present,
            AuthKind::Optional | AuthKind::None => true,
        }
    }
}

/// Every row the gateway knows how to run, in catalog order. Used by the settings
/// panel (`GET /settings/web-search`) and by the runtime when resolving enabled ids.
pub fn entries() -> Vec<CatalogEntry> {
    vec![
        // ── General web (HTML scraped) ────────────────────────────────────
        row(
            "google",
            "html",
            false,
            AuthKind::None,
            false,
            "https://www.google.com/",
        ),
        row(
            "bing",
            "html",
            false,
            AuthKind::None,
            true,
            "https://www.bing.com/",
        ),
        row(
            "brave",
            "html",
            false,
            AuthKind::None,
            false,
            "https://search.brave.com/",
        ),
        row(
            "duckduckgo",
            "html",
            false,
            AuthKind::None,
            false,
            "https://html.duckduckgo.com/",
        ),
        row(
            "startpage",
            "html",
            false,
            AuthKind::None,
            false,
            "https://www.startpage.com/",
        ),
        row(
            "yahoo",
            "html",
            false,
            AuthKind::None,
            true,
            "https://search.yahoo.com/",
        ),
        row(
            "mojeek",
            "html",
            false,
            AuthKind::None,
            true,
            "https://www.mojeek.com/",
        ),
        row(
            "qwant",
            "html",
            false,
            AuthKind::None,
            false,
            "https://www.qwant.com/",
        ),
        row(
            "ecosia",
            "html",
            false,
            AuthKind::None,
            false,
            "https://www.ecosia.org/",
        ),
        row(
            "yandex",
            "html",
            false,
            AuthKind::None,
            false,
            "https://yandex.com/",
        ),
        row(
            "baidu",
            "html",
            false,
            AuthKind::None,
            false,
            "https://www.baidu.com/",
        ),
        row(
            "sogou",
            "html",
            false,
            AuthKind::None,
            false,
            "https://www.sogou.com/",
        ),
        row(
            "so360",
            "html",
            false,
            AuthKind::None,
            false,
            "https://www.so.com/",
        ),
        row(
            "naver",
            "html",
            false,
            AuthKind::None,
            false,
            "https://search.naver.com/",
        ),
        row(
            "seznam",
            "html",
            false,
            AuthKind::None,
            false,
            "https://search.seznam.cz/",
        ),
        // DuckDuckGo's JS-free "Lite" page (the original `html.duckduckgo.com/html/`
        // row above is kept as-is).
        row(
            "duckduckgo_lite",
            "html",
            false,
            AuthKind::None,
            false,
            "https://lite.duckduckgo.com/",
        ),
        // ── General web (JSON APIs / structured) ─────────────────────────
        row(
            "wikipedia",
            "json",
            false,
            AuthKind::None,
            true,
            "https://www.wikipedia.org/",
        ),
        row(
            "github",
            "html",
            false,
            AuthKind::None,
            true,
            "https://github.com/search",
        ),
        row(
            "stackoverflow",
            "json",
            false,
            AuthKind::None,
            true,
            "https://api.stackexchange.com/",
        ),
        row(
            "crates_io",
            "json",
            false,
            AuthKind::None,
            true,
            "https://crates.io/",
        ),
        row(
            "npm",
            "json",
            false,
            AuthKind::None,
            true,
            "https://registry.npmjs.org/",
        ),
        row(
            "pypi",
            "html",
            false,
            AuthKind::None,
            true,
            "https://pypi.org/search/",
        ),
        row(
            "arxiv",
            "html",
            false,
            AuthKind::None,
            true,
            "https://arxiv.org/search/",
        ),
        row(
            "crossref",
            "json",
            false,
            AuthKind::None,
            true,
            "https://api.crossref.org/",
        ),
        // ── Commercial search APIs (bring your own key) ──────────────────
        api_row(&DEEPSEEK, true, "https://api-docs.deepseek.com/"),
        api_row(
            &TAVILY,
            true,
            "https://docs.tavily.com/documentation/api-reference/endpoint/search",
        ),
        api_row(
            &BRAVE_API,
            true,
            "https://api-dashboard.search.brave.com/app/documentation/web-search/get-started",
        ),
        api_row(&EXA, true, "https://docs.exa.ai/reference/search"),
        api_row(&SERPER, true, "https://serper.dev/"),
        api_row(&BOCHA, true, "https://open.bochaai.com/"),
        api_row(
            &ZHIPU,
            true,
            "https://docs.bigmodel.cn/cn/guide/tools/web-search",
        ),
        api_row(
            &FIRECRAWL,
            true,
            "https://docs.firecrawl.dev/features/search",
        ),
        api_row(
            &PARALLEL,
            true,
            "https://docs.parallel.ai/search/search-quickstart",
        ),
        api_row(&TINYFISH, true, "https://docs.tinyfish.ai/search-api"),
        api_row(
            &KEENABLE,
            true,
            "https://docs.keenable.ai/api-reference/search",
        ),
        api_row(
            &ANYSEARCH,
            true,
            "https://www.anysearch.com/docs/api-endpoints/v1-search",
        ),
        api_row(
            &OPENCODE,
            true,
            "https://opencode.ai/docs/console/websearch/",
        ),
    ]
}

const fn row(
    id: &'static str,
    kind: &'static str,
    accepts_key: bool,
    auth: AuthKind,
    default_enabled: bool,
    docs_url: &'static str,
) -> CatalogEntry {
    CatalogEntry {
        id,
        kind,
        accepts_key,
        auth,
        docs_url,
        default_enabled,
        api: None,
    }
}

// ── Hosted search API request shapes (verified against provider docs) ─────────────

// DeepSeek Search: POST https://api.deepseek.com/v1/tools/search; Authorization: Bearer.
// Response: { type: "text", results: [{ title, url, snippet, summary }] }.
const DEEPSEEK: ApiConfig = ApiConfig {
    id: "deepseek",
    url: "https://api.deepseek.com/v1/tools/search",
    auth: AuthKind::Required,
    header: "authorization",
    prefix: "Bearer ",
    body: ApiBody::DeepSeek,
    items: "/results",
    title: "/title",
    link: "/url",
    snippet: "/summary",
    snippet_fallback: Some("/snippet"),
};

// Tavily Search: POST https://api.tavily.com/search; Authorization: Bearer.
// Response: { results: [{ title, url, content }] }.
const TAVILY: ApiConfig = ApiConfig {
    id: "tavily",
    url: "https://api.tavily.com/search",
    auth: AuthKind::Required,
    header: "authorization",
    prefix: "Bearer ",
    body: ApiBody::Tavily,
    items: "/results",
    title: "/title",
    link: "/url",
    snippet: "/content",
    snippet_fallback: None,
};

// Brave Search API: GET https://api.search.brave.com/res/v1/web/search?q=…&count=10;
// X-Subscription-Token required. Response: { type: "search", web: { results: [{ title, url, description }] } }.
const BRAVE_API: ApiConfig = ApiConfig {
    id: "brave_api",
    url: "https://api.search.brave.com/res/v1/web/search?q={query}&count=10",
    auth: AuthKind::Required,
    header: "x-subscription-token",
    prefix: "",
    body: ApiBody::None,
    items: "/web/results",
    title: "/title",
    link: "/url",
    snippet: "/description",
    snippet_fallback: None,
};

// Exa Search: POST https://api.exa.ai/search; x-api-key required.
// Response: { results: [{ title, url, highlights: [...], text }] }.
const EXA: ApiConfig = ApiConfig {
    id: "exa",
    url: "https://api.exa.ai/search",
    auth: AuthKind::Required,
    header: "x-api-key",
    prefix: "",
    body: ApiBody::Exa,
    items: "/results",
    title: "/title",
    link: "/url",
    snippet: "/highlights",
    snippet_fallback: Some("/text"),
};

// Serper: POST https://google.serper.dev/search; X-API-KEY required.
// Response: { searchParameters, organic: [{ title, link, snippet }] }.
const SERPER: ApiConfig = ApiConfig {
    id: "serper",
    url: "https://google.serper.dev/search",
    auth: AuthKind::Required,
    header: "x-api-key",
    prefix: "",
    body: ApiBody::Serper,
    items: "/organic",
    title: "/title",
    link: "/link",
    snippet: "/snippet",
    snippet_fallback: None,
};

// Bocha Web Search: POST https://api.bocha.cn/v1/web-search; Authorization: Bearer.
// Response: { code: 200, data: { webPages: { value: [{ name, url, summary, snippet }] } } }.
const BOCHA: ApiConfig = ApiConfig {
    id: "bocha",
    url: "https://api.bocha.cn/v1/web-search",
    auth: AuthKind::Required,
    header: "authorization",
    prefix: "Bearer ",
    body: ApiBody::Bocha,
    items: "/data/webPages/value",
    title: "/name",
    link: "/url",
    snippet: "/summary",
    snippet_fallback: Some("/snippet"),
};

// Zhipu BigModel Web Search: POST https://open.bigmodel.cn/api/paas/v4/web_search;
// Authorization: Bearer. Response: { id, search_result: [{ title, link, content }] }.
const ZHIPU: ApiConfig = ApiConfig {
    id: "zhipu",
    url: "https://open.bigmodel.cn/api/paas/v4/web_search",
    auth: AuthKind::Required,
    header: "authorization",
    prefix: "Bearer ",
    body: ApiBody::Zhipu,
    items: "/search_result",
    title: "/title",
    link: "/link",
    snippet: "/content",
    snippet_fallback: None,
};

// TinyFish Search: GET https://api.search.tinyfish.ai/?query=… ; X-API-Key required;
// free daily allowance on Hobby, then 429. Response: { results: [{ title, url, snippet }] }.
const TINYFISH: ApiConfig = ApiConfig {
    id: "tinyfish",
    url: "https://api.search.tinyfish.ai/?query={query}",
    auth: AuthKind::Required,
    header: "x-api-key",
    prefix: "",
    body: ApiBody::None,
    items: "/results",
    title: "/title",
    link: "/url",
    snippet: "/snippet",
    snippet_fallback: None,
};

// Keenable Search: POST https://api.keenable.ai/v1/search; X-API-Key required.
// Body: { query, max_results }. Response: { query, mode, results: [{ title, url, snippet }] }.
const KEENABLE: ApiConfig = ApiConfig {
    id: "keenable",
    url: "https://api.keenable.ai/v1/search",
    auth: AuthKind::Required,
    header: "x-api-key",
    prefix: "",
    body: ApiBody::Keenable,
    items: "/results",
    title: "/title",
    link: "/url",
    snippet: "/snippet",
    snippet_fallback: None,
};

// AnySearch /v1/search: POST JSON {query, max_results}; Authorization: Bearer only when a
// key is saved (anonymous per-IP daily quota otherwise). Response: { data: { results: [{ title, url, snippet }] } }.
const ANYSEARCH: ApiConfig = ApiConfig {
    id: "anysearch",
    url: "https://api.anysearch.com/v1/search",
    auth: AuthKind::Optional,
    header: "authorization",
    prefix: "Bearer ",
    body: ApiBody::AnySearch,
    items: "/data/results",
    title: "/title",
    link: "/url",
    snippet: "/snippet",
    snippet_fallback: None,
};

// Firecrawl /v2/search: POST JSON {query, limit}; Authorization: Bearer required.
// Response: { success, data: { web: [{ title, url, description }] } }.
const FIRECRAWL: ApiConfig = ApiConfig {
    id: "firecrawl",
    url: "https://api.firecrawl.dev/v2/search",
    auth: AuthKind::Required,
    header: "authorization",
    prefix: "Bearer ",
    body: ApiBody::Firecrawl,
    items: "/data/web",
    title: "/title",
    link: "/url",
    snippet: "/description",
    snippet_fallback: None,
};

// Parallel Search v1: POST JSON {objective, search_queries, mode, advanced_settings.max_results};
// x-api-key required. Response: { results: [{ title, url, excerpts: [...] }] }.
const PARALLEL: ApiConfig = ApiConfig {
    id: "parallel",
    url: "https://api.parallel.ai/v1/search",
    auth: AuthKind::Required,
    header: "x-api-key",
    prefix: "",
    body: ApiBody::Parallel,
    items: "/results",
    title: "/title",
    link: "/url",
    snippet: "/excerpts",
    snippet_fallback: None,
};

// OpenCode Console Web Search HTTP API: POST JSON {query}; Authorization: Bearer oc_sk_… required.
// Response: { providerID: "opencode", results: [{ title, url, content }] } (title may be missing).
const OPENCODE: ApiConfig = ApiConfig {
    id: "opencode",
    url: "https://opencode.ai/console/api/websearch",
    auth: AuthKind::Required,
    header: "authorization",
    prefix: "Bearer ",
    body: ApiBody::OpenCode,
    items: "/results",
    title: "/title",
    link: "/url",
    snippet: "/content",
    snippet_fallback: None,
};

fn api_row(config: &'static ApiConfig, accepts_key: bool, docs_url: &'static str) -> CatalogEntry {
    CatalogEntry {
        id: config.id,
        kind: "api",
        accepts_key,
        auth: config.auth,
        docs_url,
        default_enabled: false,
        api: Some(*config),
    }
}

/// `ApiConfig` for a row by id; `None` for unknown ids and non-API rows.
pub fn api_config(id: &str) -> Option<ApiConfig> {
    entries()
        .into_iter()
        .filter_map(|entry| entry.api)
        .find(|config| config.id == id)
}

/// Build one engine by id. `key` is the stored credential for this provider
/// (ignored for rows that accept none). `None` when the id is unknown.
pub(crate) fn engine(id: &'static str, key: Option<&str>) -> Option<SearchEngine> {
    let engine = match id {
        "google" => html!(
            "google",
            "https://www.google.com/search?q={query}&num=10",
            "div.MjjYud",
            "h3",
            "a",
            "div.VwiC3b"
        ),
        "bing" => html!(
            "bing",
            "https://www.bing.com/search?q={query}&count=10",
            "li.b_algo",
            "h2",
            "h2 a",
            ".b_caption p"
        ),
        "brave" => html!(
            "brave",
            "https://search.brave.com/search?q={query}&source=web",
            ".snippet",
            ".title",
            "a",
            ".snippet-description"
        ),
        "duckduckgo" => html!(
            "duckduckgo",
            "https://html.duckduckgo.com/html/?q={query}",
            ".result",
            ".result__a",
            ".result__a",
            ".result__snippet"
        ),
        // DuckDuckGo's JS-free "Lite" page. Rows are `tr` blocks; organic results carry
        // `a.result-link` and `.result-snippet`, the surrounding ad rows do not.
        "duckduckgo_lite" => html!(
            "duckduckgo_lite",
            "https://lite.duckduckgo.com/lite/?q={query}",
            "tr",
            "a.result-link",
            "a.result-link",
            ".result-snippet"
        ),
        "startpage" => html!(
            "startpage",
            "https://www.startpage.com/sp/search?query={query}",
            ".w-gl__result",
            ".w-gl__result-title",
            "a.w-gl__result-title",
            ".w-gl__description"
        ),
        "yahoo" => html!(
            "yahoo",
            "https://search.yahoo.com/search?p={query}",
            "div.dd.algo",
            "h3.title",
            "h3.title a",
            ".compText"
        ),
        "mojeek" => html!(
            "mojeek",
            "https://www.mojeek.com/search?q={query}",
            "ul.results-standard > li",
            "h2",
            "h2 a",
            ".s"
        ),
        "qwant" => html!(
            "qwant",
            "https://www.qwant.com/?q={query}&t=web",
            "article",
            "h2",
            "a",
            "p"
        ),
        "ecosia" => html!(
            "ecosia",
            "https://www.ecosia.org/search?q={query}",
            "article",
            "h2",
            "a",
            "p"
        ),
        "yandex" => html!(
            "yandex",
            "https://yandex.com/search/?text={query}",
            ".serp-item",
            "h2",
            "h2 a",
            ".OrganicTextContentSpan"
        ),
        "baidu" => html!(
            "baidu",
            "https://www.baidu.com/s?wd={query}",
            "div.result",
            "h3",
            "h3 a",
            ".c-abstract"
        ),
        "sogou" => html!(
            "sogou",
            "https://www.sogou.com/web?query={query}",
            ".vrwrap",
            "h3",
            "h3 a",
            ".str_info"
        ),
        "so360" => html!(
            "so360",
            "https://www.so.com/s?q={query}",
            ".res-list",
            "h3",
            "h3 a",
            ".res-desc"
        ),
        "naver" => html!(
            "naver",
            "https://search.naver.com/search.naver?query={query}",
            ".total_wrap",
            ".total_tit",
            "a.total_tit",
            ".dsc_txt"
        ),
        "seznam" => html!(
            "seznam",
            "https://search.seznam.cz/?q={query}",
            ".Result",
            ".Result-title",
            "a.Result-title",
            ".Result-description"
        ),
        "wikipedia" => json!(
            "wikipedia",
            "https://en.wikipedia.org/w/api.php?action=query&list=search&srsearch={query}&srlimit=10&format=json",
            "/query/search",
            "/title",
            "/pageid",
            "/snippet",
            "https://en.wikipedia.org/?curid={value}"
        ),
        "github" => html!(
            "github",
            "https://github.com/search?q={query}&type=repositories",
            "[data-testid='results-list'] > div",
            "h3",
            "h3 a",
            "p"
        ),
        "stackoverflow" => json!(
            "stackoverflow",
            "https://api.stackexchange.com/2.3/search/advanced?site=stackoverflow&q={query}&pagesize=10&filter=withbody",
            "/items",
            "/title",
            "/link",
            "/body"
        ),
        "crates_io" => json!(
            "crates_io",
            "https://crates.io/api/v1/crates?q={query}&per_page=10",
            "/crates",
            "/name",
            "/id",
            "/description",
            "https://crates.io/crates/{value}"
        ),
        "npm" => json!(
            "npm",
            "https://registry.npmjs.org/-/v1/search?text={query}&size=10",
            "/objects",
            "/package/name",
            "/package/links/npm",
            "/package/description"
        ),
        "pypi" => html!(
            "pypi",
            "https://pypi.org/search/?q={query}",
            ".package-snippet",
            ".package-snippet__name",
            "a.package-snippet",
            ".package-snippet__description"
        ),
        "arxiv" => html!(
            "arxiv",
            "https://arxiv.org/search/?query={query}&searchtype=all",
            "li.arxiv-result",
            "p.title",
            "p.list-title a",
            "span.abstract-full"
        ),
        "crossref" => json!(
            "crossref",
            "https://api.crossref.org/works?query={query}&rows=10",
            "/message/items",
            "/title/0",
            "/URL",
            "/abstract"
        ),
        // ── Commercial search APIs ───────────────────────────────────────
        // A keyed row without a credential still builds: eligibility is decided by the
        // plan, and letting `test_provider` reach `ApiEngine::search` returns the clear
        // "requires an API key" error instead of "unknown engine".
        _ => {
            let config = api_config(id)?;
            SearchEngine::Api(ApiEngine::from_config(&config, None, key))
        }
    };
    Some(engine)
}

/// Every row the runtime can run when no per-provider credential is available:
/// HTML and JSON scrapers only. Commercial API rows (including anonymous ones)
/// stay opt-in via saved settings and must never be reached by store-less
/// `WebSearch::built_in()` calls.
pub fn engines() -> Vec<SearchEngine> {
    entries()
        .into_iter()
        .filter(|entry| entry.kind != "api" && entry.eligible(false))
        .filter_map(|entry| engine(entry.id, None))
        .collect()
}

/// Ids enabled on first boot (no saved settings row yet).
pub(crate) fn default_enabled_ids() -> Vec<&'static str> {
    entries()
        .into_iter()
        .filter(|entry| entry.default_enabled && entry.eligible(false))
        .map(|entry| entry.id)
        .collect()
}
