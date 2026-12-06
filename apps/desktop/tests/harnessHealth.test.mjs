import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

const loadAnalyzer = () => loader.load("/src/features/settings/harnessHealth.ts");

function makeCall(overrides = {}) {
  return {
    client_source: "claude",
    call_kind: "provider_llm",
    route: "local_byok",
    call_id: "call-1",
    run_id: "run-1",
    conversation_id: "conv-1",
    provider_call_index: 1,
    model_hash: "hash-1",
    provider_type: "deepseek",
    provider_url: "https://api.deepseek.com",
    request_type: "responses",
    request_url: "https://api.deepseek.com/v1/responses",
    model_id: "deepseek-reasoner",
    display_name: "DeepSeek Flash",
    reasoning_effort: "high",
    fast: false,
    status: "completed",
    finish_reason: "stop",
    created_at_ms: 1_796_000_000_000,
    ttfb_ms: 420,
    ttft_ms: 450,
    ttfr_ms: 430,
    duration_ms: 12_000,
    input_tokens: 18_000,
    output_tokens: 900,
    total_tokens: 18_900,
    cache_read_tokens: 0,
    cache_write_tokens: 0,
    reasoning_tokens: 600,
    message_count: 4,
    tool_count: 24,
    http_status: 200,
    error_kind: null,
    error_message: null,
    detailed: false,
    purpose: "chat",
    ...overrides,
  };
}

test("empty calls yield idle state across all four harness clients", async () => {
  const { analyzeHarnessHealth, formatHarnessHealthMarkdown } = await loadAnalyzer();
  const report = analyzeHarnessHealth([]);

  assert.equal(report.analyzedCalls, 0);
  assert.equal(report.overallTone, "idle");
  assert.equal(report.sessions.length, 0);
  assert.deepEqual(
    report.clients.map((c) => [c.client, c.tone, c.totalCalls]),
    [
      ["cursor", "idle", 0],
      ["claude", "idle", 0],
      ["devin", "idle", 0],
      ["codex", "idle", 0],
    ],
  );
  assert.match(formatHarnessHealthMarkdown(report), /样本 0 条/);
});

test("filters non-harness and official calls and recognizes healthy 99.8% KV cache session", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      call_id: "c-1",
      created_at_ms: 1_000,
      input_tokens: 20_000,
      cache_read_tokens: 0,
      reasoning_tokens: 3_000,
    }),
    makeCall({
      client_source: "claude",
      call_id: "c-2",
      created_at_ms: 2_000,
      input_tokens: 25_000,
      cache_read_tokens: 24_950,
      reasoning_tokens: 1_200,
    }),
    // Excluded: official route and non-harness external API.
    makeCall({
      client_source: "cursor",
      route: "cursor_official",
      call_id: "c-off",
      created_at_ms: 3_000,
      status: "failed",
    }),
    makeCall({
      client_source: "external_api",
      call_id: "c-ext",
      created_at_ms: 4_000,
      status: "failed",
    }),
  ]);

  assert.equal(report.analyzedCalls, 2);
  assert.equal(report.overallTone, "ok");
  const claude = report.clients.find((c) => c.client === "claude");
  assert.equal(claude.tone, "ok");
  assert.equal(claude.okCalls, 2);
  assert.equal(claude.errorCalls, 0);
  assert.ok(claude.avgFollowupCacheHit > 0.99);
  assert.ok(claude.peakCacheHit > 0.99);
  assert.equal(report.sessions[0].issues.length, 0);
});

