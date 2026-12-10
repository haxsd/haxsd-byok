//! 热查询的索引门禁。
//!
//! `llm_calls` 按设计永不回收（只被用户手动「清理全部统计」删），会话越老、库里其他会话越多，
//! 任何退化成全表的查询都会随历史线性变慢。这里播一小批数据、跑一次 `ANALYZE`，然后用
//! `EXPLAIN QUERY PLAN` 对几条最热的查询锁死"必须走索引、不排序临时 B 树"这一性质：
//! 索引被删、被改名、复合列顺序被调换时，这里会直接失败。
//!
//! 断言的是查询计划而不是耗时，所以几百行计划与几十万行计划一致，跑测试不需要秒级等待。
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/fixtures.rs"]
mod fixtures;

use cursor_server::store::Store;
use sqlx::Row;

const SEED_FIRST_CALL_MS: i64 = 1_790_000_000_000;

/// 取查询计划里每一步的 `detail`，例如 `SEARCH llm_calls USING INDEX llm_calls_created (...)`。
async fn plan(store: &Store, sql: &str) -> Vec<String> {
    sqlx::query(&format!("EXPLAIN QUERY PLAN {sql}"))
        .fetch_all(store.pool())
        .await
        .expect("explain")
        .into_iter()
        .map(|row| row.try_get::<String, _>("detail").expect("detail"))
        .collect()
}

async fn execute(store: &Store, sql: &str) {
    sqlx::query(sql).execute(store.pool()).await.expect(sql);
}

/// 200 条调用：10 个会话轮转、6 种客户端来源、时间递增，覆盖本会话最新值与跨会话范围。
async fn seed_calls(store: &Store) {
    sqlx::query(
        "WITH RECURSIVE seq(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n + 1 < 200)
         INSERT INTO llm_calls(call_id, run_id, conversation_id, provider_call_index, model_hash,
            provider_type, provider_url, request_type, request_url, model_id, display_name,
            status, finish_reason, created_at_ms, request_started_at_ms, finished_at_ms,
            queue_ms, duration_ms, ttfb_ms, input_tokens, output_tokens, total_tokens,
            message_count, tool_count, request_bytes, response_bytes, stream_event_count,
            detailed, client_source)
         SELECT 'call-' || n, 'run-' || n, 'conv-' || (n % 10), n, 'model-' || (n % 3),
            'openai-chat', 'https://api.example.com', 'openai-chat',
            'https://api.example.com/v1/chat/completions', 'gpt-5-codex', 'GPT-5 Codex',
            CASE WHEN n % 7 = 0 THEN 'failed' ELSE 'completed' END, 'stop',
            ? + n, ? + n, ? + n + 500, 12, 500, 80,
            4000 + (n % 500), 300 + (n % 200), 4300 + (n % 700),
            24 + (n % 40), 3, 180000, 24000, 480, 0,
            CASE n % 6 WHEN 0 THEN 'cursor' WHEN 1 THEN 'devin' WHEN 2 THEN 'codex'
                       WHEN 3 THEN 'claude' WHEN 4 THEN 'antigravity' ELSE 'internal' END
         FROM seq",
    )
    .bind(SEED_FIRST_CALL_MS)
    .bind(SEED_FIRST_CALL_MS)
    .bind(SEED_FIRST_CALL_MS)
    .execute(store.pool())
    .await
    .expect("seed llm_calls");
}

/// 5 个会话各 4 个父链 checkpoint、10 条消息；`checkpoint_messages` 指向前一条消息。
async fn seed_conversations(store: &Store) {
    for conversation in 0..5 {
        sqlx::query("INSERT INTO conversations(conversation_id, updated_at_ms) VALUES (?, ?)")
            .bind(format!("conv-{conversation}"))
            .bind(SEED_FIRST_CALL_MS)
            .execute(store.pool())
            .await
            .expect("seed conversations");
        for message in 0..10 {
            sqlx::query(
                "INSERT INTO messages(conversation_id, message_id, role, origin, payload_json,
                    created_at_ms)
                 VALUES (?, ?, 'user', 'client', '{}', ?)",
            )
            .bind(format!("conv-{conversation}"))
            .bind(format!("msg-{conversation}-{message}"))
            .bind(SEED_FIRST_CALL_MS + message)
            .execute(store.pool())
            .await
            .expect("seed messages");
        }
        for checkpoint in 1..=4_i64 {
            sqlx::query(
                "INSERT INTO conversation_checkpoints(checkpoint_id, conversation_id,
                    parent_checkpoint_id, state_digest, created_at_ms)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(conversation * 10 + checkpoint)
            .bind(format!("conv-{conversation}"))
            .bind((checkpoint > 1).then(|| conversation * 10 + checkpoint - 1))
            .bind(vec![u8::try_from(checkpoint).unwrap(); 32])
            .bind(SEED_FIRST_CALL_MS + checkpoint)
            .execute(store.pool())
            .await
            .expect("seed checkpoints");
            sqlx::query(
                "INSERT INTO checkpoint_messages(checkpoint_id, ordinal, conversation_id, message_id)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(conversation * 10 + checkpoint)
            .bind(0_i64)
            .bind(format!("conv-{conversation}"))
            .bind(format!("msg-{conversation}-{checkpoint}"))
            .execute(store.pool())
            .await
            .expect("seed checkpoint_messages");
        }
    }
}

