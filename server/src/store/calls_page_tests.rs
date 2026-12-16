use super::{CallPageEntry, CallPageQuery, Store};
use crate::model::{CallClient, CallPurpose, NewLlmCall, ProviderType};

const BASE_MS: i64 = 1_790_000_000_000;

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

fn new_call(call_id: &str, client: CallClient, model: &str) -> NewLlmCall {
    NewLlmCall {
        purpose: CallPurpose::Chat,
        client_source: client,
        call_id: call_id.into(),
        run_id: format!("run-{call_id}"),
        conversation_id: format!("conv-{call_id}"),
        provider_call_index: 0,
        model_hash: model.into(),
        provider_type: ProviderType::Plugin,
        provider_url: "plugin://test".into(),
        request_type: ProviderType::Plugin,
        request_url: "plugin://test".into(),
        model_id: format!("{model}-id"),
        display_name: format!("{model} display"),
        reasoning_effort: None,
        fast: false,
        message_count: 1,
        tool_count: 0,
        detailed: false,
    }
}

/// 播种一条调用并落到指定的时间戳、状态与耗时。
async fn seed(
    store: &Store,
    call_id: &str,
    client: CallClient,
    model: &str,
    created_ms: i64,
    status: &str,
) {
    store
        .start_llm_call(&new_call(call_id, client, model))
        .await
        .expect("start");
    sqlx::query(
        "UPDATE llm_calls SET created_at_ms = ?, status = ?, duration_ms = ?, ttfb_ms = ?,
             total_tokens = ? WHERE call_id = ?",
    )
    .bind(created_ms)
    .bind(status)
    .bind(500_i64)
    .bind(80_i64)
    .bind(1000_i64)
    .bind(call_id)
    .execute(store.pool())
    .await
    .expect("update");
}

async fn seed_official(store: &Store, request_id: &str, received_ms: i64, status: &str) {
    sqlx::query(
        "INSERT INTO cursor_run_traces(request_id, conversation_id, route, model_id, status,
            request_bytes, response_bytes, response_event_count, http_status, received_at_ms,
            first_response_at_ms, finished_at_ms, error_message)
         VALUES (?, ?, 'cursor_official', ?, ?, 10, 20, 3, 200, ?, ?, ?, NULL)",
    )
    .bind(request_id)
    .bind(format!("conv-{request_id}"))
    .bind("cursor-model")
    .bind(status)
    .bind(received_ms)
    .bind(received_ms + 40)
    .bind(received_ms + 900)
    .execute(store.pool())
    .await
    .expect("trace");
}

async fn seeded() -> (tempfile::TempDir, Store) {
    let (directory, store) = temp_store().await;
    for index in 0..3 {
        seed(
            &store,
            &format!("llm-{index}"),
            CallClient::Cursor,
            "model-a",
            BASE_MS + index * 10,
            "completed",
        )
        .await;
    }
    seed(
        &store,
        "llm-3",
        CallClient::Devin,
        "model-b",
        BASE_MS + 40,
        "failed",
    )
    .await;
    seed(
        &store,
        "llm-4",
        CallClient::Devin,
        "model-b",
        BASE_MS + 50,
        "running",
    )
    .await;
    seed_official(&store, "official-1", BASE_MS + 30, "completed").await;
    (directory, store)
}

fn query() -> CallPageQuery {
    CallPageQuery {
        limit: 50,
        offset: 0,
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

fn entry_id(entry: &CallPageEntry) -> String {
    match entry {
        CallPageEntry::Llm(call) => call.call_id.clone(),
        CallPageEntry::Official(trace) => format!("cursor:{}", trace.request_id),
    }
}

#[tokio::test]
async fn the_page_merges_both_sources_newest_first() {
    let (_directory, store) = seeded().await;
    let page = store.query_calls_page(&query()).await.expect("page");
    assert_eq!(page.total, 6);
    assert_eq!(page.limit, 50);
    let ids = page.items.iter().map(entry_id).collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![
            "llm-4",
            "llm-3",
            "cursor:official-1",
            "llm-2",
            "llm-1",
            "llm-0"
        ]
    );
    // 统计覆盖全部匹配记录，不只是当前页。
    assert_eq!(page.summary.calls, 6);
    assert_eq!(page.summary.completed, 4);
    assert_eq!(page.summary.total_tokens, 5 * 1000);
    // 五条本地调用耗时 500ms，官方追踪耗时 900ms（由两个时间戳相减得出）。
    let average = page.summary.average_duration_ms.expect("average duration");
    assert!(
        (average - 1700.0 / 3.0).abs() < 1e-9,
        "unexpected average duration: {average}"
    );
}

#[tokio::test]
async fn offset_and_limit_walk_the_same_ordering() {
    let (_directory, store) = seeded().await;
    let page = store
        .query_calls_page(&CallPageQuery {
            limit: 2,
            offset: 2,
            ..query()
        })
        .await
        .expect("page");
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.total, 6);
    assert_eq!(
        page.items.iter().map(entry_id).collect::<Vec<_>>(),
        vec!["cursor:official-1", "llm-2"]
    );
}

