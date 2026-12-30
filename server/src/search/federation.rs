//! Aggregates and ranks results from search sources.
//!
//! `WebSearch` has two shapes:
//! - `WebSearch::with_engines(..)` / `built_in()` — fixed engine list, direct client. Used
//!   by tests and store-less callers; always `Multiple` with no credentials.
//! - `WebSearch::managed(store)` — production. Reads `store.web_search_settings()` on every
//!   `search()` (one row, cheap), builds the eligible engines for the saved toggle set and
//!   keys, and applies the saved strategy. When nothing is enabled/eligible it returns a
//!   typed error **before** building a client or touching the network — disabling all local
//!   search must be silent, not a hang or a stray request.
use std::{
    cmp::Ordering,
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{stream::FuturesUnordered, StreamExt};
use tokio::sync::OnceCell;

use crate::store::{CustomSearchProvider, SearchStrategy, Store, WebSearchSettings};

use super::{catalog, catalog_entries, SearchEngine, SearchHit};

const RRF_K: f64 = 60.0;
const MAX_RESULTS: usize = 15;

/// 同一个 query 的短期结果缓存:重试与多轮追问常常问同一个问题,而每次搜索都是 23 个出网
/// 请求。TTL 取 5 分钟(搜索引擎自己的结果窗口远大于此),条目上限 16,防止长期运行攒下
/// 无界内存;只缓存成功结果,失败照旧重试。
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const CACHE_ENTRIES: usize = 16;

/// 缓存键 = query + 本次生效的引擎指纹（策略 / 启用集 / 凭据存在与否）。用户在设置页
/// 改了开关或填了 Key 之后，下一次搜索不会命中按旧集合合并的旧结果。
type ResultCache = HashMap<String, (Instant, Vec<SearchHit>)>;

/// A fully resolved search request: which engines to call and how to combine them.
#[derive(Clone)]
pub struct SearchPlan {
    pub engines: Vec<SearchEngine>,
    pub strategy: SearchStrategy,
    pub fingerprint: String,
}

impl SearchPlan {
    /// Engine ids in dispatch order (for tests and debug logs).
    pub fn ids(&self) -> Vec<&str> {
        self.engines.iter().map(SearchEngine::id).collect()
    }

    /// The single chosen engine in single-engine mode; `None` for multiple mode.
    pub fn single_engine(&self) -> Option<&SearchEngine> {
        (self.strategy == SearchStrategy::Single)
            .then(|| self.engines.first())
            .flatten()
    }
}

impl SearchPlan {
    /// Build the plan from saved settings. Returns `Err(SearchError)` with the
    /// "disabled" wording when no engine is enabled/eligible — callers return it without
    /// constructing an HTTP client.
    pub(crate) fn from_settings(settings: &WebSearchSettings) -> Result<Self, SearchError> {
        let entries = catalog::entries();
        let eligible = settings.eligible_ids();
        if eligible.is_empty() {
            if settings.enabled.is_empty() {
                return Err(SearchError(
                    "local web search is disabled in Settings → Network → Web search. Use another available search tool (an MCP search tool, or the provider's built-in web search), or answer without web results.".to_owned(),
                ));
            }
            let known: Vec<&str> = settings
                .enabled
                .iter()
                .map(String::as_str)
                .filter(|id| {
                    entries.iter().any(|e| e.id == *id)
                        || settings.custom_providers.iter().any(|c| c.id == *id)
                })
                .collect();
            if known.is_empty() {
                return Err(SearchError(
                    "no eligible local search engine: all enabled engine ids are unknown"
                        .to_owned(),
                ));
            }
            let missing: Vec<&str> = known
                .iter()
                .copied()
                .filter(|id| {
                    entries
                        .iter()
                        .any(|e| e.id == *id && e.auth == super::AuthKind::Required)
                        || settings
                            .custom_providers
                            .iter()
                            .any(|c| c.id == *id && c.accepts_key())
                })
                .collect();
            if missing.is_empty() {
                return Err(SearchError(
                    "no eligible local search engine: enabled engines are unavailable".to_owned(),
                ));
            }
            return Err(SearchError(format!(
                "no eligible local search engine: every enabled API provider needs an API key (missing: {})",
                missing.join(", ")
            )));
        }
        let chosen: Vec<String> = match settings.strategy {
            SearchStrategy::Multiple => eligible,
            SearchStrategy::Single => {
                // Preferred engine if it is enabled and eligible; otherwise the first
                // eligible one in catalog order.
                let preferred = settings
                    .single_provider
                    .as_deref()
                    .filter(|id| eligible.iter().any(|entry| entry == id))
                    .map(str::to_owned);
                vec![preferred.unwrap_or_else(|| eligible[0].clone())]
            }
        };
        let mut engines = Vec::with_capacity(chosen.len());
        let mut built_ids = Vec::with_capacity(chosen.len());
        let mut key_flags = Vec::with_capacity(chosen.len());
        let mut custom_fingerprints = Vec::new();
        for id in &chosen {
            let built = if let Some(engine) = catalog::engine(id, settings.key(id)) {
                Some(engine)
            } else if let Some(custom) = settings
                .custom_providers
                .iter()
                .find(|entry| entry.id == *id)
            {
                match super::ApiEngine::from_custom(custom, None, settings.key(id)) {
                    Ok(engine) => {
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        serde_json::to_string(custom)
                            .unwrap_or_default()
                            .hash(&mut hasher);
                        custom_fingerprints.push(format!("{id}:{:016x}", hasher.finish()));
                        Some(SearchEngine::Api(engine))
                    }
                    Err(error) => {
                        tracing::warn!(
                            provider = id.as_str(),
                            %error,
                            "skipping invalid custom web search provider"
                        );
                        None
                    }
                }
            } else {
                None
            };
            if let Some(engine) = built {
                built_ids.push(id.as_str());
                key_flags.push(format!(
                    "{id}:{}",
                    settings.key(id).map(|_| "key").unwrap_or("nokey")
                ));
                engines.push(engine);
            }
        }
        if engines.is_empty() {
            return Err(SearchError(
                "no eligible local search engine: enabled engines are unavailable".to_owned(),
            ));
        }
        let fingerprint = format!(
            "{:?}|{}|{}|{}",
            settings.strategy,
            built_ids.join(","),
            key_flags.join(","),
            custom_fingerprints.join(",")
        );
        Ok(Self {
            engines,
            strategy: settings.strategy,
            fingerprint,
        })
    }
}

#[derive(Clone)]
pub struct WebSearch {
    client: SearchClient,
    engines: Vec<SearchEngine>,
    cache: Arc<parking_lot::Mutex<ResultCache>>,
}

#[derive(Clone)]
enum SearchClient {
    /// 客户端按实例记忆:以前每次 `search()` 都走一遍 `network::client`(读代理设置 + 建连接
    /// 池),一次工具轮里 23 个引擎共用同一个客户端就够。实例的生命周期是一个 run,所以不会
    /// 像进程级缓存那样在代理设置变化后长期发往旧路由。
    Managed {
        store: Store,
        client: Arc<OnceCell<reqwest::Client>>,
    },
    Direct(reqwest::Client),
}

#[derive(Debug, thiserror::Error)]
#[error("web search failed: {0}")]
pub struct SearchError(pub(crate) String);

impl SearchError {
    /// True when no local engine was enabled/eligible (as opposed to every enabled
    /// engine failing on the network). Let fictional callers word their fallback apart.
    pub fn is_disabled(&self) -> bool {
        self.0.starts_with("local web search is disabled")
    }
}

impl WebSearch {
    /// Fixed catalog with credentials ignored (keyed providers are not included).
    pub fn built_in() -> Self {
        Self::with_engines(catalog::engines())
    }

    /// Production constructor: settings-driven engines (see the module docs).
    pub fn managed(store: Store) -> Self {
        Self {
            client: SearchClient::Managed {
                store,
                client: Arc::new(OnceCell::new()),
            },
            engines: Vec::new(),
            cache: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }

    pub fn with_engines<I, E>(engines: I) -> Self
    where
        I: IntoIterator<Item = E>,
        E: Into<SearchEngine>,
    {
        Self {
            client: SearchClient::Direct(reqwest::Client::new()),
            engines: engines.into_iter().map(Into::into).collect(),
            cache: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }

    pub fn engine_ids(&self) -> Vec<&str> {
        self.engines.iter().map(SearchEngine::id).collect()
    }

    /// Resolve the engines for this call. `managed` reads the saved settings;
    /// fixed instances use their own engine list (fingerprint is that list's ids).
    async fn plan(&self) -> Result<SearchPlan, SearchError> {
        match &self.client {
            SearchClient::Managed { store, .. } => {
                let settings = store.web_search_settings().await.map_err(|error| {
                    SearchError(format!("cannot read web search settings: {error}"))
                })?;
                SearchPlan::from_settings(&settings)
            }
            SearchClient::Direct(_) => Ok(SearchPlan {
                engines: self.engines.clone(),
                strategy: SearchStrategy::Multiple,
                fingerprint: format!(
                    "fixed|{}",
                    self.engines
                        .iter()
                        .map(SearchEngine::id)
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            }),
        }
    }

    pub async fn search(&self, query: &str) -> Result<Vec<SearchHit>, SearchError> {
        let query = query.trim();
        if query.is_empty() {
            return Err(SearchError("query is empty".into()));
        }
        // Resolve before looking at the cache: a settings change since the last call
        // must not serve results merged under the old engine set.
        let plan = self.plan().await?;
        let cache_key = format!("{}|{}", plan.fingerprint, query);
        if let Some(cached) = self.cached_results(&cache_key) {
            tracing::debug!(
                query,
                results = cached.len(),
                "serving web search from cache"
            );
            return Ok(cached);
        }
        if plan.engines.is_empty() {
            return Err(SearchError(
                "local web search has no engines: the catalog is empty".to_owned(),
            ));
        }
        let client = self.client().await?;
        let results = match plan.strategy {
            SearchStrategy::Single => self.search_single(&client, query, &plan).await?,
            SearchStrategy::Multiple => self.search_multiple(&client, query, &plan).await?,
        };
        self.remember_results(&cache_key, &results);
        Ok(results)
    }

    /// Exactly one engine. Its failure is the call's failure — no silent fallback to a
    /// different provider in the same call (the user asked for that engine specifically).
    async fn search_single(
        &self,
        client: &reqwest::Client,
        query: &str,
        plan: &SearchPlan,
    ) -> Result<Vec<SearchHit>, SearchError> {
        let engine = &plan.engines[0];
        let id = engine.id();
        let results =
            match tokio::time::timeout(Duration::from_secs(10), engine.search(client, query)).await
            {
                Ok(Ok(results)) if !results.is_empty() => results,
                Ok(Ok(_)) => {
                    return Err(SearchError(format!("no results from engine {id}")));
                }
                Ok(Err(error)) => {
                    return Err(SearchError(format!("engine {id} failed: {error}")));
                }
                Err(_) => {
                    return Err(SearchError(format!("engine {id} timed out after 10s")));
                }
            };
        let mut results = results;
        results.truncate(MAX_RESULTS);
        Ok(results)
    }

    async fn search_multiple(
        &self,
        client: &reqwest::Client,
        query: &str,
        plan: &SearchPlan,
    ) -> Result<Vec<SearchHit>, SearchError> {
        // 商业 API 引擎排在默认免费源之前派发，避免默认开启的多个免费源占满出网名额
        // 并在达到目标结果数时提前取消，导致用户配置 Key 的付费引擎永远轮不到。
        let mut ordered = plan.engines.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|engine| !matches!(engine, SearchEngine::Api(_)));
        let mut pending = ordered
            .into_iter()
            .map(|engine| {
                let id = engine.id();
                let client = client.clone();
                async move { (id, engine.search(&client, query).await) }
            })
            .collect::<FuturesUnordered<_>>();
        let mut merged = HashMap::<String, SearchHit>::new();
        let mut failures = Vec::new();
        let mut successes = 0_usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match tokio::time::timeout_at(deadline, pending.next()).await {
                Ok(Some((engine_id, response))) => match response {
                    Ok(results) if !results.is_empty() => {
                        successes += 1;
                        tracing::debug!(
                            engine = engine_id,
                            results = results.len(),
                            "search engine completed"
                        );
                        merge(&mut merged, engine_id, results);
                        if successes >= 4 && merged.len() >= MAX_RESULTS * 2 {
                            tracing::debug!(
                                successes,
                                merged = merged.len(),
                                "stopping search fan-out early after reaching target results"
                            );
                            break;
                        }
                    }
                    Ok(_) => {
                        tracing::debug!(engine = engine_id, "search engine returned no results");
                        failures.push(engine_id.to_string());
                    }
                    Err(error) => {
                        tracing::warn!(engine = engine_id, %error, "search engine failed");
                        failures.push(engine_id.to_string());
                    }
                },
                Ok(None) => break,
                Err(_) => {
                    tracing::warn!(
                        successes,
                        merged = merged.len(),
                        "search fan-out reached 10s deadline; returning partial results"
                    );
                    failures.push("timeout".to_string());
                    break;
                }
            }
        }
        if merged.is_empty() {
            return Err(SearchError(format!(
                "no results from engines: {}",
                failures.join(", ")
            )));
        }
        let mut results = merged.into_values().collect::<Vec<_>>();
        results.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| left.url.cmp(&right.url))
        });
        results.truncate(MAX_RESULTS);
        Ok(results)
    }

    async fn client(&self) -> Result<reqwest::Client, SearchError> {
        match &self.client {
            SearchClient::Managed { store, client } => client
                .get_or_try_init(|| async {
                    crate::network::client(store)
                        .await
                        .map_err(|error| SearchError(format!("HTTP client failed: {error}")))
                })
                .await
                .cloned(),
            SearchClient::Direct(client) => Ok(client.clone()),
        }
    }
}

