import type { LlmCall } from "../../shared/api";
import type { StatusTone } from "../../shared/ui/StatusPill";

export const HARNESS_CLIENTS = ["cursor", "claude", "devin", "codex"] as const;
export type HarnessClient = (typeof HARNESS_CLIENTS)[number];

export type HarnessIssueCode =
  | "prefix_cache_drop"
  | "reasoning_replay_drop"
  | "output_truncated"
  | "idle_timeout_cancel"
  | "network_drop"
  | "high_tool_count";

export type HarnessIssueSeverity = "warn" | "bad";

export interface HarnessIssue {
  code: HarnessIssueCode;
  severity: HarnessIssueSeverity;
  count: number;
  detail: string;
  callId: string;
}

export interface SessionHealth {
  key: string;
  client: HarnessClient;
  conversationId: string;
  modelLabel: string;
  latestCallId: string;
  latestAtMs: number;
  turnCount: number;
  auxiliaryCount: number;
  okCount: number;
  errorCount: number;
  /** 失败后同一请求重试成功的次数；这些失败不应再把整个会话判成“异常”。 */
  recoveredErrorCount: number;
  /** 网络断流里没有重试成功的那部分；决定断流标签要不要标红。 */
  unrecoveredNetworkDrops: number;
  cancelledCount: number;
  truncatedCount: number;
  totalDurationMs: number;
  firstTurnTools: number;
  firstTurnInputTokens: number | null;
  maxInputTokens: number | null;
  avgFollowupCacheHit: number | null;
  peakCacheHit: number | null;
  minFollowupCacheHit: number | null;
  tone: StatusTone;
  issues: HarnessIssue[];
}

export interface ClientHealthSummary {
  client: HarnessClient;
  tone: StatusTone;
  sessionCount: number;
  totalCalls: number;
  auxiliaryCalls: number;
  okCalls: number;
  errorCalls: number;
  recoveredErrorCalls: number;
  /** 没被重试恢复的网络断流次数；已恢复的断流不该再把客户端标成异常。 */
  unrecoveredNetworkDrops: number;
  cancelledCalls: number;
  truncatedCalls: number;
  successRate: number | null;
  avgFollowupCacheHit: number | null;
  peakCacheHit: number | null;
  maxToolCount: number;
  latestAtMs: number | null;
  issueCounts: Record<HarnessIssueCode, number>;
}

export type HarnessTimeWindow = "6h" | "24h" | "all";

export interface AnalyzeHarnessHealthOptions {
  window?: HarnessTimeWindow;
  nowMs?: number;
}

export interface HarnessHealthReport {
  analyzedCalls: number;
  clients: ClientHealthSummary[];
  sessions: SessionHealth[];
  overallTone: StatusTone;
}

export interface HarnessMarkdownLabels {
  clientNames?: Partial<Record<HarnessClient, string>>;
  issueNames?: Partial<Record<HarnessIssueCode, string>>;
  toneNames?: Partial<Record<StatusTone, string>>;
  heading?: (analyzedCalls: number) => string;
  tableHeader?: string;
  recentSessionsHeading?: string;
  turnsLabel?: (turns: number) => string;
  callRef?: (callId: string) => string;
  /** 「重试恢复 N」的说法；不传时用中文默认写法。 */
  recoveredLabel?: (count: number) => string;
}

export const MAX_RECENT_SESSIONS = 12;
const AUXILIARY_INPUT_CEILING = 64;
const AUXILIARY_OUTPUT_CEILING = 1;
const CACHE_SAMPLE_MIN_INPUT = 1_000;
const FOLLOWUP_CACHE_MIN_INPUT = 4_000;
const CACHE_TTL_MS = 5 * 60 * 1_000;
const DEEPSEEK_CACHE_TTL_MS = 24 * 60 * 60 * 1_000;
const PREFIX_CACHE_WARN_THRESHOLD = 0.5;
const REASONING_REPLAY_MIN_TOKENS = 2_000;
const REASONING_REPLAY_GROWTH_TOLERANCE = 500;
const REASONING_REPLAY_DROP_RATIO = 0.85;
const IDLE_CANCEL_MIN_MS = 290_000;
const IDLE_CANCEL_MAX_MS = 370_000;
/** 同一请求的重试通常在几十秒内完成；超过这个窗口的相同形状调用按新的轮次处理。 */
const RETRY_RECOVERY_WINDOW_MS = 10 * 60 * 1_000;
const WINDOW_DURATION_MS: Record<Exclude<HarnessTimeWindow, "all">, number> = {
  "6h": 6 * 60 * 60 * 1_000,
  "24h": 24 * 60 * 60 * 1_000,
};
const NETWORK_ERROR_PATTERN = /10054|11001|11002|connection reset|dns error|timed out|broken pipe/i;