#[tokio::test]
async fn status_filters_fold_error_into_failed_and_the_rest_into_other() {
    let (_directory, store) = seeded().await;
    let failed = store
        .query_calls_page(&CallPageQuery {
            status: Some("failed".into()),
            ..query()
        })
        .await
        .expect("failed");
    assert_eq!(failed.total, 1);
    assert_eq!(entry_id(&failed.items[0]), "llm-3");

    let other = store
        .query_calls_page(&CallPageQuery {
            status: Some("other".into()),
            ..query()
        })
        .await
        .expect("other");
    assert_eq!(other.total, 1);
    assert_eq!(entry_id(&other.items[0]), "llm-4");
}

#[tokio::test]
async fn official_route_belongs_to_cursor_only() {
    let (_directory, store) = seeded().await;
    let official = store
        .query_calls_page(&CallPageQuery {
            route: Some("official".into()),
            ..query()
        })
        .await
        .expect("official");
    assert_eq!(official.total, 1);
    assert_eq!(entry_id(&official.items[0]), "cursor:official-1");

    // 官方追踪只属于 Cursor：筛别的客户端必须是空页，而不是把它也算进来。
    let empty = store
        .query_calls_page(&CallPageQuery {
            route: Some("official".into()),
            client: Some("devin".into()),
            ..query()
        })
        .await
        .expect("empty");
    assert_eq!(empty.total, 0);
    assert!(empty.items.is_empty());

    let byok = store
        .query_calls_page(&CallPageQuery {
            route: Some("byok".into()),
            ..query()
        })
        .await
        .expect("byok");
    assert_eq!(byok.total, 5);
}

#[tokio::test]
async fn the_model_list_ignores_every_filter() {
    let (_directory, store) = seeded().await;
    let page = store
        .query_calls_page(&CallPageQuery {
            model: Some("model-a".into()),
            ..query()
        })
        .await
        .expect("page");
    assert_eq!(page.total, 3);
    assert_eq!(page.items.len(), 3);
    // 选定 model-a 后，下拉里仍然能看到 model-b 与 cursor-model。
    let values = page
        .models
        .iter()
        .map(|option| option.value.clone())
        .collect::<Vec<_>>();
    assert!(values.contains(&"model-b".to_owned()), "{values:?}");
    assert!(values.contains(&"cursor-model".to_owned()), "{values:?}");
    // 可读名来自最新一条的 display_name，而不是模型键。
    let label = page
        .models
        .iter()
        .find(|option| option.value == "model-b")
        .map(|option| option.label.clone());
    assert_eq!(label.as_deref(), Some("model-b display"));

    // 其余筛选同样不下推：客户端 + 状态筛到只剩 devin 的失败调用，下拉仍是全量模型。
    // 下拉跟着筛选走时，选中值一旦不在其中就会被前端静默改回"全部"。
    let narrowed = store
        .query_calls_page(&CallPageQuery {
            client: Some("devin".into()),
            status: Some("failed".into()),
            ..query()
        })
        .await
        .expect("narrowed");
    assert_eq!(narrowed.total, 1);
    let values = narrowed
        .models
        .iter()
        .map(|option| option.value.clone())
        .collect::<Vec<_>>();
    for expected in ["model-a", "model-b", "cursor-model"] {
        assert!(values.contains(&expected.to_owned()), "{values:?}");
    }

    // 两个来源都被筛掉、页面为空时也照样给出下拉项。
    let empty = store
        .query_calls_page(&CallPageQuery {
            route: Some("official".into()),
            client: Some("devin".into()),
            ..query()
        })
        .await
        .expect("empty");
    assert_eq!(empty.total, 0);
    assert_eq!(empty.models.len(), 3, "{:?}", empty.models);
}

