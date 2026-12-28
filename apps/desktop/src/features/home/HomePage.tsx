import { useEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate } from "react-router-dom";
import { pluginText, configuredPluginModels, type Overview, type OverviewTokenUsageBucket } from "../../shared/api";
import { callClientLabel } from "../../shared/utils/callStatus";
import { requestRangeOverview } from "./overview/rangeOverviewRequest";
import { ContributionCalendarChart } from "./charts/ContributionCalendarChart";
import { DailyTokenUsageChart } from "./charts/DailyTokenUsageChart";
import { HomeMetrics } from "./metrics/HomeMetrics";
import { fetchHourlyUsage, sumHourlyCost } from "./metrics/peakOffPeakPricing";
import { currencyOf } from "./metrics/tokenCost";
import { PageContent } from "../../shell/layout/PageContent";
import type { VirtualPageSection } from "../../shell/layout/VirtualPage";
import { ModelUsageList } from "./overview/ModelUsageList";
import { bucketStart, bucketStats, callsPerBucket, modelUsage, modelUsageFilterKey, peakDay, sumStats } from "./overview/overviewStats";
import { RecentCalls } from "./overview/RecentCalls";
import { OverviewTimeRangeFilter, type OverviewRangePreset, type QuickPreset } from "./overview/OverviewTimeRangeFilter";
import { PageActions } from "../../shell/PageActions";
import { appStore, useAppStoreSelector } from "../../shared/store/appStore";
import { saveUiPreferences, useUiPreferences } from "../../shared/store/uiPreferences";
import { formatTimeInput, parseTimeInput } from "../../shared/utils/parseTimeInput";
import { modelProviderName } from "../../shared/utils/modelProvider";
import { formatCompactInteger } from "../../shared/utils/numberFormat";
import { PageTitle } from "../../shared/ui/PageTitle";
import { Button } from "../../shared/ui/Button";
import { TitledCard } from "../../shared/ui/TitledCard";
import { EmptyState } from "../../shared/ui/EmptyState";
import { claudeIcon, flatColorOrganizationIcon, openAiIcon, flatColorAreaChartIcon } from "../../shared/ui/icons";
import { useI18n } from "../../i18n/store";
import { visibleHarnessClients } from "../harness/harnessClients";
import styles from "./HomePage.module.scss";

type TimeRange = { startMs: number; endMs: number };

const CALENDAR_DAYS = 365;
const DAY_MS = 24 * 60 * 60_000;
const OVERVIEW_REFRESH_INTERVAL_MS = 2_000;
/// 区间概览（整段 token 聚合 + 日粒度的小时分桶）比"最近调用"贵得多：
/// 每 2 秒重算一遍会把服务端读 IO 按 15 倍放大。实时刷新只给调用列表，
/// 区间卡片按这个间隔推进；焦点/可见性回来时强制刷新一次。
const RANGE_REFRESH_INTERVAL_MS = 30_000;