/** Claude 3P 网关有意关闭服务端 tool_search，首轮 ~116 个工具属预期范围；其余端超过 80 即告警。 */
function highToolThreshold(client: HarnessClient): number {
  return client === "claude" ? 180 : 80;
}

const ISSUE_CODES: readonly HarnessIssueCode[] = [
  "prefix_cache_drop",
  "reasoning_replay_drop",
  "output_truncated",
  "idle_timeout_cancel",
  "network_drop",
  "high_tool_count",
];

const DEFAULT_CLIENT_NAMES: Record<HarnessClient, string> = {
  cursor: "Grok Build",
  claude: "Claude",
  devin: "Devin",
  codex: "Codex",
};

const DEFAULT_ISSUE_NAMES: Record<HarnessIssueCode, string> = {
  prefix_cache_drop: "前缀缓存骤降",
  reasoning_replay_drop: "推理回放疑似丢失",
  output_truncated: "输出触发上限截断",
  idle_timeout_cancel: "疑似 5 分钟空闲取消",
  network_drop: "网络/上游断流",
  high_tool_count: "首轮工具过多",
};

const TONE_RANK: Record<StatusTone, number> = {
  idle: 0,
  info: 1,
  ok: 2,
  warn: 3,
  bad: 4,
};

function isHarnessClient(source: string): source is HarnessClient {
  return (HARNESS_CLIENTS as readonly string[]).includes(source);
}

function isSuccessStatus(status: string): boolean {
  return status === "completed" || status === "succeeded";
}

function isErrorStatus(status: string): boolean {
  return status === "failed" || status === "error";
}

export function effectiveInputTokens(
  call: Pick<LlmCall, "provider_type" | "input_tokens" | "context_input_tokens" | "cache_read_tokens" | "cache_write_tokens" | "usage">,
): number | null {
  if (typeof call.context_input_tokens === "number" && Number.isFinite(call.context_input_tokens)) {
    return call.context_input_tokens;
  }
  const usageContext = call.usage?.context_input_tokens;
  if (typeof usageContext === "number" && Number.isFinite(usageContext)) {
    return usageContext;
  }
  if (call.input_tokens === null || !Number.isFinite(call.input_tokens)) {
    return null;
  }
  // Anthropic 的 input_tokens 只算未命中的后缀部分；完整上下文输入必须加上 cache read 与 cache write。
  if (call.provider_type === "anthropic") {
    return call.input_tokens + (call.cache_read_tokens ?? 0) + (call.cache_write_tokens ?? 0);
  }
  return call.input_tokens;
}

export function isAuxiliaryCall(
  call: Pick<LlmCall, "purpose" | "provider_type" | "status" | "input_tokens" | "context_input_tokens" | "cache_read_tokens" | "cache_write_tokens" | "usage" | "output_tokens">,
): boolean {
  if (call.purpose !== "chat") return true;
  // 失败/取消的调用没有 usage，不能因此被当成“辅助小调用”而从轮次里消失。
  if (!isSuccessStatus(call.status)) return false;
  const input = effectiveInputTokens(call) ?? 0;
  return (call.output_tokens ?? 0) <= AUXILIARY_OUTPUT_CEILING
    && input <= AUXILIARY_INPUT_CEILING;
}

