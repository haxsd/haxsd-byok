//! 调用记录页缓存的命中与失效：轮询不能用「同一页永远读旧数据」换性能。
use std::sync::atomic::Ordering;

use super::{CallPageQuery, Store};
use crate::model::{CallClient, CallPurpose, NewLlmCall, ProviderType};

async fn temp_store() -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().expect("tempdir");
    let store = Store::connect(&format!(
        "sqlite://{}",
        directory.path().join("test.db").display()
    ))
    .await
    .expect("connect");
    (directory, store)
}

fn new_call(call_id: &str) -> NewLlmCall {
    NewLlmCall {
        purpose: CallPurpose::Chat,
        client_source: CallClient::Cursor,
        call_id: call_id.into(),
        run_id: format!("run-{call_id}"),
        conversation_id: format!("conv-{call_id}"),
        provider_call_index: 0,
        model_hash: "model-a".into(),
        provider_type: ProviderType::Plugin,
        provider_url: "plugin://test".into(),
        request_type: ProviderType::Plugin,
        request_url: "plugin://test".into(),
        model_id: "model-a-id".into(),
        display_name: "model-a display".into(),
        reasoning_effort: None,
        fast: false,
        message_count: 1,
        tool_count: 0,
        detailed: false,
    }
}

fn query() -> CallPageQuery {
    CallPageQuery {
        limit: 50,
        ..CallPageQuery::default()
    }
}

/// 同一份数据、同一个查询：第二次必须命中缓存，且结果逐字段一致。
#[tokio::test]
async fn the_same_query_hits_the_page_cache() {
    let (_directory, store) = temp_store().await;
    store.start_llm_call(&new_call("llm-1")).await.unwrap();

    let first = store.query_calls_page(&query()).await.unwrap();
    let cached = store.calls_cache.page.read().is_some();
    assert!(cached, "首次查询必须把结果写回缓存");

    let second = store.query_calls_page(&query()).await.unwrap();
    assert_eq!(first.total, second.total);
    assert_eq!(first.summary, second.summary);
    assert_eq!(
        first
            .items
            .iter()
            .map(|entry| format!("{entry:?}"))
            .collect::<Vec<_>>(),
        second
            .items
            .iter()
            .map(|entry| format!("{entry:?}"))
            .collect::<Vec<_>>()
    );
}

/// 不同查询条件不能互相顶替。
#[tokio::test]
async fn a_different_query_does_not_reuse_the_cached_page() {
    let (_directory, store) = temp_store().await;
    store.start_llm_call(&new_call("llm-1")).await.unwrap();
    let all = store.query_calls_page(&query()).await.unwrap();
    assert_eq!(all.total, 1);

    let filtered = store
        .query_calls_page(&CallPageQuery {
            status: Some("failed".into()),
            ..query()
        })
        .await
        .unwrap();
    assert_eq!(filtered.total, 0, "缓存不能被另一个筛选条件复用");

    let degraded = store
        .query_calls_page(&CallPageQuery {
            degraded_only: true,
            ..query()
        })
        .await
        .unwrap();
    assert_eq!(degraded.total, 0, "degraded_only 切换必须区分缓存");
}

/// 写一次调用就让缓存失效：下一轮轮询必须看到新行。
#[tokio::test]
async fn starting_a_call_invalidates_the_cached_page() {
    let (_directory, store) = temp_store().await;
    let before = store.query_calls_page(&query()).await.unwrap();
    assert_eq!(before.total, 0);

    store.start_llm_call(&new_call("llm-1")).await.unwrap();
    let after = store.query_calls_page(&query()).await.unwrap();
    assert_eq!(after.total, 1, "写入之后缓存必须失效");
}

