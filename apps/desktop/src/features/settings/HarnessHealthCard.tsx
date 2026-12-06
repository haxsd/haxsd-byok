import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useI18n } from "../../i18n/store";
import { api, type LlmCall } from "../../shared/api";
import { Button } from "../../shared/ui/Button";
import { EmptyState } from "../../shared/ui/EmptyState";
import { Icon } from "../../shared/ui/Icon";
import { Segmented } from "../../shared/ui/Segmented";
import { StatusPill, type StatusTone } from "../../shared/ui/StatusPill";
import { TitledCard } from "../../shared/ui/TitledCard";
import { activityIcon, copyIcon, externalLinkIcon, refreshIcon } from "../../shared/ui/icons";
import { useMessage } from "../../shared/ui/message";
import { callClientLabel } from "../../shared/utils/callStatus";
import { formatCompactInteger } from "../../shared/utils/numberFormat";
import { formatDuration, formatRelativeTime } from "../../shared/utils/relativeTime";
import { loadWhenVisible } from "../../shared/utils/visibleLoad";
import {
  analyzeHarnessHealth,
  formatHarnessHealthMarkdown,
  HARNESS_CLIENTS,
  MAX_RECENT_SESSIONS,
  type HarnessClient,
  type HarnessIssueCode,
  type HarnessTimeWindow,
} from "./harnessHealth";
import { loadHarnessHealthCalls } from "./settingsLoaders";
import styles from "./HarnessHealthCard.module.scss";

type ClientFilter = "all" | HarnessClient;

const ALL_ISSUE_CODES: readonly HarnessIssueCode[] = [
  "network_drop",
  "idle_timeout_cancel",
  "output_truncated",
  "prefix_cache_drop",
  "reasoning_replay_drop",
  "high_tool_count",
];

function toneLabel(tone: StatusTone): string {
  switch (tone) {
    case "ok": return t("健康");
    case "warn": return t("需关注");
    case "bad": return t("异常");
    case "idle": return t("暂无样本");
    default: return tone;
  }
}

function issueLabel(code: HarnessIssueCode): string {
  switch (code) {
    case "prefix_cache_drop": return t("前缀缓存骤降");
    case "reasoning_replay_drop": return t("推理回放疑似丢失");
    case "output_truncated": return t("输出触发上限截断");
    case "idle_timeout_cancel": return t("疑似 5 分钟空闲取消");
    case "network_drop": return t("网络或上游断流");
    case "high_tool_count": return t("首轮工具过多");
  }
}

function formatPercent(value: number | null): string {
  return value === null ? "-" : `${(value * 100).toFixed(1)}%`;
}

/**
 * 开发者模式下的四端 Harness 健康诊断卡片。
 *
 * 复用现有最近调用列表，在纯前端侧汇总 Grok Build / Claude / Devin / Codex 的成功率、
 * 多轮 KV 前缀缓存命中率、推理回放一致性与断流/截断信号；`visible` 为 false 时不发请求。
 */