test("detects prefix cache drop and same-run reasoning replay drop without false-positiving across runs", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    // Turn 1 -> Turn 2 inside same run_id: 4000 reasoning tokens, input barely grows & cache drops to 10%.
    makeCall({
      client_source: "codex",
      conversation_id: "codex-bad",
      run_id: "run-a",
      call_id: "x-1",
      created_at_ms: 1_000,
      input_tokens: 10_000,
      cache_read_tokens: 0,
      reasoning_tokens: 4_000,
      message_count: 5,
    }),
    makeCall({
      client_source: "codex",
      conversation_id: "codex-bad",
      run_id: "run-a",
      call_id: "x-2",
      created_at_ms: 2_000,
      input_tokens: 10_200,
      cache_read_tokens: 1_000,
      reasoning_tokens: 500,
      message_count: 7,
    }),
    // Cross-run followup with slightly higher input_tokens and high cache should NOT trigger reasoning drop.
    makeCall({
      client_source: "devin",
      conversation_id: "devin-good",
      run_id: "run-b1",
      call_id: "d-1",
      created_at_ms: 3_000,
      input_tokens: 12_000,
      cache_read_tokens: 0,
      reasoning_tokens: 3_500,
      message_count: 4,
    }),
    makeCall({
      client_source: "devin",
      conversation_id: "devin-good",
      run_id: "run-b2",
      call_id: "d-2",
      created_at_ms: 4_000,
      input_tokens: 12_300,
      cache_read_tokens: 11_800,
      reasoning_tokens: 400,
      message_count: 6,
    }),
  ]);

  const codexSession = report.sessions.find((s) => s.conversationId === "codex-bad");
  assert.equal(codexSession.tone, "warn");
  assert.deepEqual(
    codexSession.issues.map((i) => i.code).sort(),
    ["prefix_cache_drop", "reasoning_replay_drop"],
  );

  const devinSession = report.sessions.find((s) => s.conversationId === "devin-good");
  assert.equal(devinSession.tone, "ok");
  assert.equal(devinSession.issues.length, 0);
});

test("does not treat a new context reset as a prefix cache drop", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "claude-reset",
      call_id: "r-1",
      created_at_ms: 1_000,
      input_tokens: 150_000,
      cache_read_tokens: 140_000,
      reasoning_tokens: 0,
      message_count: 72,
    }),
    // New chat in the same desktop session: message_count falls back to 2 and the
    // provider has no cache for the new prefix. That is a context reset, not a drop.
    makeCall({
      client_source: "claude",
      conversation_id: "claude-reset",
      call_id: "r-2",
      created_at_ms: 2_000,
      input_tokens: 50_000,
      cache_read_tokens: 0,
      reasoning_tokens: 0,
      message_count: 2,
    }),
  ]);

  const session = report.sessions.find((s) => s.conversationId === "claude-reset");
  assert.equal(session.tone, "ok");
  assert.equal(session.issues.length, 0);
});

test("does not call a history shrink a reasoning replay drop while the prefix cache is intact", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "claude-shrink",
      call_id: "s-1",
      created_at_ms: 1_000,
      input_tokens: 148_619,
      cache_read_tokens: 136_192,
      reasoning_tokens: 4_009,
      message_count: 37,
    }),
    // Same desktop session, different parallel context: input drops, messages grow,
    // but 99.5% of the current prefix is still cached. That is not replay loss.
    makeCall({
      client_source: "claude",
      conversation_id: "claude-shrink",
      call_id: "s-2",
      created_at_ms: 2_000,
      input_tokens: 112_143,
      cache_read_tokens: 111_616,
      reasoning_tokens: 0,
      message_count: 59,
    }),
  ]);

  const session = report.sessions.find((s) => s.conversationId === "claude-shrink");
  assert.equal(session.tone, "ok");
  assert.equal(session.issues.length, 0);
});

test("still detects same-run reasoning replay loss when the prefix cache is intact", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "claude-same-run",
      run_id: "run-same",
      call_id: "sr-1",
      created_at_ms: 1_000,
      input_tokens: 40_000,
      cache_read_tokens: 39_000,
      reasoning_tokens: 3_000,
      message_count: 12,
    }),
    // Same run and almost the same prompt: a high cache hit is expected even when the
    // previous turn's reasoning was not replayed, because the cached prefix does not
    // include that reasoning. Input barely grows, so this is a replay drop.
    makeCall({
      client_source: "claude",
      conversation_id: "claude-same-run",
      run_id: "run-same",
      call_id: "sr-2",
      created_at_ms: 31_000,
      input_tokens: 40_300,
      cache_read_tokens: 39_200,
      reasoning_tokens: 0,
      message_count: 14,
    }),
  ]);

  const session = report.sessions.find((s) => s.conversationId === "claude-same-run");
  assert.deepEqual(session.issues.map((i) => i.code), ["reasoning_replay_drop"]);
});

