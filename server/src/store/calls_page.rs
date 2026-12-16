//! 调用记录的服务端筛选、分页与聚合。
//!
//! 前端以前只拉最新 200 条再在本地筛：历史越积越多时，「按客户端筛选」「成功率」都只是
//! 那一批数字的结论，而且搜索永远搜不到更早的调用。这里把筛选、分页、聚合都放到 SQL：
//! 一次请求返回当页记录、全匹配集的统计与模型下拉项。
//!
//! 两张来源表——本地 BYOK 调用（`llm_calls`）与官方路由追踪（`cursor_run_traces`）——
//! 先投影成同一组轻量列，再统一筛选、排序、分页；选定页的 id 回到原表取完整行，避免把
//! 两个结构完全不同的类型塞进同一条 SELECT。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::RwLock;
use serde::Serialize;
use sqlx::{QueryBuilder, Row, Sqlite};

use crate::{
    model::{CursorRunTraceSummary, LlmCallSummary},
    Result,
};

use super::{
    cursor_traces::{trace_from_row, TRACE_COLUMNS},
    llm_calls::{summary_from_row, CALL_COLUMNS},
    Store,
};

/// 一页最多多少条：再大前端一次渲染就会掉帧，而且响应体里都是完整调用记录。
pub const CALL_PAGE_MAX_LIMIT: i64 = 200;
/// 默认每页条数。
pub const CALL_PAGE_DEFAULT_LIMIT: i64 = 50;
/// 搜索词上限：防止把整段粘贴内容当 LIKE 模式打进来。
const MAX_QUERY_CHARS: usize = 200;

/// 调用记录的分页与筛选条件；字段语义与前端筛选控件一一对应。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallPageQuery {
    /// 每页条数，`1..=CALL_PAGE_MAX_LIMIT`。
    pub limit: i64,
    pub offset: i64,
    /// 客户端来源，如 `cursor` / `devin`；官方追踪只有 `cursor` 一种。
    pub client: Option<String>,
    /// `completed` / `failed` / `other`。
    pub status: Option<String>,
    /// `byok` 只查本地调用，`official` 只查官方追踪，缺省为两者合并。
    pub route: Option<String>,
    /// 模型键：本地是 `model_hash ?? model_id`，官方是 `model_id`。
    pub model: Option<String>,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    /// 自由搜索：模型、调用 ID、会话 ID、状态。
    pub q: Option<String>,
    /// 仅返回发生静默降级的本地调用（官方追踪无降级字段）。
    pub degraded_only: bool,
}

impl CallPageQuery {
    /// 把缺失或越界的 `limit` 收敛成可用值；`0` 表示调用方没指定。
    pub fn normalized(mut self) -> Self {
        if self.limit <= 0 {
            self.limit = CALL_PAGE_DEFAULT_LIMIT;
        }
        self.limit = self.limit.clamp(1, CALL_PAGE_MAX_LIMIT);
        self.offset = self.offset.max(0);
        self
    }

    fn includes_byok(&self) -> bool {
        self.route.as_deref() != Some("official")
    }

    fn includes_official(&self) -> bool {
        if self.degraded_only {
            return false;
        }
        // 官方追踪只属于 Cursor：`route=official&client=devin` 必须是空页，不能回退成全部官方记录。
        if self.route.as_deref() == Some("byok") {
            return false;
        }
        self.client
            .as_deref()
            .is_none_or(|client| client == "cursor")
    }

    fn search_term(&self) -> Option<String> {
        let term = self.q.as_deref()?.trim().to_lowercase();
        if term.is_empty() {
            return None;
        }
        Some(term.chars().take(MAX_QUERY_CHARS).collect())
    }
}