/// 结束一条调用同样要失效：状态与耗时都变了，列表必须跟着变。
#[tokio::test]
async fn finishing_a_call_invalidates_the_cached_page() {
    let (_directory, store) = temp_store().await;
    store.start_llm_call(&new_call("llm-1")).await.unwrap();
    let running = store.query_calls_page(&query()).await.unwrap();
    assert_eq!(running.summary.completed, 0);

    store
        .finish_llm_call("llm-1", "completed", None, 120, None, None)
        .await
        .unwrap();
    let finished = store.query_calls_page(&query()).await.unwrap();
    assert_eq!(finished.summary.completed, 1, "结束之后缓存必须失效");
}

/// 清空历史之后不能还显示旧数据。
#[tokio::test]
async fn clearing_history_invalidates_the_cached_page() {
    let (_directory, store) = temp_store().await;
    store.start_llm_call(&new_call("llm-1")).await.unwrap();
    let before = store.query_calls_page(&query()).await.unwrap();
    assert_eq!(before.total, 1);

    store.clear_call_history().await.unwrap();
    let after = store.query_calls_page(&query()).await.unwrap();
    assert_eq!(after.total, 0, "清空之后缓存必须失效");
}

/// 版本号只增不减，`bump` 是缓存失效的唯一入口。
#[tokio::test]
async fn the_cache_is_shared_across_clones() {
    let (_directory, store) = temp_store().await;
    let clone = store.clone();
    let revision = store.calls_cache.revision.load(Ordering::Acquire);
    clone.bump_calls_revision();
    assert_eq!(
        store.calls_cache.revision.load(Ordering::Acquire),
        revision + 1,
        "克隆体必须共享同一份缓存"
    );
}

/// 翻页（只改 offset/limit）必须复用已缓存的聚合统计；筛选条件或数据版本变化才刷新。
#[tokio::test]
async fn pagination_reuses_cached_summary_and_filter_change_refreshes_it() {
    let (_directory, store) = temp_store().await;
    store.start_llm_call(&new_call("llm-1")).await.unwrap();
    store.start_llm_call(&new_call("llm-2")).await.unwrap();

    let first_page = store
        .query_calls_page(&CallPageQuery {
            limit: 1,
            offset: 0,
            ..CallPageQuery::default()
        })
        .await
        .unwrap();
    let cached_summary = store.calls_cache.summary.read().as_ref().map(|cached| {
        (
            cached.watermark,
            cached.filter.clone(),
            cached.summary.clone(),
        )
    });
    let (watermark, filter, summary_after_first) =
        cached_summary.expect("首次查询必须写入 summary 缓存");
    assert_eq!(summary_after_first.calls, 2);
    {
        let mut cached = store.calls_cache.summary.write();
        cached.as_mut().expect("summary cache exists").summary.calls = 999;
    }

    let second_page = store
        .query_calls_page(&CallPageQuery {
            limit: 1,
            offset: 1,
            ..CallPageQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(first_page.total, 2);
    assert_eq!(
        second_page.total, 999,
        "翻页必须直接复用缓存 summary（哨兵值）而不是重算"
    );
    assert_eq!(second_page.summary.calls, 999);
    {
        let cached = store.calls_cache.summary.read();
        let cached = cached.as_ref().expect("翻页后 summary 缓存仍应存在");
        assert_eq!(cached.watermark, watermark);
        assert_eq!(cached.filter, filter, "翻页不应刷新或替换 summary 缓存");
    }

    let filtered = store
        .query_calls_page(&CallPageQuery {
            limit: 1,
            offset: 0,
            status: Some("completed".into()),
            ..CallPageQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(filtered.total, 0);
    assert_eq!(
        filtered.summary.calls, 0,
        "筛选条件变化后必须重算真实 summary"
    );
    assert_ne!(
        store.calls_cache.summary.read().as_ref().unwrap().filter,
        filter,
        "筛选条件变化后 summary 缓存必须刷新"
    );

    store.start_llm_call(&new_call("llm-3")).await.unwrap();
    let refreshed = store
        .query_calls_page(&CallPageQuery {
            limit: 1,
            offset: 0,
            ..CallPageQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(refreshed.total, 3, "写入新调用后 summary 缓存必须失效");
}