impl WebSearch {
    fn cached_results(&self, cache_key: &str) -> Option<Vec<SearchHit>> {
        let cache = self.cache.lock();
        let (at, hits) = cache.get(cache_key)?;
        (at.elapsed() < CACHE_TTL).then(|| hits.clone())
    }

    fn remember_results(&self, cache_key: &str, hits: &[SearchHit]) {
        let mut cache = self.cache.lock();
        if cache.len() >= CACHE_ENTRIES && !cache.contains_key(cache_key) {
            let oldest = cache
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                cache.remove(&oldest);
            }
        }
        cache.insert(cache_key.to_owned(), (Instant::now(), hits.to_vec()));
    }
}

/// Resolve the dispatch plan for a set of settings. Pure; no I/O, no network.
/// Exposed so callers (and tests) can verify strategy/eligibility without building a
/// `WebSearch`.
pub fn resolve_plan(settings: &WebSearchSettings) -> Result<SearchPlan, SearchError> {
    SearchPlan::from_settings(settings)
}

/// Plan engine ids for one saved settings value (convenience for tests/CLI).
pub fn resolve_plan_ids(settings: &WebSearchSettings) -> Result<Vec<String>, SearchError> {
    let plan = resolve_plan(settings)?;
    Ok(plan.ids().into_iter().map(str::to_owned).collect())
}

