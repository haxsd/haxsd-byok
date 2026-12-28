import { useEffect, useRef, useState } from "react";
import { useKeepAliveContext } from "keepalive-for-react";
import { useLocation, useNavigate, useSearchParams } from "react-router-dom";
import { api, ServiceUnreachableError, type CallPage } from "../../shared/api";
import { CallTable } from "./CallTable";
import { PageActions } from "../../shell/PageActions";
import { PageContent } from "../../shell/layout/PageContent";
import { appStore, useAppStoreSelector } from "../../shared/store/appStore";
import { ConfirmDialog } from "../../shared/ui/ConfirmDialog";
import { Button } from "../../shared/ui/Button";
import { Icon } from "../../shared/ui/Icon";
import { message } from "../../shared/ui/message";
import { alertCircleIcon, refreshIcon, trashIcon } from "../../shared/ui/icons";
import { PageTitle } from "../../shared/ui/PageTitle";
import { SearchInput } from "../../shared/ui/SearchInput";
import { Segmented } from "../../shared/ui/Segmented";
import { Select } from "../../shared/ui/Select";
import { ServiceOfflineState } from "../../shared/ui/ServiceOfflineState";
import { Card } from "../../shared/ui/Card";
import { TooltipTrigger } from "../../shared/ui/TooltipTrigger";
import { callClientLabel, callClientSources } from "../../shared/utils/callStatus";
import { useUiPreferences } from "../../shared/store/uiPreferences";
import { visibleHarnessClients } from "../harness/harnessClients";
import { formatCompactInteger } from "../../shared/utils/numberFormat";
import { formatDuration } from "../../shared/utils/relativeTime";
import controls from "../../shared/ui/Controls.module.scss";
import toolbar from "../../shared/ui/Toolbar.module.scss";
import styles from "./CallsPage.module.scss";

const CALL_REFRESH_INTERVAL_MS = 2_000;
/** 搜索防抖：每敲一个字符就打一次库没有必要，但停顿后要立刻出结果。 */
const SEARCH_DEBOUNCE_MS = 250;
const DEFAULT_PAGE_SIZE = 50;

type StatusFilter = "all" | "completed" | "failed" | "other";
type RouteFilter = "all" | "byok" | "official";

/**
 * 调用记录页。
 *
 * 筛选、分页与统计都交给服务端：以前这里只拉最新 200 条再在本地筛，于是「成功率」「平均耗时」
 * 只是那一批数字的结论，搜索也永远搜不到更早的调用。现在每次请求带筛选条件，服务端回来
 * 当页行 + 全匹配集统计，翻到第几页这些数字都是同一份口径。
 *
 * 首屏还没拿到数据时摘要显示 `-` 而不是 `0`：一个假的零会让人以为「没有任何调用」。
 */
