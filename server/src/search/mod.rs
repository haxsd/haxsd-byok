//! Exposes provider-independent search capabilities.
mod cache;
mod catalog;
mod engine;
mod federation;
mod fetch;
mod outbound;
mod search_provider;
#[cfg(test)]
mod test_support;

pub use cache::{WebCache, WebCacheEntry};
pub(crate) use catalog::default_enabled_ids;
pub use catalog::{api_config, engines, entries as catalog_entries, CatalogEntry};
pub use engine::{
    ApiBody, ApiConfig, ApiEngine, AuthKind, HtmlEngine, JsonEngine, SearchEngine, SearchHit,
};
pub use federation::{
    build_api_engine, build_custom_api_engine, resolve_plan, resolve_plan_ids, test_provider,
    SearchError, WebSearch,
};
pub use fetch::{FetchError, FetchedPage, WebFetch};
pub(crate) use search_provider::{execute as execute_semble, warm_workspace_repositories};