/// 全匹配集的统计，随每页一起返回：翻到第几页，数字都是同一份口径。
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CallPageSummary {
    pub calls: i64,
    pub completed: i64,
    pub average_duration_ms: Option<f64>,
    pub average_ttfb_ms: Option<f64>,
    pub total_tokens: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CallModelOption {
    pub value: String,
    pub label: String,
}

/// 当页的一条记录：来源不同，完整行也不同。
///
/// 两个分支的行都很重（本地调用八百多字节、官方追踪两百多字节），都装箱存储：这个枚举
/// 只用来按页序携带记录，本来就会被立即拆开放进响应。
#[derive(Clone, Debug)]
pub enum CallPageEntry {
    Llm(Box<LlmCallSummary>),
    Official(Box<CursorRunTraceSummary>),
}

#[derive(Clone, Debug)]
pub struct StoreCallPage {
    pub items: Vec<CallPageEntry>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
    pub summary: CallPageSummary,
    pub models: Vec<CallModelOption>,
}

fn llm_projection() -> String {
    // 官方追踪没有 `total_tokens`，用 NULL 对齐；`duration_ms`/`ttfb_ms` 也由两列相减算出。
    "SELECT 'llm' AS kind, call_id AS id, created_at_ms, status,
            duration_ms, ttfb_ms, total_tokens,
            COALESCE(model_hash, model_id) AS model_key,
            COALESCE(NULLIF(display_name, ''), model_id) AS model_label,
            display_name, model_id, call_id, conversation_id
       FROM llm_calls"
        .to_owned()
}

fn official_projection() -> String {
    "SELECT 'official' AS kind, request_id AS id, received_at_ms AS created_at_ms, status,
            CASE WHEN finished_at_ms IS NOT NULL
                 THEN MAX(0, finished_at_ms - received_at_ms) END AS duration_ms,
            CASE WHEN first_response_at_ms IS NOT NULL
                 THEN MAX(0, first_response_at_ms - received_at_ms) END AS ttfb_ms,
            NULL AS total_tokens,
            COALESCE(model_id, 'Cursor') AS model_key,
            COALESCE(model_id, 'Cursor') AS model_label,
            COALESCE(model_id, 'Cursor') AS display_name,
            COALESCE(model_id, 'Cursor') AS model_id,
            'cursor:' || request_id AS call_id,
            COALESCE(conversation_id, request_id) AS conversation_id
       FROM cursor_run_traces
      WHERE route = 'cursor_official'"
        .to_owned()
}

/// 把筛选条件当作 SQL 片段叠加，所有取值都走参数绑定。
fn push_filters(builder: &mut QueryBuilder<'_, Sqlite>, query: &CallPageQuery) {
    if let Some(status) = query.status.as_deref() {
        match status {
            "completed" => {
                builder.push(" AND status = 'completed'");
            }
            "failed" => {
                builder.push(" AND status IN ('failed', 'error')");
            }
            "other" => {
                builder.push(" AND status NOT IN ('completed', 'failed', 'error')");
            }
            _ => {}
        }
    }
    if let Some(model) = query.model.as_deref().filter(|value| !value.is_empty()) {
        builder
            .push(" AND model_key = ")
            .push_bind(model.to_owned());
    }
    if let Some(from) = query.from_ms {
        builder.push(" AND created_at_ms >= ").push_bind(from);
    }
    if let Some(to) = query.to_ms {
        builder.push(" AND created_at_ms <= ").push_bind(to);
    }
    if let Some(term) = query.search_term() {
        // `%`/`_`/`\` 在 LIKE 里是元字符：用户搜 `100%` 不该变成通配。
        let escaped = term
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        builder
            .push(" AND (LOWER(display_name) LIKE ")
            .push_bind(pattern.clone())
            .push(" ESCAPE '\\' OR LOWER(model_id) LIKE ")
            .push_bind(pattern.clone())
            .push(" ESCAPE '\\' OR LOWER(call_id) LIKE ")
            .push_bind(pattern.clone())
            .push(" ESCAPE '\\' OR LOWER(conversation_id) LIKE ")
            .push_bind(pattern.clone())
            .push(" ESCAPE '\\' OR LOWER(status) LIKE ")
            .push_bind(pattern)
            .push(" ESCAPE '\\')");
    }
}

fn push_sources(builder: &mut QueryBuilder<'_, Sqlite>, query: &CallPageQuery) {
    builder.push(
        "SELECT kind, id, created_at_ms, status, duration_ms, ttfb_ms, total_tokens, model_key, model_label FROM (",
    );
    // 官方追踪没有 `client_source` 列：客户端条件在这里先落到各来源自己的 WHERE 上。
    let mut first = true;
    if query.includes_byok() {
        builder.push(llm_projection());
        let client = query.client.as_deref().filter(|value| !value.is_empty());
        if client.is_some() || query.degraded_only {
            let mut has_clause = false;
            if let Some(client) = client {
                builder
                    .push(" WHERE client_source = ")
                    .push_bind(client.to_owned());
                has_clause = true;
            }
            if query.degraded_only {
                builder.push(if has_clause { " AND (" } else { " WHERE (" });
                builder.push(
                    "TRIM(COALESCE(thinking_degraded, '')) <> '' OR effort_fallback_retries > 0 OR max_tokens_fallback <> 0)",
                );
            }
        }
        first = false;
    }
    if query.includes_official() {
        if !first {
            builder.push(" UNION ALL ");
        }
        builder.push(official_projection());
    }
    builder.push(") AS calls");
    builder.push(" WHERE 1 = 1");
    push_filters(builder, query);
}

/// 数据此刻的版本：一次写入递增的序号，加上两张来源表的当前最大 `rowid`。
///
/// 只靠序号不够：外部连接、导入或直接写表不会经过本进程的写入路径。只靠 `rowid`
/// 也不够：`rowid` 能被复用，且更新已有行不会改变最大值。两者一起才能同时覆盖
/// 「新增」「更新」与「绕过 Store 的写入」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CallsWatermark {
    revision: u64,
    llm_max_rowid: i64,
    trace_max_rowid: i64,
}