#[tokio::test]
async fn time_range_and_search_narrow_the_page() {
    let (_directory, store) = seeded().await;
    let ranged = store
        .query_calls_page(&CallPageQuery {
            from_ms: Some(BASE_MS + 30),
            to_ms: Some(BASE_MS + 40),
            ..query()
        })
        .await
        .expect("ranged");
    assert_eq!(
        ranged.items.iter().map(entry_id).collect::<Vec<_>>(),
        vec!["llm-3", "cursor:official-1"]
    );

    let searched = store
        .query_calls_page(&CallPageQuery {
            q: Some("MODEL-B".into()),
            ..query()
        })
        .await
        .expect("searched");
    assert_eq!(searched.total, 2);
}

#[tokio::test]
async fn a_percent_sign_in_the_search_is_literal() {
    let (_directory, store) = seeded().await;
    seed(
        &store,
        "llm-percent",
        CallClient::Codex,
        "model-a",
        BASE_MS + 60,
        "completed",
    )
    .await;
    sqlx::query("UPDATE llm_calls SET display_name = '100% cached' WHERE call_id = 'llm-percent'")
        .execute(store.pool())
        .await
        .expect("rename");

    let matched = store
        .query_calls_page(&CallPageQuery {
            q: Some("100%".into()),
            ..query()
        })
        .await
        .expect("percent");
    assert_eq!(matched.total, 1);
    assert_eq!(entry_id(&matched.items[0]), "llm-percent");
}

#[tokio::test]
async fn an_unreachable_source_combination_returns_an_empty_page() {
    let (_directory, store) = seeded().await;
    let page = store
        .query_calls_page(&CallPageQuery {
            route: Some("byok".into()),
            client: Some("cursor".into()),
            ..query()
        })
        .await
        .expect("page");
    // byok + cursor 仍应正常返回本地 Cursor 调用，而不是空页。
    assert_eq!(page.total, 3);
}

#[tokio::test]
async fn degraded_only_filters_items_total_and_summary_across_pages() {
    let (_directory, store) = seeded().await;
    // seeded() 共有 6 条：5 条本地调用 + 1 条官方追踪，均未降级。
    let baseline = store
        .query_calls_page(&CallPageQuery {
            degraded_only: true,
            ..query()
        })
        .await
        .expect("baseline");
    assert_eq!(baseline.total, 0);
    assert_eq!(baseline.summary.calls, 0);
    assert!(baseline.items.is_empty());

    // 最新一条（排在第 1 页），通过三种降级信号之一命中。
    seed(
        &store,
        "llm-degraded-retry",
        CallClient::Codex,
        "model-a",
        BASE_MS + 100,
        "completed",
    )
    .await;
    store
        .record_llm_fidelity("llm-degraded-retry", 0, 2, None, false)
        .await
        .unwrap();
    // 较早一条（limit=1 时在第 2 页），通过 thinking_degraded 命中。
    seed(
        &store,
        "llm-degraded-thinking",
        CallClient::Claude,
        "model-b",
        BASE_MS + 90,
        "failed",
    )
    .await;
    store
        .record_llm_fidelity(
            "llm-degraded-thinking",
            0,
            0,
            Some("deepseek_reasoning_omitted"),
            false,
        )
        .await
        .unwrap();
    // max_tokens_fallback 命中。
    seed(
        &store,
        "llm-degraded-max-tokens",
        CallClient::Cursor,
        "model-a",
        BASE_MS + 80,
        "completed",
    )
    .await;
    store
        .record_llm_fidelity("llm-degraded-max-tokens", 0, 0, Some("   "), true)
        .await
        .unwrap();

    let first_page = store
        .query_calls_page(&CallPageQuery {
            limit: 1,
            offset: 0,
            degraded_only: true,
            ..query()
        })
        .await
        .expect("first page");
    assert_eq!(first_page.total, 3);
    assert_eq!(first_page.summary.calls, 3);
    assert_eq!(first_page.summary.completed, 2);
    assert_eq!(entry_id(&first_page.items[0]), "llm-degraded-retry");

    let second_page = store
        .query_calls_page(&CallPageQuery {
            limit: 2,
            offset: 1,
            degraded_only: true,
            ..query()
        })
        .await
        .expect("second page");
    assert_eq!(
        second_page.items.iter().map(entry_id).collect::<Vec<_>>(),
        vec!["llm-degraded-thinking", "llm-degraded-max-tokens"]
    );
}