test("reports a full prefix rewrite instead of treating every cache write as cache establishment", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "claude-rewrite",
      call_id: "rw-1",
      created_at_ms: 1_000,
      input_tokens: 120_000,
      cache_read_tokens: 110_000,
      cache_write_tokens: 9_000,
      reasoning_tokens: 0,
      message_count: 15,
    }),
    // Two seconds later the whole 120K prefix is rewritten: cache_read=0 and
    // cache_write=all means invalidation, not first-time cache establishment.
    makeCall({
      client_source: "claude",
      conversation_id: "claude-rewrite",
      call_id: "rw-2",
      created_at_ms: 3_000,
      input_tokens: 120_000,
      cache_read_tokens: 0,
      cache_write_tokens: 120_000,
      reasoning_tokens: 0,
      message_count: 17,
    }),
  ]);

  const session = report.sessions.find((s) => s.conversationId === "claude-rewrite");
  assert.deepEqual(session.issues.map((i) => i.code), ["prefix_cache_drop"]);
});

test("uses a provider-appropriate cache TTL and keeps cold-start misses out of the warning", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const tenMinutes = 10 * 60 * 1_000;

  // DeepSeek context cache lives much longer than five minutes: a zero hit after
  // ten minutes is still a regression worth showing.
  const deepseek = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "deepseek-gap",
      call_id: "ds-1",
      created_at_ms: 1_000,
      input_tokens: 60_000,
      cache_read_tokens: 55_000,
      reasoning_tokens: 0,
      message_count: 10,
    }),
    makeCall({
      client_source: "claude",
      conversation_id: "deepseek-gap",
      call_id: "ds-2",
      created_at_ms: 1_000 + tenMinutes,
      input_tokens: 60_500,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      reasoning_tokens: 0,
      message_count: 12,
    }),
  ]);
  assert.deepEqual(
    deepseek.sessions.find((s) => s.conversationId === "deepseek-gap").issues.map((i) => i.code),
    ["prefix_cache_drop"],
  );

  // Anthropic's default cache expires after five minutes; a cold call after ten
  // minutes is expected, and its zero hit must not be counted in the follow-up metric.
  const anthropic = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "anthropic-expired",
      provider_type: "anthropic",
      model_id: "claude-sonnet-4-5",
      call_id: "an-1",
      created_at_ms: 1_000,
      input_tokens: 5_000,
      cache_read_tokens: 55_000,
      reasoning_tokens: 0,
      message_count: 10,
    }),
    makeCall({
      client_source: "claude",
      conversation_id: "anthropic-expired",
      provider_type: "anthropic",
      model_id: "claude-sonnet-4-5",
      call_id: "an-2",
      created_at_ms: 1_000 + tenMinutes,
      input_tokens: 60_500,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      reasoning_tokens: 0,
      message_count: 12,
    }),
  ]);
  const expired = anthropic.sessions.find((s) => s.conversationId === "anthropic-expired");
  assert.equal(expired.issues.length, 0);
  assert.equal(expired.avgFollowupCacheHit, null);
});