/// 影响聚合统计结果的筛选条件（排除 `limit`/`offset` 这类纯分页参数）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallPageFilterKey {
    client: Option<String>,
    status: Option<String>,
    route: Option<String>,
    model: Option<String>,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    /// 归一化后的搜索词（已 trim 并转小写），按实际 SQL 语义比较。
    search_term: Option<String>,
    degraded_only: bool,
}

impl CallPageFilterKey {
    fn from_query(query: &CallPageQuery) -> Self {
        Self {
            client: query.client.clone(),
            status: query.status.clone(),
            route: query.route.clone(),
            model: query.model.clone(),
            from_ms: query.from_ms,
            to_ms: query.to_ms,
            search_term: query.search_term(),
            degraded_only: query.degraded_only,
        }
    }
}

/// 调用记录页的缓存。任何一次写入都用 [`Self::bump`] 抬高版本号。
#[derive(Default)]
pub(crate) struct CallsPageCache {
    revision: AtomicU64,
    /// 模型下拉项：它不受筛选影响，但对两张表的新增/删除敏感。
    models: RwLock<Option<CachedModels>>,
    /// 聚合统计：同一份数据版本 + 同一组筛选条件（忽略分页参数）时直接复用。
    summary: RwLock<Option<CachedSummary>>,
    /// 上一页结果：同一个筛选条件 + 同一份数据版本时直接返回，不重算统计。
    page: RwLock<Option<CachedPage>>,
}

struct CachedModels {
    watermark: CallsWatermark,
    models: Vec<CallModelOption>,
}

struct CachedSummary {
    watermark: CallsWatermark,
    filter: CallPageFilterKey,
    summary: CallPageSummary,
}

struct CachedPage {
    watermark: CallsWatermark,
    query: CallPageQuery,
    page: StoreCallPage,
}

impl CallsPageCache {
    pub(crate) fn bump(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }
}

impl Store {
    /// 当前数据版本：先在内存里取一次版本号，再读两张表的 `rowid` 上界。
    ///
    /// 读 `rowid` 必须在取版本号**之后**再读一次版本号比对：中间发生过写入就放弃
    /// 这次水位，避免把「旧行数 + 新版本」拼成一份不存在的数据形状。
    async fn calls_watermark(&self) -> Result<CallsWatermark> {
        loop {
            let revision = self.calls_cache.revision.load(Ordering::Acquire);
            let row = sqlx::query(
                "SELECT COALESCE(MAX(rowid), 0) AS llm,
                        (SELECT COALESCE(MAX(rowid), 0) FROM cursor_run_traces) AS trace
                   FROM llm_calls",
            )
            .fetch_one(&self.pool)
            .await?;
            if self.calls_cache.revision.load(Ordering::Acquire) != revision {
                continue;
            }
            return Ok(CallsWatermark {
                revision,
                llm_max_rowid: row.try_get("llm")?,
                trace_max_rowid: row.try_get("trace")?,
            });
        }
    }