/** 同一请求重试的稳定指纹：同一会话、同一模型、同样的消息数和请求体大小。 */
function retrySignature(call: LlmCall): string | null {
  if (call.message_count <= 0 || call.request_bytes === null || call.request_bytes === undefined) {
    return null;
  }
  return `${call.provider_type}\u0000${call.model_id}\u0000${call.message_count}\u0000${call.request_bytes}`;
}

/**
 * 网络断流后客户端会重发完全相同的请求。把这些失败标成“已重试恢复”，
 * 否则同一个成功轮次会被同时记成一次成功和一次失败，面板看起来像丢了很多轮。
 */
function recoveredErrorIds(calls: readonly LlmCall[]): Set<string> {
  const successes = calls
    .filter((call) => isSuccessStatus(call.status))
    .map((call) => ({ signature: retrySignature(call), at: call.created_at_ms }))
    .filter((success): success is { signature: string; at: number } => success.signature !== null);
  const recovered = new Set<string>();
  for (const call of calls) {
    if (!isErrorStatus(call.status)) continue;
    const signature = retrySignature(call);
    if (signature === null) continue;
    if (successes.some((success) => success.signature === signature
      && success.at >= call.created_at_ms
      && success.at - call.created_at_ms <= RETRY_RECOVERY_WINDOW_MS)) {
      recovered.add(call.call_id);
    }
  }
  return recovered;
}

function clampHitRatio(cacheReadTokens: number, inputTokens: number): number {
  return Math.max(0, Math.min(1, cacheReadTokens / inputTokens));
}

function emptyIssueCounts(): Record<HarnessIssueCode, number> {
  return {
    prefix_cache_drop: 0,
    reasoning_replay_drop: 0,
    output_truncated: 0,
    idle_timeout_cancel: 0,
    network_drop: 0,
    high_tool_count: 0,
  };
}

function worseTone(a: StatusTone, b: StatusTone): StatusTone {
  return TONE_RANK[a] >= TONE_RANK[b] ? a : b;
}

function compareCallsChronologically(a: LlmCall, b: LlmCall): number {
  if (a.created_at_ms !== b.created_at_ms) return a.created_at_ms - b.created_at_ms;
  if (a.provider_call_index !== b.provider_call_index) return a.provider_call_index - b.provider_call_index;
  return a.call_id.localeCompare(b.call_id);
}

function sessionTone(
  errorCount: number,
  recoveredErrorCount: number,
  cancelledCount: number,
  issues: readonly HarnessIssue[],
): StatusTone {
  const unrecoveredErrors = Math.max(0, errorCount - recoveredErrorCount);
  if (unrecoveredErrors > 0 || issues.some((issue) => issue.severity === "bad")) return "bad";
  if (cancelledCount > 0 || recoveredErrorCount > 0 || issues.length > 0) return "warn";
  return "ok";
}