test("keeps a valid high cache-hit sample after a long gap", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "anthropic-warm",
      provider_type: "anthropic",
      model_id: "claude-sonnet-4-5",
      call_id: "warm-1",
      created_at_ms: 1_000,
      input_tokens: 10_000,
      cache_read_tokens: 90_000,
      reasoning_tokens: 0,
      message_count: 10,
    }),
    makeCall({
      client_source: "claude",
      conversation_id: "anthropic-warm",
      provider_type: "anthropic",
      model_id: "claude-sonnet-4-5",
      call_id: "warm-2",
      created_at_ms: 1_000 + 10 * 60 * 1_000,
      input_tokens: 10_000,
      cache_read_tokens: 90_000,
      reasoning_tokens: 0,
      message_count: 12,
    }),
  ]);

  const session = report.sessions.find((s) => s.conversationId === "anthropic-warm");
  assert.equal(session.issues.length, 0);
  assert.equal(session.avgFollowupCacheHit, 0.9);
});

test("attributes network drops, ~5m idle timeouts, length truncation, tool bloat, and excludes auxiliary calls", async () => {
  const { analyzeHarnessHealth, isAuxiliaryCall, formatHarnessHealthMarkdown } = await loadAnalyzer();
  assert.equal(isAuxiliaryCall({ purpose: "compaction-summary", input_tokens: 20_000, output_tokens: 800 }), true);
  assert.equal(isAuxiliaryCall({ purpose: "chat", status: "completed", input_tokens: 20, output_tokens: 1 }), true);
  assert.equal(isAuxiliaryCall({ purpose: "chat", status: "completed", input_tokens: 5_000, output_tokens: 100 }), false);
  assert.equal(isAuxiliaryCall({ purpose: "chat", status: "error", input_tokens: 0, output_tokens: 0 }), false);

  const report = analyzeHarnessHealth([
    // Probe call should not distort firstTurnTools or followup cache.
    makeCall({
      client_source: "claude",
      conversation_id: "claude-mixed",
      call_id: "p-1",
      created_at_ms: 1_000,
      input_tokens: 15,
      output_tokens: 1,
      tool_count: 0,
    }),
    makeCall({
      client_source: "claude",
      conversation_id: "claude-mixed",
      call_id: "m-1",
      created_at_ms: 2_000,
      input_tokens: 12_000,
      output_tokens: 4_096,
      finish_reason: "length",
      tool_count: 195,
    }),
    makeCall({
      client_source: "claude",
      conversation_id: "claude-mixed",
      call_id: "m-2",
      created_at_ms: 3_000,
      status: "cancelled",
      duration_ms: 300_400,
      input_tokens: 14_000,
      output_tokens: 0,
      cache_read_tokens: 13_500,
      tool_count: 195,
    }),
    makeCall({
      client_source: "cursor",
      conversation_id: "cursor-net",
      call_id: "n-1",
      created_at_ms: 4_000,
      status: "failed",
      error_kind: "BYOK-NETWORK",
      error_message: "os error 11002 dns error",
      input_tokens: 0,
      output_tokens: 0,
    }),
  ]);

  assert.equal(report.overallTone, "bad");

  const claudeSession = report.sessions.find((s) => s.conversationId === "claude-mixed");
  assert.equal(claudeSession.tone, "bad");
  assert.equal(claudeSession.auxiliaryCount, 1);
  assert.equal(claudeSession.turnCount, 2);
  assert.equal(claudeSession.firstTurnTools, 195);
  assert.deepEqual(
    claudeSession.issues.map((i) => i.code).sort(),
    ["high_tool_count", "idle_timeout_cancel", "output_truncated"],
  );

  const cursorSession = report.sessions.find((s) => s.conversationId === "cursor-net");
  assert.equal(cursorSession.tone, "bad");
  assert.deepEqual(cursorSession.issues.map((i) => i.code), ["network_drop"]);

  const md = formatHarnessHealthMarkdown(report);
  assert.match(md, /Claude/);
  assert.match(md, /Grok Build/);
  assert.match(md, /call `m-2`/);
  assert.match(md, /call `n-1`/);
});