export function HarnessHealthCard({ visible }: { visible: boolean }) {
  const { locale } = useI18n();
  const message = useMessage();
  const [calls, setCalls] = useState<LlmCall[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState<ClientFilter>("all");
  const [windowRange, setWindowRange] = useState<HarnessTimeWindow>("24h");
  const [nowMs, setNowMs] = useState(() => Date.now());
  const manualControllerRef = useRef<AbortController | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    let cancelled = false;
    if (visible) {
      setLoading(true);
      setError(null);
    }
    void loadWhenVisible(visible, () => loadHarnessHealthCalls(controller.signal))
      .then((rows) => {
        if (!cancelled && rows) {
          setCalls(rows);
          setNowMs(Date.now());
        }
      })
      .catch((cause) => {
        if (!cancelled && !controller.signal.aborted) {
          setError(cause instanceof Error ? cause.message : String(cause));
        }
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
      controller.abort();
      manualControllerRef.current?.abort();
    };
  }, [visible]);

  const refresh = useCallback(async () => {
    manualControllerRef.current?.abort();
    const controller = new AbortController();
    manualControllerRef.current = controller;
    setLoading(true);
    setError(null);
    try {
      const rows = await loadHarnessHealthCalls(controller.signal);
      if (!controller.signal.aborted) {
        setCalls(rows);
        setNowMs(Date.now());
      }
    } catch (cause) {
      if (!controller.signal.aborted) {
        setError(cause instanceof Error ? cause.message : String(cause));
      }
    } finally {
      if (!controller.signal.aborted) setLoading(false);
    }
  }, []);

  const report = useMemo(
    () => analyzeHarnessHealth(calls, { window: windowRange, nowMs }),
    [calls, windowRange, nowMs],
  );
  const filteredSessions = useMemo(
    () => (filter === "all" ? report.sessions : report.sessions.filter((session) => session.client === filter)).slice(0, MAX_RECENT_SESSIONS),
    [filter, report.sessions],
  );

  const clientOptions = useMemo(
    () => [
      { value: "all" as const, label: t("全部") },
      ...HARNESS_CLIENTS.map((client) => ({ value: client, label: callClientLabel(client) })),
    ],
    [locale],
  );

  const windowOptions = useMemo(
    () => [
      { value: "6h" as const, label: t("最近 6 小时") },
      { value: "24h" as const, label: t("最近 24 小时") },
      { value: "all" as const, label: t("每端最近 200 条") },
    ],
    [locale],
  );

  const copyReport = async () => {
    try {
      const text = formatHarnessHealthMarkdown(report, {
        clientNames: {
          cursor: callClientLabel("cursor"),
          claude: callClientLabel("claude"),
          devin: callClientLabel("devin"),
          codex: callClientLabel("codex"),
        },
        issueNames: {
          prefix_cache_drop: issueLabel("prefix_cache_drop"),
          reasoning_replay_drop: issueLabel("reasoning_replay_drop"),
          output_truncated: issueLabel("output_truncated"),
          idle_timeout_cancel: issueLabel("idle_timeout_cancel"),
          network_drop: issueLabel("network_drop"),
          high_tool_count: issueLabel("high_tool_count"),
        },
        toneNames: {
          ok: toneLabel("ok"),
          warn: toneLabel("warn"),
          bad: toneLabel("bad"),
          idle: toneLabel("idle"),
        },
        heading: (analyzedCalls) => t("## 四端 Harness 健康诊断（样本 {count} 条）", { count: analyzedCalls }),
        tableHeader: t("| 客户端 | 状态 | 成功/总调用 | 失败/取消 | 续轮缓存 | 峰值缓存 | 最大工具数 | 告警 |"),
        recentSessionsHeading: t("### 最近关键会话"),
        turnsLabel: (turns) => t("{count} 轮", { count: turns }),
        callRef: (callId) => `${t("调用")} \`${callId}\``,
        recoveredLabel: (count) => t("（重试恢复 {count}）", { count }),
      });
      await api.copyCursorText(text);
      message(t("Harness 诊断报告已复制"));
    } catch (cause) {
      message.error(cause);
    }
  };

  const openCall = async (callId: string) => {
    try {
      await api.openCallDetails(callId);
    } catch (cause) {
      message.error(cause);
    }
  };

  return <TitledCard
    title={t("四端 Harness 健康诊断")}
    description={t("按四端各取最近 200 条调用，汇总缓存命中、推理回放与断流风险")}
    icon={activityIcon}
    badge={<StatusPill tone={report.overallTone}>{toneLabel(report.overallTone)}</StatusPill>}
    collapsible
    defaultExpanded
    storageKey="settings-harness-health"
  >
    <div className={styles.body}>
      <div className={styles.toolbar}>
        <div className={styles.filters}>
          <Segmented
            value={filter}
            options={clientOptions}
            ariaLabel={t("按客户端筛选")}
            onChange={setFilter}
          />
          <Segmented
            value={windowRange}
            options={windowOptions}
            ariaLabel={t("按时间范围筛选")}
            onChange={(value) => {
              setWindowRange(value);
              setNowMs(Date.now());
            }}
          />
        </div>
        <div className={styles.actions}>
          <Button size="small" disabled={loading} onClick={() => void refresh()}>
            <Icon icon={refreshIcon} size="1em" />
            {loading ? t("刷新中…") : t("刷新")}
          </Button>
          <Button size="small" disabled={loading && calls.length === 0} onClick={() => void copyReport()}>
            <Icon icon={copyIcon} size="1em" />
            {t("复制诊断报告")}
          </Button>
        </div>
      </div>

      {error && <div className={styles.inlineError} role="alert">{error}</div>}

      <div className={styles.summaryGrid}>
        {report.clients.map((summary) => {
          const activeIssues = ALL_ISSUE_CODES.filter((code) => summary.issueCounts[code] > 0);
          const selected = filter === summary.client;
          return <button
            key={summary.client}
            type="button"
            className={styles.clientTile}
            aria-pressed={selected}
            onClick={() => setFilter(selected ? "all" : summary.client)}
          >
            <div className={styles.tileHeader}>
              <strong>{callClientLabel(summary.client)}</strong>
              <StatusPill tone={summary.tone}>{toneLabel(summary.tone)}</StatusPill>
            </div>
            <div className={styles.metrics}>
              <div className={styles.metric}>
                <span>{t("成功 / 总调用")}</span>
                <strong>{`${summary.okCalls} / ${summary.totalCalls}`}</strong>
              </div>
              <div className={styles.metric}>
                <span>{t("失败 / 取消")}</span>
                <strong>{`${summary.errorCalls} / ${summary.cancelledCalls}`}</strong>
              </div>
              <div className={styles.metric}>
                <span>{t("续轮缓存命中")}</span>
                <strong>{formatPercent(summary.avgFollowupCacheHit)}</strong>
              </div>
              <div className={styles.metric}>
                <span>{t("峰值缓存 / 工具")}</span>
                <strong>{`${formatPercent(summary.peakCacheHit)} · ${summary.maxToolCount}`}</strong>
              </div>
            </div>
            {(activeIssues.length > 0 || summary.recoveredErrorCalls > 0) && <div className={styles.tileIssues}>
              {activeIssues.map((code) => <StatusPill
                key={code}
                tone={code === "idle_timeout_cancel"
                  || (code === "network_drop" && summary.unrecoveredNetworkDrops > 0)
                  ? "bad"
                  : "warn"}
              >
                {`${issueLabel(code)} ×${summary.issueCounts[code]}`}
              </StatusPill>)}
              {summary.recoveredErrorCalls > 0 && <StatusPill tone="warn">
                {t("重试恢复 ×{count}", { count: summary.recoveredErrorCalls })}
              </StatusPill>}
            </div>}
          </button>;
        })}
      </div>

      <div className={styles.sectionHeader}>
        <strong>{t("最近会话诊断")}</strong>
        <small>{t("已分析 {calls} 条本地调用，展示 {sessions} 个会话", {
          calls: report.analyzedCalls,
          sessions: filteredSessions.length,
        })}</small>
      </div>

      {report.analyzedCalls === 0 && !loading && (
        <EmptyState
          compact
          icon={activityIcon}
          title={t("暂无四端本地调用样本")}
          description={t("在 Grok Build、Claude、Devin 或 Codex 发起本地模型请求后，点击刷新即可生成诊断。")}
        />
      )}

      {report.analyzedCalls > 0 && filteredSessions.length === 0 && (
        <div className={styles.emptyNote}>{t("当前筛选客户端暂无会话样本。")}</div>
      )}

      {filteredSessions.length > 0 && <div className={styles.sessionList}>
        {filteredSessions.map((session) => <div key={session.key} className={styles.sessionRow}>
          <div className={styles.sessionTop}>
            <div className={styles.sessionTitle}>
              <StatusPill tone={session.tone}>{callClientLabel(session.client)}</StatusPill>
              <strong>{session.modelLabel}</strong>
              <span>{t("{turns} 轮 · 耗时 {duration} · {time}", {
                turns: session.turnCount,
                duration: formatDuration(session.totalDurationMs),
                time: formatRelativeTime(session.latestAtMs, locale),
              })}</span>
            </div>
            <Button size="small" onClick={() => void openCall(session.latestCallId)}>
              <Icon icon={externalLinkIcon} size="1em" />
              {t("查看末次调用")}
            </Button>
          </div>
          <div className={styles.sessionStats}>
            <span>{t("成功/失败/取消：{ok}/{err}/{cancel}", {
              ok: session.okCount,
              err: session.errorCount,
              cancel: session.cancelledCount,
            })}</span>
            {session.recoveredErrorCount > 0 && (
              <span>{t("{count} 次失败已重试成功", { count: session.recoveredErrorCount })}</span>
            )}
            <span>{t("续轮缓存：{avg}（峰值 {peak}）", {
              avg: formatPercent(session.avgFollowupCacheHit),
              peak: formatPercent(session.peakCacheHit),
            })}</span>
            <span>{t("首轮工具：{tools}", { tools: session.firstTurnTools })}</span>
            {session.maxInputTokens !== null && (
              <span>{t("最大输入：{tokens}", { tokens: formatCompactInteger(session.maxInputTokens) })}</span>
            )}
          </div>
          {session.issues.length > 0 && <div className={styles.sessionIssues}>
            {session.issues.map((issue) => <StatusPill key={issue.code} tone={issue.severity} title={issue.detail}>
              {`${issueLabel(issue.code)} ×${issue.count}`}
            </StatusPill>)}
          </div>}
        </div>)}
      </div>}
    </div>
  </TitledCard>;
}