function analyzeSession(
  key: string,
  client: HarnessClient,
  conversationId: string,
  rawCalls: readonly LlmCall[],
): {
  session: SessionHealth;
  followupHits: number[];
  maxToolsInSession: number;
} {
  const calls = [...rawCalls].sort(compareCallsChronologically);
  const recoveredErrors = recoveredErrorIds(calls);
  const issueMap = new Map<HarnessIssueCode, HarnessIssue>();
  const addIssue = (code: HarnessIssueCode, severity: HarnessIssueSeverity, callId: string, detail: string) => {
    const existing = issueMap.get(code);
    if (existing) {
      existing.count += 1;
      existing.severity = existing.severity === "bad" || severity === "bad" ? "bad" : "warn";
      existing.callId = callId;
      existing.detail = detail;
    } else {
      issueMap.set(code, { code, severity, count: 1, callId, detail });
    }
  };

  let okCount = 0;
  let errorCount = 0;
  let recoveredErrorCount = 0;
  let unrecoveredNetworkDrops = 0;
  let cancelledCount = 0;
  let truncatedCount = 0;
  let auxiliaryCount = 0;
  let totalDurationMs = 0;
  let maxInputTokens: number | null = null;
  let maxToolsInSession = 0;
  let peakCacheHit: number | null = null;
  const chatCalls: LlmCall[] = [];
  const followupHits: number[] = [];

  for (const call of calls) {
    if (isSuccessStatus(call.status)) okCount += 1;
    else if (isErrorStatus(call.status)) {
      errorCount += 1;
      if (recoveredErrors.has(call.call_id)) recoveredErrorCount += 1;
    } else if (call.status === "cancelled") cancelledCount += 1;

    if (call.duration_ms !== null && Number.isFinite(call.duration_ms)) {
      totalDurationMs += call.duration_ms;
    }
    if (call.tool_count > maxToolsInSession) {
      maxToolsInSession = call.tool_count;
    }

    const truncated = call.finish_reason?.trim().toLowerCase() === "length";
    if (truncated) {
      truncatedCount += 1;
      addIssue("output_truncated", "warn", call.call_id, `finish_reason=length (${call.output_tokens ?? 0} out)`);
    }

    if (
      call.status === "cancelled"
      && call.duration_ms !== null
      && call.duration_ms >= IDLE_CANCEL_MIN_MS
      && call.duration_ms <= IDLE_CANCEL_MAX_MS
    ) {
      addIssue("idle_timeout_cancel", "bad", call.call_id, `${Math.round(call.duration_ms / 1000)}s cancelled`);
    }

    if (
      isErrorStatus(call.status)
      && (call.error_kind === "BYOK-NETWORK" || NETWORK_ERROR_PATTERN.test(call.error_message ?? ""))
    ) {
      const recovered = recoveredErrors.has(call.call_id);
      if (!recovered) unrecoveredNetworkDrops += 1;
      addIssue(
        "network_drop",
        recovered ? "warn" : "bad",
        call.call_id,
        recovered
          ? `${call.error_kind ?? "network"} · retried successfully`
          : call.error_kind ?? "network",
      );
    }

    if (isAuxiliaryCall(call)) {
      auxiliaryCount += 1;
    } else if (!recoveredErrors.has(call.call_id)) {
      chatCalls.push(call);
      const effectiveInput = effectiveInputTokens(call);
      if (effectiveInput !== null) {
        maxInputTokens = maxInputTokens === null ? effectiveInput : Math.max(maxInputTokens, effectiveInput);
      }
      if (effectiveInput !== null && effectiveInput >= CACHE_SAMPLE_MIN_INPUT && call.cache_read_tokens !== null) {
        const hit = clampHitRatio(call.cache_read_tokens, effectiveInput);
        peakCacheHit = peakCacheHit === null ? hit : Math.max(peakCacheHit, hit);
      }
    }
  }

  const firstChat = chatCalls[0] ?? calls[0];
  const firstTurnTools = firstChat?.tool_count ?? 0;
  const firstTurnInputTokens = firstChat ? effectiveInputTokens(firstChat) : null;
  if (chatCalls.length > 0 && chatCalls[0].tool_count >= highToolThreshold(client)) {
    addIssue("high_tool_count", "warn", chatCalls[0].call_id, `${chatCalls[0].tool_count} tools`);
  }

  const cacheSignals = new Set<string>();
  for (const call of chatCalls) {
    if ((call.cache_read_tokens ?? 0) > 0 || (call.cache_write_tokens ?? 0) > 0) {
      cacheSignals.add(`${call.provider_type}\u0000${call.model_id}`);
    }
  }
  const hasCacheSignal = (call: LlmCall) =>
    cacheSignals.has(`${call.provider_type}\u0000${call.model_id}`);

  for (let i = 1; i < chatCalls.length; i += 1) {
    const prev = chatCalls[i - 1];
    const curr = chatCalls[i];
    if (prev.provider_type !== curr.provider_type || prev.model_id !== curr.model_id) {
      continue;
    }

    const prevInput = effectiveInputTokens(prev);
    const currInput = effectiveInputTokens(curr);
    const cacheGap = curr.created_at_ms - prev.created_at_ms;
    const cacheTtl = /deepseek/i.test(curr.model_id) ? DEEPSEEK_CACHE_TTL_MS : CACHE_TTL_MS;
    const noCacheRead = (curr.cache_read_tokens ?? 0) === 0;
    // 超过缓存 TTL 后的首次调用没有命中，是到期重建，不是前缀被改写。
    const cacheExpired = noCacheRead && cacheGap > cacheTtl;
    // 上一轮本来就没有命中、这一轮开始写缓存，是首次建立缓存，不是骤降。
    const cacheEstablishing = (prev.cache_read_tokens ?? 0) === 0
      && noCacheRead
      && (curr.cache_write_tokens ?? 0) > 0;
    if (
      hasCacheSignal(curr)
      && prevInput !== null
      && prevInput >= FOLLOWUP_CACHE_MIN_INPUT
      && currInput !== null
      && currInput >= FOLLOWUP_CACHE_MIN_INPUT
      && curr.cache_read_tokens !== null
      // 客户端新开对话或重置上下文时 message_count 会回退；这不是前缀缓存失效。
      && curr.message_count >= prev.message_count
      && !cacheExpired
      && !cacheEstablishing
    ) {
      const hit = clampHitRatio(curr.cache_read_tokens, currInput);
      followupHits.push(hit);
      if (hit < PREFIX_CACHE_WARN_THRESHOLD) {
        addIssue("prefix_cache_drop", "warn", curr.call_id, `${Math.round(hit * 100)}%`);
      }
    }

    const prevReasoning = prev.reasoning_tokens ?? 0;
    if (
      isSuccessStatus(prev.status)
      && prevReasoning >= REASONING_REPLAY_MIN_TOKENS
      && prevInput !== null
      && currInput !== null
    ) {
      const sameRun = prev.run_id !== "" && curr.run_id !== "" && prev.run_id === curr.run_id;
      // 同一 run 内 reasoning 未回放时，输入只会因工具结果小幅增长；若输入反而大幅下降，
      // 那是上下文/历史被裁剪，交给 sharpDropSameDepth 判断。
      const missingGrowthInSameRun = sameRun
        && currInput >= prevInput - REASONING_REPLAY_GROWTH_TOLERANCE
        && currInput <= prevInput + REASONING_REPLAY_GROWTH_TOLERANCE;
      const sharpDropSameDepth = curr.message_count >= prev.message_count
        && currInput < prevInput * REASONING_REPLAY_DROP_RATIO;
      // 缓存仍接近全命中时，前缀（含上一轮 reasoning 载体）基本还在；
      // 输入下降更可能是客户端裁剪历史/并行上下文，而不是回放丢失。
      // 同一 run 内 reasoning 未回放时输入几乎不增长、缓存命中仍可能很高，
      // 因此这个豁免只能用于输入骤降，不能盖掉 same-run 的缺失增长判断。
      const prefixCacheIntact = curr.cache_read_tokens !== null
        && clampHitRatio(curr.cache_read_tokens, currInput) >= 0.9;
      if (missingGrowthInSameRun || (sharpDropSameDepth && !prefixCacheIntact)) {
        addIssue(
          "reasoning_replay_drop",
          "warn",
          curr.call_id,
          `${prevInput} -> ${currInput} (${prevReasoning} reasoning)`,
        );
      }
    }
  }

  const latest = calls[calls.length - 1];
  const issues = ISSUE_CODES.flatMap((code) => {
    const item = issueMap.get(code);
    return item ? [item] : [];
  });
  const avgFollowupCacheHit = followupHits.length > 0
    ? followupHits.reduce((sum, hit) => sum + hit, 0) / followupHits.length
    : null;
  const minFollowupCacheHit = followupHits.length > 0 ? Math.min(...followupHits) : null;

  return {
    session: {
      key,
      client,
      conversationId,
      modelLabel: latest.display_name || latest.model_id,
      latestCallId: latest.call_id,
      latestAtMs: latest.created_at_ms,
      turnCount: chatCalls.length > 0 ? chatCalls.length : calls.length,
      auxiliaryCount,
      okCount,
      errorCount,
      recoveredErrorCount,
      unrecoveredNetworkDrops,
      cancelledCount,
      truncatedCount,
      totalDurationMs,
      firstTurnTools,
      firstTurnInputTokens,
      maxInputTokens,
      avgFollowupCacheHit,
      peakCacheHit,
      minFollowupCacheHit,
      tone: sessionTone(errorCount, recoveredErrorCount, cancelledCount, issues),
      issues,
    },
    followupHits,
    maxToolsInSession,
  };
}