function localDateKey(ms: number) {
  const date = new Date(ms);
  const year = date.getFullYear();
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${year}-${month}-${day}`;
}

function contributionCalendarData(overview: Overview, endMs: number) {
  const tokensByDate = new Map<string, number>();
  for (const bucket of overview.token_usage_series) {
    const date = localDateKey(bucket.bucket_start_ms);
    const tokens = bucket.input_tokens + bucket.cache_read_tokens + bucket.cache_write_tokens + bucket.output_tokens;
    tokensByDate.set(date, (tokensByDate.get(date) ?? 0) + tokens);
  }
  const lastDay = new Date(Math.max(0, endMs - 1));
  lastDay.setHours(0, 0, 0, 0);
  const firstDayMs = lastDay.getTime() - (CALENDAR_DAYS - 1) * DAY_MS;
  return Array.from({ length: CALENDAR_DAYS }, (_, offset) => {
    const date = localDateKey(firstDayMs + offset * DAY_MS);
    return { date, tokens: tokensByDate.get(date) ?? 0 };
  });
}

function presetRange(preset: Exclude<OverviewRangePreset, "custom">, now = new Date()): TimeRange {
  const endMs = now.getTime();
  if (preset === "today") {
    const start = new Date(now);
    start.setHours(0, 0, 0, 0);
    return { startMs: start.getTime(), endMs };
  }
  if (preset === "month") {
    const start = new Date(now);
    start.setMonth(start.getMonth() - 1);
    return { startMs: start.getTime(), endMs };
  }
  const duration = preset === "ten-minutes" ? 10 * 60_000
    : preset === "hour" ? 60 * 60_000
    : 7 * 24 * 60 * 60_000;
  return { startMs: now.getTime() - duration, endMs };
}


export function HomePage() {
  const overview = useAppStoreSelector((state) => state.overview);
  const calls = useAppStoreSelector((state) => state.calls);
  const busy = useAppStoreSelector((state) => state.busy);
  const models = useAppStoreSelector((state) => state.models);
  const modelsLoaded = useAppStoreSelector((state) => state.modelsLoaded);
  const plugins = useAppStoreSelector((state) => state.plugins);
  const pricing = useAppStoreSelector((state) => state.pricing);
  const offline = useAppStoreSelector((state) => state.offline);
  const theme = useAppStoreSelector((state) => state.theme);
  const { locale } = useI18n();
  const navigate = useNavigate();
  const location = useLocation();
  const uiPreferences = useUiPreferences();
  const onboardingDismissed = uiPreferences.disclosure?.["home-onboarding-dismissed"] === true;
  const pluginModelCount = useMemo(() => configuredPluginModels(plugins).length, [plugins]);
  const hasAnyModel = models.length > 0 || pluginModelCount > 0;
  const [preset, setPreset] = useState<OverviewRangePreset>("today");
  const [quick, setQuick] = useState<QuickPreset | null>(null);
  const [customRange, setCustomRange] = useState<TimeRange | null>(null);
  const [customOpen, setCustomOpen] = useState(false);
  const [customStart, setCustomStart] = useState("");
  const [customEnd, setCustomEnd] = useState("");
  const [selectedModels, setSelectedModels] = useState<string[]>([]);
  const [appliedModels, setAppliedModels] = useState<string[]>([]);
  // 客户端筛选是单选："" 表示全部客户端，其余值直接对应 `client_source`。
  const [selectedClient, setSelectedClient] = useState("");
  const [appliedClient, setAppliedClient] = useState("");
  const [rangeOverview, setRangeOverview] = useState<Overview | null>(null);
  const [loadedRange, setLoadedRange] = useState<TimeRange | null>(null);
  const [rangeError, setRangeError] = useState<string | null>(null);
  const [rangeBusy, setRangeBusy] = useState(false);
  const rangeBusyRef = useRef(false);
  const [refreshVersion, setRefreshVersion] = useState(0);
  const [pricingSeries, setPricingSeries] = useState<OverviewTokenUsageBucket[] | null>(null);
  const [pricingSource, setPricingSource] = useState<TimeRange | null>(null);
  const [pricingFailure, setPricingFailure] = useState<"range" | "read" | null>(null);
  // 概览默认范围只在首次进入时从「今日」开始；不再在切回页面时强行重置，
  // 避免用户改完定价返回概览时丢掉刚选的时间范围与筛选。
  const firstHarnessPath = visibleHarnessClients(uiPreferences.visibleHarnessClients)[0]?.path ?? "/harness/cursor";
  const selectedRange = preset === "custom" ? customRange : presetRange(preset);

  useEffect(() => {
    setRangeOverview(null);
    setLoadedRange(null);
    setRangeError(null);
  }, [preset, customRange, appliedModels, appliedClient]);

  useEffect(() => {
    if (!selectedRange) return;
    rangeBusyRef.current = true;
    setRangeBusy(true);
    // 区间请求的代际管理在 rangeOverviewRequest.ts：快速切换尺度/刷新时 abort 上一发，
    // 并且让旧的那一发回来后不再落地（失败时清掉区间数据并留下错误：`overview` 是全量
    // 数据，拿它兜底会把"近30天"的徽标挂到全量数字上——宁可什么都不显示，也不能显示
    // 错口径的数字）。
    return requestRangeOverview({ range: selectedRange, modelHashes: appliedModels, clientSource: appliedClient || undefined }, {
      onLoaded: (next, range) => {
        setRangeOverview(next);
        setLoadedRange(range);
        setRangeError(null);
      },
      onFailed: (message) => {
        setRangeOverview(null);
        setRangeError(message);
      },
      onSettled: () => {
        rangeBusyRef.current = false;
        setRangeBusy(false);
      },
    });
    // overview 只在渲染里当兜底数据用，不参与这次请求；把它列进依赖会让每次
    // store 刷新都重复抓同一段范围。
  }, [preset, customRange, refreshVersion, appliedModels, appliedClient]);

  useEffect(() => {
    if (location.pathname !== "/") return;
    let disposed = false;
    let lastRangeRefreshMs = 0;
    const refreshCurrentRange = (force = false) => {
      if (disposed || document.visibilityState !== "visible") return;
      void appStore.refreshCalls();
      const now = Date.now();
      const due = force || now - lastRangeRefreshMs >= RANGE_REFRESH_INTERVAL_MS;
      if (due && !rangeBusyRef.current) {
        lastRangeRefreshMs = now;
        setRefreshVersion((version) => version + 1);
      }
    };
    const refreshOnReturn = () => {
      if (disposed || document.visibilityState !== "visible") return;
      // The range cards and recent calls are the live preview. The year calendar is
      // all-time data and does not need to be recomputed on every two-second tick.
      void appStore.refreshOverview();
      refreshCurrentRange(true);
    };
    const interval = window.setInterval(() => refreshCurrentRange(), OVERVIEW_REFRESH_INTERVAL_MS);
    window.addEventListener("focus", refreshOnReturn);
    document.addEventListener("visibilitychange", refreshOnReturn);
    return () => {
      disposed = true;
      window.clearInterval(interval);
      window.removeEventListener("focus", refreshOnReturn);
      document.removeEventListener("visibilitychange", refreshOnReturn);
    };
  }, [location.pathname]);

  // Sub-day bins already retain model identity and correct pricing periods.
  // Day bins need hour-level reads, using the exact same accepted time range.
  useEffect(() => {
    setPricingSeries(null);
    setPricingSource(null);
    setPricingFailure(null);
    if (!loadedRange || rangeOverview?.token_usage_granularity !== "day") return;
    let active = true;
    void fetchHourlyUsage(loadedRange, appliedModels, appliedClient || undefined)
      .then(series => {
        if (active) {
          setPricingSeries(series);
          setPricingSource(loadedRange);
        }
      })
      .catch((cause: unknown) => {
        // 区间超出取数上限是客户端自己的限制，不能说成"用量读取失败"。
        if (active) setPricingFailure(cause instanceof RangeError ? "range" : "read");
      });
    return () => { active = false; };
  }, [rangeOverview, loadedRange, appliedModels, appliedClient]);

  const filteredOverview = rangeOverview ?? overview;
  const hasActiveFilter = appliedClient !== "" || appliedModels.length > 0;
  const granularity = filteredOverview.token_usage_granularity;
  const dailyTokenUsage = useMemo(() => filteredOverview.token_usage_series.map((bucket) => ({
    bucketStartMs: bucket.bucket_start_ms,
    inputTokens: bucket.input_tokens,
    cacheReadTokens: bucket.cache_read_tokens,
    cacheWriteTokens: bucket.cache_write_tokens,
    outputTokens: bucket.output_tokens,
  })), [filteredOverview.token_usage_series]);
  // The calendar is labelled as the past year, so it reads the unfiltered overview.
  // Feeding it the range-filtered series left eleven of the twelve months empty
  // whenever a short range was selected, which is the default.
  const todayKey = localDateKey(Date.now());
  const contribution = useMemo(() => contributionCalendarData(overview, Date.now()), [overview, todayKey]);
  const metrics = {
    llmCalls: filteredOverview.metrics.llm_calls,
    successfulCalls: filteredOverview.metrics.successful_calls,
    failedCalls: filteredOverview.metrics.failed_calls,
    tokenUsage: filteredOverview.metrics.token_usage,
    promptTokens: filteredOverview.metrics.prompt_tokens,
    cacheReadTokens: filteredOverview.metrics.cache_read_tokens,
    cacheWriteTokens: filteredOverview.metrics.cache_write_tokens,
  };
  const currency = currencyOf(locale);
  const pricingInput = !rangeOverview ? null : granularity === "day" ? (pricingSource === loadedRange ? pricingSeries : null) : rangeOverview.token_usage_series;
  const estimate = useMemo(() => pricingInput === null ? null : sumHourlyCost(pricingInput, pricing, currency), [pricingInput, pricing, currency]);
  const costs = useMemo(() => {
    const result = new Map<number, number>();
    for (const hour of estimate?.hours ?? []) {
      const start = bucketStart(hour.bucket_start_ms, granularity);
      result.set(start, (result.get(start) ?? 0) + hour.cost);
    }
    return result;
  }, [estimate, granularity]);
  const stats = useMemo(() => bucketStats(filteredOverview.token_usage_series, costs), [filteredOverview.token_usage_series, costs]);
  const callCounts = useMemo(() => callsPerBucket(filteredOverview.token_usage_series), [filteredOverview.token_usage_series]);
  const modelRows = useMemo(() => estimate ? estimate.models.map(row => ({ ...row, share: estimate.totalTokens > 0 ? row.tokens / estimate.totalTokens : 0 })) : modelUsage(filteredOverview.token_usage_series), [estimate, filteredOverview.token_usage_series]);
  const totals = useMemo(() => sumStats(stats), [stats]);
  const busiest = useMemo(() => peakDay(stats), [stats]);
  const rangeIsEmpty = stats.length > 0 && stats.every((stat) => stat.totalTokens === 0);

  const openCustom = (open: boolean) => {
    if (open && !customStart && !customEnd) {
      const now = new Date();
      setCustomEnd(formatTimeInput(now));
      setCustomStart(formatTimeInput(new Date(now.getTime() - 60 * 60_000)));
    }
    setCustomOpen(open);
  };
  const applyCustom = () => {
    const startMs = parseTimeInput(customStart);
    const endMs = parseTimeInput(customEnd);
    if (startMs === null || endMs === null || startMs >= endMs) return;
    setCustomRange({ startMs, endMs });
    setAppliedModels(selectedModels);
    setAppliedClient(selectedClient);
    setQuick(null);
    setPreset("custom");
    setCustomOpen(false);
  };
  const selectQuick = (durationMs: number) => {
    const end = new Date();
    const start = new Date(end.getTime() - durationMs);
    setCustomStart(formatTimeInput(start));
    setCustomEnd(formatTimeInput(end));
    setCustomRange({ startMs: start.getTime(), endMs: end.getTime() });
    setAppliedModels(selectedModels);
    setAppliedClient(selectedClient);
    setQuick(durationMs === 4 * 60 * 60_000 ? "four-hours" : "twenty-four-hours");
    setPreset("custom");
    setCustomOpen(false);
  };
  const selectPreset = (value: Exclude<OverviewRangePreset, "custom">) => {
    setAppliedModels(selectedModels);
    setAppliedClient(selectedClient);
    setPreset(value);
    setQuick(null);
    setCustomOpen(false);
  };
  // 客户端与模型筛选不再绑在「应用」按钮上：弹窗里一点选就立即生效，
  // 不必为了看某个模型的用量去改时间范围或关窗。
  const selectModels = (next: string[]) => {
    setSelectedModels(next);
    setAppliedModels(next);
  };
  const selectClient = (next: string) => {
    const normalized = next === "all" ? "" : next;
    setSelectedClient(normalized);
    setAppliedClient(normalized);
  };
  const clearFilters = () => {
    setSelectedModels([]);
    setAppliedModels([]);
    setSelectedClient("");
    setAppliedClient("");
    setQuick(null);
    setCustomOpen(false);
    if (preset === "custom") {
      setPreset("today");
      setCustomRange(null);
    }
  };
  /** 图表和日历都支持把范围收到一个时间点上，这样「哪一天用的多」可以直接追问。 */
  const zoomToRange = (startMs: number, endMs: number) => {
    setCustomStart(formatTimeInput(new Date(startMs)));
    setCustomEnd(formatTimeInput(new Date(endMs)));
    setCustomRange({ startMs, endMs });
    setAppliedModels(selectedModels);
    setAppliedClient(selectedClient);
    setQuick(null);
    setPreset("custom");
  };
  const refresh = async () => {
    await appStore.refresh();
    setRefreshVersion((version) => version + 1);
  };
  const iconFor = (type: string) => type === "anthropic" ? claudeIcon : openAiIcon;
  const modelOptions = [
    ...models.map((model) => ({
      value: model.model_hash,
      label: model.display_name,
      group: modelProviderName(model),
      icon: iconFor(model.type),
    })),
    ...plugins.flatMap((plugin) => plugin.providers.flatMap((provider) =>
      provider.configured ? provider.models.filter((model) => model.enabled).map((model) => ({
        value: model.id,
        label: model.displayName,
        group: pluginText(provider.displayName, locale) || model.pluginName,
        iconSrc: model.icon || undefined,
        icon: model.icon ? undefined : flatColorOrganizationIcon,
      })) : [],
    )),
  ];

  const rangeLabel = presetLabel(preset, quick, customRange, locale);
  const filterSummary = [
    appliedClient ? callClientLabel(appliedClient) : null,
    appliedModels.length > 0 ? t("{count} 个模型", { count: appliedModels.length }) : null,
  ].filter(Boolean).join(" · ");
  const overviewMeta = filterSummary
    ? t("用量、费用与调用，按 {range} · {filters} 汇总", { range: rangeLabel, filters: filterSummary })
    : t("用量、费用与调用，按 {range} 汇总", { range: rangeLabel });
  const usageDescription = stats.length === 0
    ? t("还没有这个范围的用量数据。")
    : rangeIsEmpty
      ? t("这个范围内没有调用记录。")
      : granularity === "day"
        ? t("合计 {tokens} Token · 日均 {average} · 峰值 {peak}（{peakTokens}）", {
          tokens: formatCompactInteger(totals.totalTokens),
          average: formatCompactInteger(Math.round(totals.totalTokens / stats.length)),
          peak: busiest ? formatBucketLabel(busiest.startMs, granularity, locale) : "-",
          peakTokens: formatCompactInteger(busiest?.totalTokens ?? 0),
        })
        : t("合计 {tokens} Token · 均值 {average} · 峰值 {peak}（{peakTokens}）", {
          tokens: formatCompactInteger(totals.totalTokens),
          average: formatCompactInteger(Math.round(totals.totalTokens / stats.length)),
          peak: busiest ? formatBucketLabel(busiest.startMs, granularity, locale) : "-",
          peakTokens: formatCompactInteger(busiest?.totalTokens ?? 0),
        });

  // 范围查询失败时，区间口径的数字一个都不渲染（指标、Token 图表、模型用量）：
  // 以前失败会静默回退到全量数据，徽标写着"近30天"、数字却是全量，用户以为看的是区间。
  const rangeSections: VirtualPageSection[] = rangeError ? [
    {
      key: "range-error",
      estimatedHeight: 170,
      content: <TitledCard
        title={t("时间范围数据")}
        description={t("所选范围的统计没有取到；这里不显示全量数据，避免与区间口径混淆。")}
        badge={<span className={styles.rangeBadge}>{rangeLabel}</span>}
      >
        <div className={styles.errorBlock}>
          <div>
            <strong>{t("这个范围的数据加载失败")}</strong>
            <small>{rangeError}</small>
          </div>
          <Button size="small" disabled={rangeBusy} onClick={() => setRefreshVersion((version) => version + 1)}>
            {rangeBusy ? t("重试中…") : t("重试")}
          </Button>
        </div>
      </TitledCard>,
    },
  ] : [
    {
      key: "metrics",
      estimatedHeight: 132,
      content: <HomeMetrics
        data={metrics}
        stats={stats}
        callCounts={callCounts}
        estimate={estimate}
        pricingFailure={granularity === "day" ? pricingFailure : null}
        refreshVersion={refreshVersion}
        onViewPricing={() => void navigate("/settings?section=usage&expand=pricing")}
        onOpenCalls={() => void navigate("/calls")}
        onOpenFailedCalls={() => void navigate("/calls?status=failed")}
      />,
    },
    {
      key: "usage",
      estimatedHeight: 360,
      content: <TitledCard
        title={t("Token 用量")}
        description={usageDescription}
        badge={<span className={styles.rangeBadge}>{rangeLabel}</span>}
      >
        {rangeIsEmpty
          ? <div className={styles.emptyBlock}><EmptyState
            icon={flatColorAreaChartIcon}
            title={offline
              ? t("本机管理服务未连接")
              : !modelsLoaded
                ? t("正在加载…")
                : !hasAnyModel
                  ? t("还没有配置任何模型")
                  : t("这个范围内还没有用量")}
            description={offline
              ? t("请先启动网关服务，再刷新查看用量统计。")
              : !modelsLoaded
                ? undefined
                : !hasAnyModel
                  ? t("先在模型库中添加一个可用模型，然后在客户端里发起对话。")
                  : t("换一个时间范围，或先在 Grok Build / Devin / Codex / Claude 里发起一次对话。")}
            actions={!offline && modelsLoaded && hasAnyModel && hasActiveFilter
              ? <Button size="small" onClick={clearFilters}>{t("清除筛选")}</Button>
              : !offline && modelsLoaded && !hasAnyModel
                ? <Button size="small" variant="primary" onClick={() => void navigate("/models")}>{t("前往模型库")}</Button>
                : undefined}
          /></div>
          : <div className={styles.chartBlock}>
            <DailyTokenUsageChart
              data={dailyTokenUsage}
              granularity={granularity}
              onSelectBucket={(bucketStartMs) => zoomToRange(bucketStartMs, bucketStartMs + bucketSpan(bucketStartMs, granularity))}
            />
          </div>}
      </TitledCard>,
    },
  ];
  const showOnboarding = modelsLoaded && !hasAnyModel && !offline && !onboardingDismissed;
  const sections: VirtualPageSection[] = [
    ...(showOnboarding ? [{
      key: "onboarding",
      estimatedHeight: 165,
      content: <section className={styles.onboardingBanner} aria-label={t("快速开始")}>
        <div className={styles.onboardingHeader}>
          <div>
            <strong>{t("3 步完成首次配置")}</strong>
            <small>{t("配置好模型与客户端接管后，这里会实时展示调用统计与费用估算。")}</small>
          </div>
          <Button size="small" onClick={() => {
            void saveUiPreferences({ disclosure: { "home-onboarding-dismissed": true } });
          }}>{t("不再提示")}</Button>
        </div>
        <ol className={styles.onboardingSteps}>
          <li>
            <strong>{t("1. 添加模型")}</strong>
            <span>{t("填写接口地址与 API Key，并测试连通性。")}</span>
          </li>
          <li>
            <strong>{t("2. 接管客户端")}</strong>
            <span>{t("在 Grok Build、Devin、Codex 或 Claude 中选择本机网关。")}</span>
          </li>
          <li>
            <strong>{t("3. 发起对话")}</strong>
            <span>{t("回到首页查看 Token 消耗、缓存命中与调用详情。")}</span>
          </li>
        </ol>
        <div className={styles.onboardingActions}>
          <Button size="small" variant="primary" onClick={() => void navigate("/models")}>{t("前往模型库")}</Button>
          <Button size="small" onClick={() => void navigate(firstHarnessPath)}>{t("前往接入")}</Button>
          <Button size="small" onClick={() => void navigate("/tutorial")}>{t("查看使用教程")}</Button>
        </div>
      </section>,
    }] : []),
    ...rangeSections,
    {
      key: "calendar",
      estimatedHeight: 168,
      content: <TitledCard
        title={t("每日用量")}
        description={theme === "default-light" ? t("过去一年，每格一天；颜色越深用量越高。") : t("过去一年，每格一天；颜色越亮用量越高。")}
      >
        <div className={styles.calendarBlock}>
          <ContributionCalendarChart
            data={contribution}
            onSelectDay={(date) => {
              const startMs = Date.parse(`${date}T00:00:00`);
              zoomToRange(startMs, startMs + DAY_MS);
            }}
          />
        </div>
      </TitledCard>,
    },
    {
      key: "insight",
      estimatedHeight: 240,
      content: <div className={styles.twoColumn}>
        <TitledCard
          title={t("最近调用")}
          description={t("按时间倒序，点击一行查看完整请求。")}
          action={<button type="button" className={styles.linkButton} onClick={() => void navigate("/calls")}>{t("全部记录")}</button>}
        >
          <RecentCalls calls={calls} onOpen={(call) => void appStore.openCallDetails(call.call_id)} />
        </TitledCard>
        <TitledCard
          title={t("模型用量")}
          description={t("这段时间里，每个模型承担了多少。")}
        >
          {rangeError
            ? <div className={styles.emptyBlock}><small>{t("范围数据加载失败，暂时无法按模型统计。")}</small></div>
            : <ModelUsageList
              rows={modelRows}
              currency={currency}
              onSelectModel={(row) => void navigate(`/calls?model=${encodeURIComponent(modelUsageFilterKey(row))}`)}
            />}
        </TitledCard>
      </div>,
    },
  ];

  return <>
    <PageActions><OverviewTimeRangeFilter
      value={preset}
      quick={quick}
      customOpen={customOpen}
      customStart={customStart}
      customEnd={customEnd}
      modelOptions={modelOptions}
      selectedModels={selectedModels}
      selectedClient={selectedClient || "all"}
      busy={busy || rangeBusy}
      onSelect={selectPreset}
      onQuickSelect={selectQuick}
      onCustomOpenChange={openCustom}
      onCustomStartChange={setCustomStart}
      onCustomEndChange={setCustomEnd}
      onSelectedModelsChange={selectModels}
      onSelectedClientChange={selectClient}
      onCustomApply={applyCustom}
      onRefresh={() => void refresh()}
      onClearFilters={clearFilters}
    /></PageActions>
    <PageContent
      title={<PageTitle title={t("概览")} meta={overviewMeta} />}
      sections={sections}
    />
  </>;
}

function bucketSpan(bucketStartMs: number, granularity: "minute" | "hour" | "day") {
  if (granularity === "minute") return 60_000;
  if (granularity === "hour") return 3_600_000;
  // 日分桶按 UTC 对齐，用下一天的起点相减可避开夏令时。
  const next = new Date(bucketStartMs);
  next.setUTCDate(next.getUTCDate() + 1);
  return next.getTime() - bucketStartMs;
}

function formatBucketLabel(bucketStartMs: number, granularity: "minute" | "hour" | "day", locale: string) {
  const date = new Date(bucketStartMs);
  if (granularity === "day") return new Intl.DateTimeFormat(locale, { month: "short", day: "numeric", timeZone: "UTC" }).format(date);
  return new Intl.DateTimeFormat(locale, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }).format(date);
}

function presetLabel(preset: OverviewRangePreset, quick: QuickPreset | null, customRange: TimeRange | null, locale: string) {
  if (preset === "custom" && customRange) {
    const formatter = new Intl.DateTimeFormat(locale, { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit" });
    return `${formatter.format(new Date(customRange.startMs))} – ${formatter.format(new Date(customRange.endMs))}`;
  }
  if (quick === "four-hours") return t("近4小时");
  if (quick === "twenty-four-hours") return t("近24小时");
  switch (preset) {
    case "ten-minutes": return t("10 分钟");
    case "hour": return t("1 小时");
    case "today": return t("今天");
    case "week": return t("7 天");
    case "month": return t("30 天");
    default: return t("自定义");
  }
}