/// Build a catalog API engine pointed at `origin` (tests: loopback stub) with `key`.
/// Preserves any query template from the catalog URL when `origin` has no query string.
/// `id` must be one of the `api` rows in the catalog.
pub fn build_api_engine(id: &str, origin: &str, key: Option<&str>) -> Option<SearchEngine> {
    let config = catalog::api_config(id)?;
    Some(SearchEngine::Api(super::ApiEngine::from_config(
        &config,
        Some(origin),
        key,
    )))
}

/// Build a user-defined API engine pointed at `origin` (tests: loopback stub) with `key`.
pub fn build_custom_api_engine(
    provider: &CustomSearchProvider,
    origin: Option<&str>,
    key: Option<&str>,
) -> Result<SearchEngine, String> {
    Ok(SearchEngine::Api(super::ApiEngine::from_custom(
        provider, origin, key,
    )?))
}

impl Default for WebSearch {
    fn default() -> Self {
        Self::built_in()
    }
}

/// Run one real search with a single named provider (the settings panel's "Test"
/// button). The panel passes a fresh key when the user just typed one; otherwise the
/// stored key is used. Returns hits count + first title only — never echoes a key or a
/// provider error body.
pub async fn test_provider(
    store: &Store,
    id: &str,
    override_key: Option<&str>,
    custom_provider: Option<&CustomSearchProvider>,
) -> Result<(usize, Option<String>, u64), String> {
    let engine = if let Some(draft) = custom_provider {
        let normalized = draft.clone().normalized();
        normalized.validate().map_err(|error| error.to_string())?;
        let key = if normalized.accepts_key() {
            let override_trimmed = override_key
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_owned);
            match override_trimmed {
                Some(key) => Some(key),
                None => {
                    let settings = store
                        .web_search_settings()
                        .await
                        .map_err(|error| error.to_string())?;
                    settings
                        .custom_providers
                        .iter()
                        .find(|entry| entry.id == normalized.id)
                        .filter(|saved| {
                            let saved_origin =
                                url::Url::parse(&saved.url).ok().map(|url| url.origin());
                            let draft_origin = url::Url::parse(&normalized.url)
                                .ok()
                                .map(|url| url.origin());
                            saved_origin.is_some()
                                && saved_origin == draft_origin
                                && saved
                                    .auth_header
                                    .eq_ignore_ascii_case(&normalized.auth_header)
                        })
                        .and_then(|_| settings.key(&normalized.id).map(str::to_owned))
                }
            }
        } else {
            None
        };
        SearchEngine::Api(super::ApiEngine::from_custom(
            &normalized,
            None,
            key.as_deref(),
        )?)
    } else if let Some(entry) = catalog_entries().into_iter().find(|entry| entry.id == id) {
        if entry.auth == super::AuthKind::None {
            return Err(format!("{id} needs no API key and cannot be tested here"));
        }
        let stored = if entry.accepts_key {
            store
                .web_search_settings()
                .await
                .map_err(|error| error.to_string())?
                .key(entry.id)
                .map(str::to_owned)
        } else {
            None
        };
        let key = override_key
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .or(stored);
        catalog::engine(entry.id, key.as_deref())
            .ok_or_else(|| format!("unsupported engine: {id}"))?
    } else {
        let settings = store
            .web_search_settings()
            .await
            .map_err(|error| error.to_string())?;
        let custom = settings
            .custom_providers
            .iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| format!("unknown web search engine: {id}"))?;
        let key = if custom.accepts_key() {
            let override_trimmed = override_key
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_owned);
            override_trimmed.or_else(|| settings.key(&custom.id).map(str::to_owned))
        } else {
            None
        };
        SearchEngine::Api(super::ApiEngine::from_custom(custom, None, key.as_deref())?)
    };
    let client = crate::network::client(store)
        .await
        .map_err(|error| error.to_string())?;
    let started = Instant::now();
    let result =
        tokio::time::timeout(Duration::from_secs(12), engine.search(&client, "Wikipedia")).await;
    let elapsed = started.elapsed().as_millis() as u64;
    match result {
        Ok(Ok(hits)) => Ok((
            hits.len(),
            hits.first().map(|hit| hit.title.clone()),
            elapsed,
        )),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("request timed out after 12s".to_owned()),
    }
}