export function analyzeHarnessHealth(
  calls: readonly LlmCall[],
  options: AnalyzeHarnessHealthOptions = {},
): HarnessHealthReport {
  const window = options.window ?? "all";
  const nowMs = options.nowMs ?? Date.now();
  const minTimestampMs = window === "all" ? null : nowMs - WINDOW_DURATION_MS[window];
  const scoped = calls.filter(
    (call) =>
      isHarnessClient(call.client_source)
      && call.route === "local_byok"
      && (minTimestampMs === null || call.created_at_ms >= minTimestampMs),
  );
  const groups = new Map<string, { client: HarnessClient; conversationId: string; calls: LlmCall[] }>();

  for (const call of scoped) {
    const client = call.client_source as HarnessClient;
    const conversationId = call.conversation_id || call.run_id || call.call_id;
    const key = `${client}::${conversationId}`;
    const existing = groups.get(key);
    if (existing) existing.calls.push(call);
    else groups.set(key, { client, conversationId, calls: [call] });
  }

  const analyzedSessions: SessionHealth[] = [];
  const clientAggregates = new Map<HarnessClient, {
    sessions: SessionHealth[];
    followupHits: number[];
    maxToolCount: number;
  }>();
  for (const client of HARNESS_CLIENTS) {
    clientAggregates.set(client, { sessions: [], followupHits: [], maxToolCount: 0 });
  }

  for (const [key, group] of groups) {
    const { session, followupHits, maxToolsInSession } = analyzeSession(
      key,
      group.client,
      group.conversationId,
      group.calls,
    );
    analyzedSessions.push(session);
    const agg = clientAggregates.get(group.client)!;
    agg.sessions.push(session);
    agg.followupHits.push(...followupHits);
    agg.maxToolCount = Math.max(agg.maxToolCount, maxToolsInSession);
  }

  const clients: ClientHealthSummary[] = HARNESS_CLIENTS.map((client) => {
    const agg = clientAggregates.get(client)!;
    agg.sessions.sort((a, b) => b.latestAtMs - a.latestAtMs);
    const issueCounts = emptyIssueCounts();
    let auxiliaryCalls = 0;
    let okCalls = 0;
    let errorCalls = 0;
    let recoveredErrorCalls = 0;
    let unrecoveredNetworkDrops = 0;
    let cancelledCalls = 0;
    let truncatedCalls = 0;
    let peakCacheHit: number | null = null;
    let latestAtMs: number | null = null;

    for (const session of agg.sessions) {
      auxiliaryCalls += session.auxiliaryCount;
      okCalls += session.okCount;
      errorCalls += session.errorCount;
      recoveredErrorCalls += session.recoveredErrorCount;
      unrecoveredNetworkDrops += session.unrecoveredNetworkDrops;
      cancelledCalls += session.cancelledCount;
      truncatedCalls += session.truncatedCount;
      if (session.peakCacheHit !== null) {
        peakCacheHit = peakCacheHit === null ? session.peakCacheHit : Math.max(peakCacheHit, session.peakCacheHit);
      }
      if (latestAtMs === null || session.latestAtMs > latestAtMs) {
        latestAtMs = session.latestAtMs;
      }
      for (const issue of session.issues) {
        issueCounts[issue.code] += issue.count;
      }
    }

    // 卡片总状态反映当前健康度（最新会话已恢复健康则转绿），历史失败仍在计数和标签里保留可见。
    const tone: StatusTone = agg.sessions.length > 0 ? agg.sessions[0].tone : "idle";
    const totalCalls = scoped.filter((call) => call.client_source === client).length;

    const avgFollowupCacheHit = agg.followupHits.length > 0
      ? agg.followupHits.reduce((sum, hit) => sum + hit, 0) / agg.followupHits.length
      : null;

    return {
      client,
      tone,
      sessionCount: agg.sessions.length,
      totalCalls,
      auxiliaryCalls,
      okCalls,
      errorCalls,
      recoveredErrorCalls,
      unrecoveredNetworkDrops,
      cancelledCalls,
      truncatedCalls,
      successRate: totalCalls > 0 ? okCalls / totalCalls : null,
      avgFollowupCacheHit,
      peakCacheHit,
      maxToolCount: agg.maxToolCount,
      latestAtMs,
      issueCounts,
    };
  });

  analyzedSessions.sort((a, b) => b.latestAtMs - a.latestAtMs);

  let overallTone: StatusTone = "idle";
  for (const summary of clients) {
    overallTone = worseTone(overallTone, summary.tone);
  }

  return {
    analyzedCalls: scoped.length,
    clients,
    sessions: analyzedSessions,
    overallTone,
  };
}