test("counts retried network failures as recovered instead of failed turns", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const signature = { request_bytes: 123_456, message_count: 7 };
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "claude-retry",
      call_id: "retry-1",
      created_at_ms: 1_000,
      status: "error",
      error_kind: "BYOK-NETWORK",
      input_tokens: 0,
      output_tokens: 0,
      ...signature,
    }),
    makeCall({
      client_source: "claude",
      conversation_id: "claude-retry",
      call_id: "retry-2",
      created_at_ms: 2_000,
      status: "error",
      error_kind: "BYOK-NETWORK",
      input_tokens: 0,
      output_tokens: 0,
      ...signature,
    }),
    makeCall({
      client_source: "claude",
      conversation_id: "claude-retry",
      call_id: "retry-ok",
      created_at_ms: 3_000,
      input_tokens: 18_000,
      output_tokens: 900,
      ...signature,
    }),
  ]);

  const session = report.sessions.find((s) => s.conversationId === "claude-retry");
  assert.equal(session.turnCount, 1, "两次失败是同一个轮次的重试，不应算成三轮");
  assert.equal(session.okCount, 1);
  assert.equal(session.errorCount, 2);
  assert.equal(session.recoveredErrorCount, 2);
  assert.equal(session.tone, "warn", "已恢复的断流不应把会话判成异常");
  assert.equal(session.issues.find((i) => i.code === "network_drop").severity, "warn");

  const claude = report.clients.find((c) => c.client === "claude");
  assert.equal(claude.errorCalls, 2);
  assert.equal(claude.recoveredErrorCalls, 2);
  assert.equal(claude.tone, "warn");
});

test("keeps an unrecovered failure as a failed turn and a bad session", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "claude-unrecovered",
      call_id: "fail-only",
      created_at_ms: 1_000,
      status: "error",
      error_kind: "BYOK-NETWORK",
      input_tokens: 0,
      output_tokens: 0,
      request_bytes: 9_999,
      message_count: 3,
    }),
  ]);

  const session = report.sessions.find((s) => s.conversationId === "claude-unrecovered");
  assert.equal(session.turnCount, 1, "未恢复的失败仍是一轮");
  assert.equal(session.recoveredErrorCount, 0);
  assert.equal(session.tone, "bad");
  assert.equal(session.issues.find((i) => i.code === "network_drop").severity, "bad");
});

test("unrecovered network drops separate retried recoveries from real outages", async () => {
  const { analyzeHarnessHealth, formatHarnessHealthMarkdown } = await loadAnalyzer();
  const signature = { request_bytes: 4_096, message_count: 5 };
  const report = analyzeHarnessHealth([
    // 已重试恢复的断流：会话是 warn，卡片不能标红。
    makeCall({ conversation_id: "recovered", call_id: "r-1", created_at_ms: 1_000, status: "error", error_kind: "BYOK-NETWORK", input_tokens: 0, output_tokens: 0, ...signature }),
    makeCall({ conversation_id: "recovered", call_id: "r-2", created_at_ms: 2_000, ...signature }),
    // 没恢复的断流：必须计入 unrecoveredNetworkDrops。
    makeCall({ conversation_id: "outage", call_id: "o-1", created_at_ms: 3_000, status: "error", error_kind: "BYOK-NETWORK", input_tokens: 0, output_tokens: 0, request_bytes: 8_192, message_count: 2 }),
    // 非网络错误即使未恢复也不能算进断流计数。
    makeCall({ conversation_id: "boom", call_id: "b-1", created_at_ms: 4_000, status: "failed", error_kind: "BYOK-PROVIDER", error_message: "invalid api key", input_tokens: 0, output_tokens: 0, request_bytes: 1_024, message_count: 2 }),
  ]);

  const recovered = report.sessions.find((s) => s.conversationId === "recovered");
  assert.equal(recovered.recoveredErrorCount, 1);
  assert.equal(recovered.unrecoveredNetworkDrops, 0);

  const outage = report.sessions.find((s) => s.conversationId === "outage");
  assert.equal(outage.unrecoveredNetworkDrops, 1);

  const boom = report.sessions.find((s) => s.conversationId === "boom");
  assert.equal(boom.unrecoveredNetworkDrops, 0, "非网络错误不计入断流");

  const claude = report.clients.find((c) => c.client === "claude");
  assert.equal(claude.recoveredErrorCalls, 1);
  assert.equal(claude.unrecoveredNetworkDrops, 1);
});