fn assert_uses_index(plan: &[String], index: &str) {
    assert!(
        plan.iter().any(|step| step.contains(index)),
        "expected an index scan via {index}, got {plan:#?}"
    );
}

fn assert_no_full_scan_of_table(plan: &[String], table: &str) {
    // `SCAN <table>` 是整表顺序读；`SCAN <table> USING COVERING INDEX ...` 仍是按索引读，不算。
    let full_scan = format!("SCAN {table}");
    assert!(
        plan.iter()
            .all(|step| !(step.contains(&full_scan) && !step.contains(" USING "))),
        "query falls back to a full table scan of {table}: {plan:#?}"
    );
}

fn assert_no_temporary_sort(plan: &[String]) {
    assert!(
        plan.iter().all(|step| !step.contains("TEMP B-TREE")),
        "query needs a temporary sort: {plan:#?}"
    );
}

/// 每次 run 开头都要问一次「这个会话最近一次带上下文的调用」，`created_at_ms DESC` 与索引同向。
#[tokio::test]
async fn the_latest_call_of_a_conversation_is_one_index_seek() {
    let (_directory, store) = fixtures::temp_store().await;
    seed_calls(&store).await;
    execute(&store, "ANALYZE").await;

    // `created_at_ms DESC` 与索引同向：取最新一行是一次定位，不需要额外的排序步骤。
    // rowid 只在同一毫秒内兜底顺序，它属于表主键，进 ORDER BY 会多出一个只排末项的
    // 临时 B 树，测的是排序而不是索引，所以这里只断言索引列本身。
    let steps = plan(
        &store,
        "SELECT usage_json, message_count FROM llm_calls
          WHERE conversation_id = 'conv-1'
          ORDER BY created_at_ms DESC LIMIT 1",
    )
    .await;
    assert_no_full_scan_of_table(&steps, "llm_calls");
    assert_no_temporary_sort(&steps);
    assert_uses_index(&steps, "llm_calls_conversation_created");
}

/// 概览与调用列表按客户端来源计数/取最近一页。
#[tokio::test]
async fn client_source_counts_and_pages_stay_on_their_indexes() {
    let (_directory, store) = fixtures::temp_store().await;
    seed_calls(&store).await;
    execute(&store, "ANALYZE").await;

    let count = plan(
        &store,
        "SELECT COUNT(*) FROM llm_calls WHERE client_source = 'codex'",
    )
    .await;
    assert_no_full_scan_of_table(&count, "llm_calls");
    assert_uses_index(&count, "llm_calls_client_source");

    let page = plan(
        &store,
        "SELECT call_id FROM llm_calls WHERE client_source = 'cursor'
          ORDER BY created_at_ms DESC LIMIT 20",
    )
    .await;
    assert_no_full_scan_of_table(&page, "llm_calls");
    assert_no_temporary_sort(&page);
    assert_uses_index(&page, "llm_calls_client_source_created");
}

/// 调用列表默认按 `created_at_ms DESC` 分页，时间范围筛选也不能回退到全表。
#[tokio::test]
async fn time_ordered_call_pages_use_the_created_index() {
    let (_directory, store) = fixtures::temp_store().await;
    seed_calls(&store).await;
    execute(&store, "ANALYZE").await;

    let steps = plan(
        &store,
        "SELECT call_id FROM llm_calls WHERE created_at_ms >= 1790000000050
          ORDER BY created_at_ms DESC LIMIT 50",
    )
    .await;
    assert_no_full_scan_of_table(&steps, "llm_calls");
    assert_no_temporary_sort(&steps);
    assert_uses_index(&steps, "llm_calls_created");
}

/// checkpoint 链的每一跳、以及按父 checkpoint 找子节点，都必须是一次定位：
/// 这两张表只增不减，一次全表扫就把整段历史带进来。
#[tokio::test]
async fn checkpoint_chain_lookups_are_searches() {
    let (_directory, store) = fixtures::temp_store().await;
    seed_conversations(&store).await;
    execute(&store, "ANALYZE").await;

    let message = plan(
        &store,
        "SELECT m.message_id FROM checkpoint_messages cm
           JOIN messages m
             ON m.conversation_id = cm.conversation_id AND m.message_id = cm.message_id
          WHERE cm.message_id = 'msg-0-1'",
    )
    .await;
    assert_uses_index(&message, "checkpoint_messages_message");
    assert!(
        message.iter().all(|step| !step.contains("SCAN")),
        "each hop of the checkpoint chain must be a SEARCH: {message:#?}"
    );

    let children = plan(
        &store,
        "SELECT checkpoint_id FROM conversation_checkpoints WHERE parent_checkpoint_id = 1",
    )
    .await;
    assert_uses_index(&children, "conversation_checkpoints_parent_lookup");
    assert!(
        children.iter().all(|step| !step.contains("SCAN")),
        "parent lookup must be a SEARCH: {children:#?}"
    );
}