    /// 模型下拉项：同一水位下只算一次。
    async fn calls_page_models_cached(
        &self,
        watermark: CallsWatermark,
    ) -> Result<Vec<CallModelOption>> {
        if let Some(cached) = self.calls_cache.models.read().as_ref() {
            if cached.watermark == watermark {
                return Ok(cached.models.clone());
            }
        }
        let models = self.calls_page_models().await?;
        // 计算期间又写过：这份结果不对应任何真实版本，不缓存（但仍然可用）。
        if self.calls_cache.revision.load(Ordering::Acquire) == watermark.revision {
            *self.calls_cache.models.write() = Some(CachedModels {
                watermark,
                models: models.clone(),
            });
        }
        Ok(models)
    }

    /// 聚合统计缓存：翻页（只改 `limit`/`offset`）不会重算聚合；筛选或数据版本变了才刷新。
    async fn calls_page_summary_cached(
        &self,
        watermark: CallsWatermark,
        query: &CallPageQuery,
    ) -> Result<CallPageSummary> {
        let filter = CallPageFilterKey::from_query(query);
        if let Some(cached) = self.calls_cache.summary.read().as_ref() {
            if cached.watermark == watermark && cached.filter == filter {
                return Ok(cached.summary.clone());
            }
        }
        let summary = self.calls_page_summary(query).await?;
        // 计算期间又写过：这份结果不对应任何真实版本，不缓存（但仍然可用）。
        if self.calls_cache.revision.load(Ordering::Acquire) == watermark.revision {
            *self.calls_cache.summary.write() = Some(CachedSummary {
                watermark,
                filter,
                summary: summary.clone(),
            });
        }
        Ok(summary)
    }
}

impl Store {
    pub async fn query_calls_page(&self, query: &CallPageQuery) -> Result<StoreCallPage> {
        let query = query.clone().normalized();
        let watermark = self.calls_watermark().await?;
        {
            let cached = self.calls_cache.page.read();
            if let Some(cached) = cached
                .as_ref()
                .filter(|cached| cached.watermark == watermark && cached.query == query)
            {
                return Ok(cached.page.clone());
            }
        }
        // 两个来源都被筛掉（`route=official&client=devin`）时不能拼出一条空的 FROM 子句。
        if !query.includes_byok() && !query.includes_official() {
            return Ok(StoreCallPage {
                items: Vec::new(),
                total: 0,
                limit: query.limit,
                offset: query.offset,
                summary: CallPageSummary::default(),
                // 下拉项与两个来源是否有交集无关：页空不代表没有可选模型。
                models: self.calls_page_models_cached(watermark).await?,
            });
        }
        let (summary, models, ids) = tokio::try_join!(
            self.calls_page_summary_cached(watermark, &query),
            self.calls_page_models_cached(watermark),
            self.calls_page_ids(&query),
        )?;
        let items = self.calls_page_items(&ids).await?;
        let page = StoreCallPage {
            items,
            total: summary.calls,
            limit: query.limit,
            offset: query.offset,
            summary,
            models,
        };
        // 计算期间又写过：这页数据已经不代表当前版本，不缓存。
        if self.calls_cache.revision.load(Ordering::Acquire) == watermark.revision {
            *self.calls_cache.page.write() = Some(CachedPage {
                watermark,
                query,
                page: page.clone(),
            });
        }
        Ok(page)
    }