test("a recovered retry past a silent outage uses the injected recovered label", async () => {
  const { analyzeHarnessHealth, formatHarnessHealthMarkdown } = await loadAnalyzer();
  const signature = { request_bytes: 4_096, message_count: 5 };
  const report = analyzeHarnessHealth([
    makeCall({ conversation_id: "retry-md", call_id: "m-1", created_at_ms: 1_000, status: "error", error_kind: "BYOK-NETWORK", input_tokens: 0, output_tokens: 0, ...signature }),
    makeCall({ conversation_id: "retry-md", call_id: "m-2", created_at_ms: 2_000, ...signature }),
  ]);

  const md = formatHarnessHealthMarkdown(report, {
    recoveredLabel: (count) => `<recovered ${count}>`,
  });
  assert.match(md, /<recovered 1>/, "汇总表与最近会话都要用注入的说法，而不是写死中文");
  assert.doesNotMatch(md, /重试恢复/);
});

test("uses latest session tone for client card, filters by time window, and raises Claude tool threshold to 180", async () => {
  const { analyzeHarnessHealth } = await loadAnalyzer();
  const nowMs = 1_800_000_000_000;
  const hourMs = 60 * 60 * 1_000;

  const reportAll = analyzeHarnessHealth([
    // 15 小时前的历史失败会话（Claude 116 个工具不应在任意窗口触发 high_tool_count）
    makeCall({
      client_source: "claude",
      conversation_id: "claude-old-fail",
      call_id: "old-1",
      created_at_ms: nowMs - 15 * hourMs,
      status: "failed",
      error_kind: "BYOK-NETWORK",
      tool_count: 116,
    }),
    // 2 小时前的健康会话（同样 116 个工具）
    makeCall({
      client_source: "claude",
      conversation_id: "claude-recent-ok",
      call_id: "new-1",
      created_at_ms: nowMs - 2 * hourMs,
      status: "completed",
      tool_count: 116,
    }),
    // 1 小时前超过 180 个工具的 Claude 会话（应触发 high_tool_count）
    makeCall({
      client_source: "codex",
      conversation_id: "codex-bloat",
      call_id: "codex-1",
      created_at_ms: nowMs - 1 * hourMs,
      status: "completed",
      tool_count: 85,
    }),
  ], { window: "all", nowMs });

  const claudeAll = reportAll.clients.find((c) => c.client === "claude");
  assert.equal(claudeAll.tone, "ok", "最新会话恢复健康时，客户端卡片应随最新会话转绿");
  assert.equal(claudeAll.errorCalls, 1, "窗口内历史失败计数仍然保留");
  assert.equal(claudeAll.issueCounts.high_tool_count, 0, "Claude 首轮 116 个工具不应触发告警");

  const codexAll = reportAll.clients.find((c) => c.client === "codex");
  assert.equal(codexAll.issueCounts.high_tool_count, 1, "非 Claude 客户端 >=80 工具仍告警");

  const report6h = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "claude-old-fail",
      call_id: "old-1",
      created_at_ms: nowMs - 15 * hourMs,
      status: "failed",
      error_kind: "BYOK-NETWORK",
      tool_count: 116,
    }),
    makeCall({
      client_source: "claude",
      conversation_id: "claude-recent-ok",
      call_id: "new-1",
      created_at_ms: nowMs - 2 * hourMs,
      status: "completed",
      tool_count: 185,
    }),
  ], { window: "6h", nowMs });

  assert.equal(report6h.analyzedCalls, 1, "6h 窗口应过滤掉 15 小时前的历史调用");
  const claude6h = report6h.clients.find((c) => c.client === "claude");
  assert.equal(claude6h.errorCalls, 0);
  assert.equal(claude6h.issueCounts.high_tool_count, 1, "Claude >=180 工具时应正常告警");
});