fn merge(merged: &mut HashMap<String, SearchHit>, engine: &str, results: Vec<SearchHit>) {
    for (rank, mut result) in results.into_iter().enumerate() {
        let score = 1.0 / (RRF_K + rank as f64 + 1.0);
        match merged.get_mut(&result.url) {
            Some(existing) => {
                // Reciprocal Rank Fusion sums one term per ranked list. One
                // engine listing a URL more than once is still one list, so
                // only its best rank counts; a later repeat contributes
                // nothing but its snippet.
                if !existing.engines.iter().any(|id| id == engine) {
                    existing.score += score;
                    existing.engines.push(engine.to_owned());
                }
                if result.chunk.len() > existing.chunk.len() {
                    existing.chunk = result.chunk;
                }
            }
            None => {
                result.score = score;
                merged.insert(result.url.clone(), result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(url: &str, engine: &'static str, chunk: &str) -> SearchHit {
        SearchHit::new("title", url, chunk, vec![engine])
    }

    fn rrf(rank: usize) -> f64 {
        1.0 / (RRF_K + rank as f64 + 1.0)
    }

    #[test]
    fn an_engine_that_lists_one_url_twice_contributes_a_single_rrf_term() {
        let mut merged = HashMap::new();
        merge(
            &mut merged,
            "duckduckgo",
            vec![
                hit("https://example.com/p", "duckduckgo", "short"),
                hit("https://example.com/p", "duckduckgo", "longer snippet"),
            ],
        );

        let entry = &merged["https://example.com/p"];
        assert_eq!(entry.engines, vec!["duckduckgo"]);
        assert_eq!(entry.score, rrf(0));
        assert_eq!(entry.chunk, "longer snippet");
    }

    #[test]
    fn two_engines_that_agree_on_a_url_still_sum_both_ranks() {
        let mut merged = HashMap::new();
        merge(
            &mut merged,
            "google",
            vec![hit("https://example.com/p", "google", "a")],
        );
        merge(
            &mut merged,
            "bing",
            vec![
                hit("https://example.com/other", "bing", "b"),
                hit("https://example.com/p", "bing", "c"),
            ],
        );

        let entry = &merged["https://example.com/p"];
        assert_eq!(entry.engines, vec!["google", "bing"]);
        assert_eq!(entry.score, rrf(0) + rrf(1));
    }

    #[test]
    fn agreement_between_engines_outranks_one_engine_repeating_itself() {
        let mut merged = HashMap::new();
        merge(
            &mut merged,
            "duckduckgo",
            vec![
                hit("https://example.com/repeated", "duckduckgo", "a"),
                hit("https://example.com/repeated", "duckduckgo", "b"),
                hit("https://example.com/agreed", "duckduckgo", "c"),
            ],
        );
        merge(
            &mut merged,
            "brave",
            vec![hit("https://example.com/agreed", "brave", "d")],
        );

        assert!(
            merged["https://example.com/agreed"].score
                > merged["https://example.com/repeated"].score
        );
    }

    /// 同 query 在 TTL 内不再出网:一批工具调用重复同一个查询时,23×N 个请求会退化成一次。
    #[tokio::test]
    async fn a_repeated_query_is_served_from_the_cache() {
        let stub = super::super::test_support::StubServer::fixed(
            axum::http::StatusCode::OK,
            "application/json",
            br#"{"items":[{"title":"Hit","url":"https://example.com/a","snippet":"s"}]}"#.to_vec(),
        )
        .await;
        let engine = super::super::JsonEngine::new(
            "stub",
            stub.url("/search?q={query}"),
            "/items",
            "/title",
            "/url",
            "/snippet",
            None,
        );
        let search = WebSearch::with_engines([engine]);
        // 缓存属于本次 WebSearch 实例；查询串仍保持唯一，便于断言命中次数。
        let query = format!("cache-probe-{}", std::process::id());

        let first = search.search(&query).await.unwrap();
        assert_eq!(stub.requests(), 1);

        let second = search.search(&query).await.unwrap();

        assert_eq!(second, first);
        assert_eq!(stub.requests(), 1, "TTL 内不该再次出网");
    }

    /// 过期的条目不再命中(直接测缓存函数,避免真的等 5 分钟)。
    #[test]
    fn an_expired_cache_entry_is_not_served() {
        let query = format!("expired-probe-{}", std::process::id());
        let search = WebSearch::with_engines(Vec::<SearchEngine>::new());
        search.remember_results(&query, &[hit("https://example.com/a", "stub", "a")]);
        assert!(search.cached_results(&query).is_some());

        search
            .cache
            .lock()
            .insert(query.clone(), (Instant::now() - CACHE_TTL, Vec::new()));

        assert!(search.cached_results(&query).is_none());
    }
}