    async fn calls_page_summary(&self, query: &CallPageQuery) -> Result<CallPageSummary> {
        let mut builder: QueryBuilder<'_, Sqlite> = QueryBuilder::new(
            "SELECT COUNT(*) AS calls,
                    COALESCE(SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END), 0) AS completed,
                    AVG(duration_ms) AS average_duration_ms,
                    AVG(ttfb_ms) AS average_ttfb_ms,
                    COALESCE(SUM(COALESCE(total_tokens, 0)), 0) AS total_tokens
               FROM (",
        );
        push_sources(&mut builder, query);
        builder.push(") AS filtered");
        let row = builder.build().fetch_one(&self.pool).await?;
        Ok(CallPageSummary {
            calls: row.try_get("calls")?,
            completed: row.try_get("completed")?,
            average_duration_ms: row.try_get("average_duration_ms")?,
            average_ttfb_ms: row.try_get("average_ttfb_ms")?,
            total_tokens: row.try_get("total_tokens")?,
        })
    }

    /// 模型下拉项**完全不受筛选影响**：选了一个筛选后别的选项不能从下拉里消失。
    ///
    /// 早先只放过 `model` 自身，其余的筛选照样叠加；结果选定客户端后，下拉里只剩这个
    /// 客户端当页出现过的模型，选中值一旦不在其中就被前端静默改回全部。
    async fn calls_page_models(&self) -> Result<Vec<CallModelOption>> {
        let mut builder: QueryBuilder<'_, Sqlite> = QueryBuilder::new(
            "SELECT model_key AS value, model_label AS label, MAX(created_at_ms) AS latest FROM (",
        );
        push_sources(&mut builder, &CallPageQuery::default());
        // SQLite 允许在 GROUP BY 查询里取 `MAX()` 同行其他裸列：label 就是该模型最新一条的可读名。
        builder.push(" ) AS all_calls GROUP BY model_key ORDER BY latest DESC LIMIT 200");
        let rows = builder.build().fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                Ok(CallModelOption {
                    value: row.try_get("value")?,
                    label: row.try_get("label")?,
                })
            })
            .collect()
    }

    async fn calls_page_ids(&self, query: &CallPageQuery) -> Result<Vec<(String, String)>> {
        let mut builder: QueryBuilder<'_, Sqlite> =
            QueryBuilder::new("SELECT kind, id, created_at_ms FROM (");
        push_sources(&mut builder, query);
        builder
            .push(") AS filtered ORDER BY created_at_ms DESC, id DESC LIMIT ")
            .push_bind(query.limit)
            .push(" OFFSET ")
            .push_bind(query.offset);
        let rows = builder.build().fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get::<String, _>("kind")?,
                    row.try_get::<String, _>("id")?,
                ))
            })
            .collect()
    }

    /// 按 id 批量取完整行，再按分页顺序重排：两条 SELECT 的顺序都不保证等于 `IN` 的顺序。
    async fn calls_page_items(&self, ids: &[(String, String)]) -> Result<Vec<CallPageEntry>> {
        let llm_ids = ids
            .iter()
            .filter(|(kind, _)| kind == "llm")
            .map(|(_, id)| id.clone())
            .collect::<Vec<_>>();
        let official_ids = ids
            .iter()
            .filter(|(kind, _)| kind == "official")
            .map(|(_, id)| id.clone())
            .collect::<Vec<_>>();

        let mut llm = HashMap::new();
        if !llm_ids.is_empty() {
            let mut builder: QueryBuilder<'_, Sqlite> = QueryBuilder::new(format!(
                "SELECT {CALL_COLUMNS} FROM llm_calls WHERE call_id IN ("
            ));
            let mut separated = builder.separated(", ");
            for id in &llm_ids {
                separated.push_bind(id.clone());
            }
            separated.push_unseparated(")");
            for row in builder.build().fetch_all(&self.pool).await? {
                let call = summary_from_row(row)?;
                llm.insert(call.call_id.clone(), call);
            }
        }

        let mut official = HashMap::new();
        if !official_ids.is_empty() {
            let mut builder: QueryBuilder<'_, Sqlite> = QueryBuilder::new(format!(
                "SELECT {TRACE_COLUMNS} FROM cursor_run_traces WHERE request_id IN ("
            ));
            let mut separated = builder.separated(", ");
            for id in &official_ids {
                separated.push_bind(id.clone());
            }
            separated.push_unseparated(")");
            for row in builder.build().fetch_all(&self.pool).await? {
                let trace = trace_from_row(row)?;
                official.insert(trace.request_id.clone(), trace);
            }
        }

        Ok(ids
            .iter()
            .filter_map(|(kind, id)| match kind.as_str() {
                "llm" => llm
                    .remove(id)
                    .map(|call| CallPageEntry::Llm(Box::new(call))),
                _ => official
                    .remove(id)
                    .map(|trace| CallPageEntry::Official(Box::new(trace))),
            })
            .collect())
    }
}

#[cfg(test)]
#[path = "calls_page_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "calls_page_cache_tests.rs"]
mod cache_tests;