test("uses context_input_tokens for Anthropic cache hit ratio and guards model switches and localization", async () => {
  const { analyzeHarnessHealth, formatHarnessHealthMarkdown } = await loadAnalyzer();
  const report = analyzeHarnessHealth([
    makeCall({
      client_source: "claude",
      conversation_id: "anthropic-cache-drop",
      provider_type: "anthropic",
      model_id: "claude-sonnet-4-6",
      call_id: "ant-1",
      created_at_ms: 1_000,
      input_tokens: 3,
      cache_write_tokens: 10_000,
      cache_read_tokens: 0,
      context_input_tokens: 10_003,
    }),
    // Only 2,000 cache_read out of 10,000 total context -> 20% hit (< 50%), previously clamped to 100% because input_tokens=3!
    makeCall({
      client_source: "claude",
      conversation_id: "anthropic-cache-drop",
      provider_type: "anthropic",
      model_id: "claude-sonnet-4-6",
      call_id: "ant-2",
      created_at_ms: 2_000,
      input_tokens: 3,
      cache_write_tokens: 8_000,
      cache_read_tokens: 2_000,
      context_input_tokens: null,
    }),
    // Switching model mid-session must not emit false prefix_cache_drop.
    makeCall({
      client_source: "codex",
      conversation_id: "model-switch",
      provider_type: "openai_responses",
      model_id: "gpt-5",
      call_id: "sw-1",
      created_at_ms: 3_000,
      input_tokens: 10_000,
      cache_read_tokens: 9_000,
    }),
    makeCall({
      client_source: "codex",
      conversation_id: "model-switch",
      provider_type: "deepseek",
      model_id: "deepseek-chat",
      call_id: "sw-2",
      created_at_ms: 4_000,
      input_tokens: 10_500,
      cache_read_tokens: 0,
    }),
  ]);

  const antSession = report.sessions.find((s) => s.conversationId === "anthropic-cache-drop");
  assert.ok(antSession.avgFollowupCacheHit < 0.25);
  assert.deepEqual(antSession.issues.map((i) => i.code), ["prefix_cache_drop"]);

  const switchSession = report.sessions.find((s) => s.conversationId === "model-switch");
  assert.equal(switchSession.issues.length, 0);

  const md = formatHarnessHealthMarkdown(report, {
    heading: (n) => `## Custom Diagnostics (${n})`,
    tableHeader: "| Client | Status | Ok/Total | Err/Cancel | Followup KV | Peak KV | Max Tools | Issues |",
    recentSessionsHeading: "### Recent Sessions",
    toneNames: { ok: "Healthy", warn: "Warn", bad: "Bad", idle: "Idle" },
  });
  assert.match(md, /## Custom Diagnostics \(4\)/);
  assert.match(md, /### Recent Sessions/);
  assert.match(md, /\| Client \| Status \|/);
});

test("keeps all client sessions so filtering by an older client is not hidden behind 12 newer sessions", async () => {
  const { analyzeHarnessHealth, MAX_RECENT_SESSIONS } = await loadAnalyzer();
  const calls = [];
  for (let i = 0; i < 15; i += 1) {
    calls.push(makeCall({
      client_source: "claude",
      conversation_id: `claude-conv-${i}`,
      call_id: `claude-${i}`,
      created_at_ms: 1_000_000 + i * 1_000,
    }));
  }
  for (let i = 0; i < 2; i += 1) {
    calls.push(makeCall({
      client_source: "devin",
      conversation_id: `devin-conv-${i}`,
      call_id: `devin-${i}`,
      created_at_ms: 500_000 + i * 1_000,
    }));
  }

  const report = analyzeHarnessHealth(calls);
  assert.equal(MAX_RECENT_SESSIONS, 12);
  assert.equal(report.sessions.length, 17);
  const devinSessions = report.sessions.filter((session) => session.client === "devin");
  assert.equal(devinSessions.length, 2);
});