function formatRatio(value: number | null): string {
  return value === null ? "-" : `${(value * 100).toFixed(1)}%`;
}

export function formatHarnessHealthMarkdown(
  report: HarnessHealthReport,
  labels: HarnessMarkdownLabels = {},
): string {
  const clientName = (client: HarnessClient) => labels.clientNames?.[client] ?? DEFAULT_CLIENT_NAMES[client];
  const issueName = (code: HarnessIssueCode) => labels.issueNames?.[code] ?? DEFAULT_ISSUE_NAMES[code];
  const toneName = (tone: StatusTone) => labels.toneNames?.[tone] ?? tone;
  const heading = labels.heading
    ? labels.heading(report.analyzedCalls)
    : `## 四端 Harness 健康诊断（样本 ${report.analyzedCalls} 条）`;
  const tableHeader = labels.tableHeader
    ?? "| 客户端 | 状态 | 成功/总调用 | 失败/取消 | 续轮缓存 | 峰值缓存 | 最大工具数 | 告警 |";
  const recentHeading = labels.recentSessionsHeading ?? "### 最近关键会话";
  const formatTurns = labels.turnsLabel ?? ((turns: number) => `${turns} turns`);
  const formatCallRef = labels.callRef ?? ((callId: string) => `call \`${callId}\``);
  const formatRecovered = labels.recoveredLabel ?? ((count: number) => `（重试恢复 ${count}）`);

  const lines: string[] = [
    heading,
    "",
    tableHeader,
    "| --- | --- | --- | --- | --- | --- | --- | --- |",
  ];

  for (const client of report.clients) {
    const activeIssues = ISSUE_CODES
      .filter((code) => client.issueCounts[code] > 0)
      .map((code) => `${issueName(code)}×${client.issueCounts[code]}`)
      .join(", ");
    const recovered = client.recoveredErrorCalls > 0
      ? formatRecovered(client.recoveredErrorCalls)
      : "";
    lines.push(
      `| ${clientName(client.client)} | ${toneName(client.tone)} | ${client.okCalls}/${client.totalCalls} | ${client.errorCalls}${recovered}/${client.cancelledCalls} | ${formatRatio(client.avgFollowupCacheHit)} | ${formatRatio(client.peakCacheHit)} | ${client.maxToolCount} | ${activeIssues || "-"} |`,
    );
  }

  const highlighted = report.sessions.filter((session) => session.tone !== "ok" || session.issues.length > 0);
  const sampleSessions = (highlighted.length > 0 ? highlighted : report.sessions).slice(0, 6);
  if (sampleSessions.length > 0) {
    lines.push("", recentHeading);
    for (const session of sampleSessions) {
      const issueText = session.issues.length > 0
        ? `${session.issues.map((issue) => `${issueName(issue.code)}×${issue.count}`).join(", ")}${session.recoveredErrorCount > 0 ? formatRecovered(session.recoveredErrorCount) : ""}`
        : session.recoveredErrorCount > 0
          ? `${toneName(session.tone)}${formatRecovered(session.recoveredErrorCount)}`
          : toneName(session.tone);
      lines.push(
        `- [${clientName(session.client)}] ${session.modelLabel} · ${formatTurns(session.turnCount)} · KV ${formatRatio(session.avgFollowupCacheHit)} / peak ${formatRatio(session.peakCacheHit)} · ${issueText} (${formatCallRef(session.latestCallId)})`,
      );
    }
  }

  return lines.join("\n");
}