export function CallsPage() {
  const [search, setSearch] = useState("");
  const [debouncedSearch, setDebouncedSearch] = useState("");
  const [status, setStatus] = useState<StatusFilter>("all");
  const [route, setRoute] = useState<RouteFilter>("all");
  const [model, setModel] = useState("all");
  const [client, setClient] = useState("all");
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [pageData, setPageData] = useState<CallPage | null>(null);
  const [offline, setOffline] = useState(false);
  const [clearOpen, setClearOpen] = useState(false);
  const [clearBusy, setClearBusy] = useState(false);
  const [clearing, setClearing] = useState(false);
  const [clearPollTick, setClearPollTick] = useState(0);
  const [clearError, setClearError] = useState<string | null>(null);
  // 拉取失败（非断连）时不能默默保留旧数据：页面看起来是实时的，其实早就停在几分钟前。
  const [loadError, setLoadError] = useState<string | null>(null);
  const [retrySeq, setRetrySeq] = useState(0);
  const [degradedOnly, setDegradedOnly] = useState(false);
  const loadErrorActiveRef = useRef(false);
  const { active } = useKeepAliveContext();
  const location = useLocation();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const uiPreferences = useUiPreferences();
  const firstHarnessPath = visibleHarnessClients(uiPreferences.visibleHarnessClients)[0]?.path ?? "/harness/cursor";
  const pageActive = active && location.pathname === "/calls";
  const refreshSeq = useAppStoreSelector((state) => state.refreshSeq);
  const requestRef = useRef<AbortController | null>(null);

  useEffect(() => {
    if (!searchParams.toString()) return;
    const nextStatus = searchParams.get("status");
    const nextModel = searchParams.get("model");
    const nextClient = searchParams.get("client");
    const nextQuery = searchParams.get("q");
    let changed = false;
    if (nextStatus === "completed" || nextStatus === "failed" || nextStatus === "other") {
      setStatus(nextStatus);
      changed = true;
    }
    if (nextModel) {
      setModel(nextModel);
      changed = true;
    }
    if (nextClient && (callClientSources as readonly string[]).includes(nextClient)) {
      setClient(nextClient);
      changed = true;
    }
    if (nextQuery) {
      setSearch(nextQuery);
      setDebouncedSearch(nextQuery.trim());
      changed = true;
    }
    if (changed) setPage(1);
    setSearchParams({}, { replace: true });
  }, [searchParams, setSearchParams]);

  useEffect(() => {
    const timer = window.setTimeout(() => setDebouncedSearch(search.trim()), SEARCH_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [search]);

  // 选中的模型不因选项里一时缺它就回落成「全部」：那等于在用户没操作时静默清除筛选。
  // 下拉项已不再跟着筛选变，缺项只剩一种可能：这个模型已不在最近 200 个模型里，
  // 此时用键值本身当作可读名，也比把筛选静默改成「全部模型」诚实。
  const modelOptions = [...(pageData?.models ?? [])];
  if (model !== "all" && !modelOptions.some((option) => option.value === model)) {
    modelOptions.unshift({ value: model, label: model });
  }
  const showModelFilter = modelOptions.length > 1 || model !== "all";

  // 筛选条件或每页条数变了就回到第一页：停在第 7 页却只剩 1 页结果，会是一片空白。
  useEffect(() => {
    setPage(1);
  }, [client, status, route, model, debouncedSearch, degradedOnly, pageSize]);

  const clearFilters = () => {
    setSearch("");
    setDebouncedSearch("");
    setStatus("all");
    setRoute("all");
    setModel("all");
    setClient("all");
    setDegradedOnly(false);
    setPage(1);
  };
  const finishClear = () => {
    clearFilters();
    void appStore.refresh();
  };

  useEffect(() => {
    if (!clearing) return;
    let active = true;
    const timer = window.setTimeout(() => {
      void api.statisticsStorage().then((storage) => {
        if (!active) return;
        if (!storage.clearing) {
          setClearing(false);
          finishClear();
        } else {
          setClearPollTick((tick) => tick + 1);
        }
      }).catch((cause) => {
        // 弹窗这时已经关了：失败只能靠全局提示说出来，不能默默结束轮询。
        if (!active) return;
        setClearing(false);
        message.error(cause);
      });
    }, 500);
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [clearing, clearPollTick]);

  const handleClearCalls = async () => {
    setClearBusy(true);
    setClearError(null);
    try {
      const storage = await api.clearStatisticsStorage("calls");
      if (!storage.clearing && (storage.compacting || storage.compaction_requested)) {
        setClearError(t("数据库正在压缩，请等待压缩完成后再清空调用历史。"));
        return;
      }
      setClearOpen(false);
      if (storage.clearing) {
        setClearing(true);
      } else {
        finishClear();
      }
    } catch (cause) {
      setClearError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setClearBusy(false);
    }
  };

  useEffect(() => {
    let disposed = false;
    let timer: number | null = null;
    // 页面被 keepalive 缓存而处于后台时不再轮询，也不能继续占用上一次的请求。
    if (!pageActive) {
      requestRef.current?.abort();
      return () => { requestRef.current?.abort(); };
    }

    const load = () => {
      if (disposed || document.visibilityState !== "visible") return;
      // 上一次还在飞就先取消：慢响应不能覆盖新的筛选结果。
      requestRef.current?.abort();
      const controller = new AbortController();
      requestRef.current = controller;
      void api.callsPage({
        limit: pageSize,
        offset: (page - 1) * pageSize,
        client: client === "all" ? undefined : client,
        status: status === "all" ? undefined : status,
        route: route === "all" ? undefined : route,
        model: model === "all" ? undefined : model,
        q: debouncedSearch || undefined,
        degraded_only: degradedOnly || undefined,
      }, controller.signal).then((data) => {
        if (disposed || controller.signal.aborted) return;
        setPageData(data);
        setOffline(false);
        setLoadError(null);
        loadErrorActiveRef.current = false;
      }).catch((cause) => {
        if (disposed || controller.signal.aborted) return;
        if (cause instanceof ServiceUnreachableError) {
          setOffline(true);
          setLoadError(null);
          loadErrorActiveRef.current = false;
          return;
        }
        const reason = cause instanceof Error ? cause.message : String(cause);
        setLoadError(reason);
        // 轮询每 2 秒一次：同一个故障只弹一次提示，否则通知会刷满屏幕。
        if (!loadErrorActiveRef.current) {
          loadErrorActiveRef.current = true;
          message.error(cause);
        }
      });
    };

    load();
    // 翻到第 2 页及以后就停掉轮询：每 2 秒用 offset 重查会在新调用插入头部时整体错位，
    // 用户正在看的那一行会跳走，翻页时还会看到重复或遗漏的行。
    if (page > 1) {
      return () => {
        disposed = true;
        requestRef.current?.abort();
      };
    }
    timer = window.setInterval(load, CALL_REFRESH_INTERVAL_MS);
    window.addEventListener("focus", load);
    document.addEventListener("visibilitychange", load);
    return () => {
      disposed = true;
      requestRef.current?.abort();
      if (timer !== null) window.clearInterval(timer);
      window.removeEventListener("focus", load);
      document.removeEventListener("visibilitychange", load);
    };
  }, [client, status, route, model, debouncedSearch, degradedOnly, page, pageSize, refreshSeq, retrySeq, pageActive]);

  const hasActiveFilter = client !== "all"
    || status !== "all"
    || route !== "all"
    || model !== "all"
    || debouncedSearch.length > 0
    || degradedOnly;
  const items = pageData?.items ?? [];
  const summary = pageData?.summary ?? null;
  const successRate = summary === null || summary.calls === 0 ? null : summary.completed / summary.calls;
  const showingFilteredEmpty = hasActiveFilter && pageData !== null && items.length === 0;

  const content = <div className={styles.page}>
    <Card className={styles.summary}>
      <div className={toolbar.facts}>
        <Fact label={t("调用")} value={summary === null ? "-" : formatCompactInteger(summary.calls)} />
        <Fact
          label={t("成功率")}
          value={successRate === null ? "-" : `${(successRate * 100).toFixed(1)}%`}
          tone={successRate === null ? "none" : successRate >= 0.95 ? "ok" : "warn"}
        />
        <Fact label={t("平均耗时")} value={formatDuration(summary?.average_duration_ms ?? null)} />
        <Fact label={t("平均首字耗时")} tooltip={t("发出请求到收到第一个字的时间")} value={formatDuration(summary?.average_ttfb_ms ?? null)} />
        <Fact label="Token" value={summary === null ? "-" : formatCompactInteger(summary.total_tokens)} />
      </div>
    </Card>
    <div className={styles.toolbar}>
      <SearchInput
        className={styles.search}
        value={search}
        onValueChange={setSearch}
        ariaLabel={t("搜索调用")}
        placeholder={t("搜模型、调用 ID、会话 ID…")}
      />
      <div className={styles.clientFilter}>
        <Select ariaLabel={t("客户端来源")} value={client} onChange={setClient} options={[
          { value: "all", label: t("全部客户端") },
          ...callClientSources.map((source) => ({ value: source, label: callClientLabel(source) })),
        ]} />
      </div>
      <Segmented
        ariaLabel={t("按状态筛选")}
        value={status}
        options={[
          { value: "all", label: t("全部状态") },
          { value: "completed", label: t("成功") },
          { value: "failed", label: t("失败") },
          { value: "other", label: t("其他") },
        ]}
        onChange={setStatus}
      />
      <Segmented
        ariaLabel={t("按路由筛选")}
        value={route}
        options={[
          { value: "all", label: t("全部路由") },
          { value: "byok", label: "BYOK" },
          { value: "official", label: t("官方") },
        ]}
        onChange={setRoute}
      />
      {showModelFilter && <div className={styles.modelFilter}><Select
        ariaLabel={t("按模型筛选")}
        value={model}
        options={[{ value: "all", label: t("全部模型") }, ...modelOptions]}
        onChange={setModel}
      /></div>}
      <TooltipTrigger label={t("只显示因上游不支持思考强度、缓存键或输出上限而自动降级重试的调用")}>
        <Button
          size="small"
          variant={degradedOnly ? "primary" : "secondary"}
          aria-pressed={degradedOnly}
          onClick={() => setDegradedOnly((value) => !value)}
        >{t("仅看已降级")}</Button>
      </TooltipTrigger>
      {hasActiveFilter && !showingFilteredEmpty && <Button size="small" variant="ghost" onClick={clearFilters}>{t("清除筛选")}</Button>}
      <span className={toolbar.spacer} />
      <span className={toolbar.count}>
        {pageData === null ? "-" : t("共 {count} 条", { count: pageData.total })}
      </span>
    </div>
    {loadError !== null && <div className={styles.errorBanner} role="alert">
      <Icon icon={alertCircleIcon} size="1em" />
      <span className={styles.errorBannerText}>
        {pageData === null
          ? t("加载调用记录失败：{reason}", { reason: loadError })
          : t("刷新失败，当前显示的是旧数据：{reason}", { reason: loadError })}
      </span>
      <button
        type="button"
        className={`${controls.iconButton} ${styles.errorBannerRetry}`}
        aria-label={t("重试")}
        onClick={() => setRetrySeq((current) => current + 1)}
      >
        <Icon icon={refreshIcon} size="1.1em" />
      </button>
    </div>}
    <div className={styles.tableRegion}>
      {offline && items.length === 0
        ? <div className={styles.offline}><ServiceOfflineState /></div>
        : <CallTable
          calls={items}
          noCallsYet={!hasActiveFilter && pageData !== null && pageData.total === 0}
          onDetails={(call) => void appStore.openCallDetails(call.call_id)}
          onClearFilters={clearFilters}
          onGoModels={() => void navigate("/models")}
          onGoHarness={() => void navigate(firstHarnessPath)}
          pagination={{
            page,
            pageSize,
            total: pageData?.total ?? 0,
            onPageChange: setPage,
            onPageSizeChange: (next) => {
              setPageSize(next);
              setPage(1);
            },
          }}
        />}
    </div>
  </div>;

  return <>
    <PageActions position="left">
      <TooltipTrigger label={clearing ? t("正在清空调用历史…") : t("清空全部调用记录，不影响模型和配置")} placement="bottom">
        <button
          type="button"
          className={styles.clearAction}
          aria-label={t("清空调用历史")}
          disabled={clearBusy || clearing || offline || (!hasActiveFilter && pageData !== null && pageData.total === 0)}
          onClick={() => {
            setClearError(null);
            setClearOpen(true);
          }}
        >
          <Icon icon={trashIcon} size="1.05em" />
          <span>{clearing ? t("清空中…") : t("清空记录")}</span>
        </button>
      </TooltipTrigger>
    </PageActions>
    <PageContent
      fixed
      title={<PageTitle title={t("调用")} meta={refreshMeta(page, pageData?.total ?? null)} />}
      contentClassName={styles.pageContent}
      sections={[{ key: "calls", estimatedHeight: 720, content }]}
    />
    <ConfirmDialog
      open={clearOpen}
      destructive
      busy={clearBusy}
      title={t("确定清空调用历史吗？")}
      cancelLabel={t("取消")}
      confirmLabel={t("清空调用历史")}
      onCancel={() => { if (!clearBusy) setClearOpen(false); }}
      onConfirm={() => void handleClearCalls()}
    >
      <div className={styles.confirmContent}>
        <small>{t("将删除全部调用记录、请求/响应明细和运行追踪，概览页的用量和费用统计也会随之清零；对话消息、模型和配置不受影响。")}</small>
        {clearError && <small role="alert">{clearError}</small>}
      </div>
    </ConfirmDialog>
  </>;
}

function refreshMeta(page: number, total: number | null) {
  // 第 2 页以后没有自动刷新，标题里必须说清楚，否则用户会以为数据在实时更新。
  if (page > 1) {
    return total === null
      ? t("第 {page} 页，已暂停自动刷新", { page })
      : t("第 {page} 页（共 {count} 条），已暂停自动刷新", { page, count: total });
  }
  return total === null ? t("每 2 秒刷新") : t("共 {count} 条匹配记录，每 2 秒刷新", { count: total });
}

function Fact({ label, value, tone = "none", tooltip }: { label: string; value: string; tone?: "none" | "ok" | "warn" | "bad"; tooltip?: string }) {
  const labelNode = <span className={toolbar.factLabel}>{label}</span>;
  return <div className={toolbar.fact}>
    {tooltip ? <TooltipTrigger label={tooltip}>{labelNode}</TooltipTrigger> : labelNode}
    <span className={toolbar.factValue} data-tone={tone}>{value}</span>
  </div>;
}
