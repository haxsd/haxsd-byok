import { useEffect, useMemo, useState } from "react";
import type { LlmCall } from "../../shared/api";
import { useI18n } from "../../i18n/store";
import { useAppStoreSelector } from "../../shared/store/appStore";
import { Button } from "../../shared/ui/Button";
import { ScrollableContent } from "../../shared/virtual/ScrollableContent";
import { Pagination } from "../../shared/ui/Pagination";
import { Meter } from "../../shared/ui/ProgressRing";
import { StatusPill } from "../../shared/ui/StatusPill";
import { Icon } from "../../shared/ui/Icon";
import { TooltipTrigger } from "../../shared/ui/TooltipTrigger";
import { EmptyState } from "../../shared/ui/EmptyState";
import { CallFacts, callDegradationReasons } from "./CallFacts";
import { chartPalette } from "../home/charts/chartTheme";
import { callRouteLabel, callStatusLabel, callStatusTone } from "../../shared/utils/callStatus";
import { formatCompactInteger } from "../../shared/utils/numberFormat";
import { formatDuration, formatRelativeTime } from "../../shared/utils/relativeTime";
import { chevronRightIcon, eyeIcon, activityIcon } from "../../shared/ui/icons";
import styles from "./CallTable.module.scss";

type SortKey = "created_at" | "duration" | "tokens";

/**
 * 空列表的两种说法。
 *
 * 「一条记录都还没有」和「筛出来是空的」在界面上长得一样，但下一步动作完全不同：
 * 前者要先去发起一次对话，后者要清掉筛选条件。首屏恰好是前一种，而当时显示的是后者
 * 的说法——让第一次打开应用的人去做一件不存在的事。
 */
export function callListEmptyCopy(noCallsYet: boolean) {
  return noCallsYet
    ? {
      title: t("还没有调用记录"),
      description: t("还没有调用记录。接好模型后，这里会实时出现每一次调用。"),
    }
    : {
      title: t("没有符合条件的调用"),
      description: t("清掉筛选条件再试，或先在 Grok Build / Devin / Codex / Claude 里发起一次对话。"),
    };
}

/**
 * 受控分页：由外部持有页码与每页条数（服务端分页时，本地只能看到当页）。
 *
 * 传入时本组件不再自己切页——它只有当页的行，再切一次就是空表；排序仍然作用在
 * 当页内（服务端默认按时间倒序，与默认排序一致）。
 */
export interface CallTablePagination {
  page: number;
  pageSize: number;
  total: number;
  onPageChange: (page: number) => void;
  onPageSizeChange: (size: number) => void;
}

export function CallTable({ calls, noCallsYet = false, onDetails, onClearFilters, onGoModels, onGoHarness, pagination }: { calls: LlmCall[]; noCallsYet?: boolean; onDetails: (call: LlmCall) => void; onClearFilters?: () => void; onGoModels?: () => void; onGoHarness?: () => void; pagination?: CallTablePagination }) {
  const { locale } = useI18n();
  const theme = useAppStoreSelector((state) => state.theme);
  const palette = useMemo(() => chartPalette(), [theme]);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(50);
  const [sort, setSort] = useState<{ key: SortKey; descending: boolean }>({ key: "created_at", descending: true });

  const sorted = useMemo(() => {
    const value = (call: LlmCall) => sort.key === "created_at" ? call.created_at_ms
      : sort.key === "duration" ? call.duration_ms ?? -1
      : call.total_tokens ?? (call.input_tokens ?? 0) + (call.output_tokens ?? 0);
    return [...calls].sort((left, right) => (value(left) - value(right)) * (sort.descending ? -1 : 1));
  }, [calls, sort]);
  const effectivePageSize = pagination?.pageSize ?? pageSize;
  const totalCount = pagination?.total ?? sorted.length;
  const pageCount = Math.max(1, Math.ceil(totalCount / effectivePageSize));
  const boundedPage = pagination?.page ?? page;
  const currentPage = Math.min(Math.max(1, boundedPage), pageCount);
  useEffect(() => {
    if (!pagination && page > pageCount) setPage(pageCount);
  }, [page, pageCount, pagination]);
  const rows = pagination ? sorted : sorted.slice((currentPage - 1) * pageSize, currentPage * pageSize);

  const toggleSort = (key: SortKey) => setSort((current) => current.key === key
    ? { key, descending: !current.descending }
    : { key, descending: true });

  // 一条记录都没有，和"被筛掉了"是两回事：第一种情况下让人去清筛选条件，是把用户
  // 支到一件不存在的事上（首屏就是这个状态）。
  if (calls.length === 0) {
    const copy = callListEmptyCopy(noCallsYet);
    return <EmptyState
      icon={activityIcon}
      title={copy.title}
      description={copy.description}
      actions={noCallsYet
        ? (onGoModels || onGoHarness) ? <>
          {onGoModels && <Button size="small" variant="primary" onClick={onGoModels}>{t("前往模型库")}</Button>}
          {onGoHarness && <Button size="small" onClick={onGoHarness}>{t("去接入客户端")}</Button>}
        </> : undefined
        : onClearFilters ? <Button size="small" onClick={onClearFilters}>{t("清除筛选")}</Button> : undefined}
    />;
  }

  return <div className={styles.root}>
    <ScrollableContent
      className={styles.viewport}
      contentClassName={styles.tableContent}
      /* 列宽在 880px（应用最小窗口）下已经放得下；窗口比这更窄时，横向滚动条
         接管——没有它，最右侧的详情按钮会被静默裁掉、够不到（实测 98px）。 */
      horizontal
    >
      <div className={styles.table} role="table" aria-label={t("调用记录")}>
        <div className={styles.head} role="row">
          <span className={styles.expanderCell} aria-hidden="true" />
          <span role="columnheader">{t("状态")}</span>
          <span role="columnheader">{t("模型")}</span>
          <button type="button" role="columnheader" className={styles.sortable} aria-sort={sort.key === "created_at" ? (sort.descending ? "descending" : "ascending") : "none"} onClick={() => toggleSort("created_at")}>
            {t("时间")}<span className={styles.sortMark} data-active={sort.key === "created_at" || undefined}>{sort.key === "created_at" && !sort.descending ? "↑" : "↓"}</span>
          </button>
          <span role="columnheader">{t("路由")}</span>
          <button type="button" role="columnheader" className={styles.sortable} aria-sort={sort.key === "duration" ? (sort.descending ? "descending" : "ascending") : "none"} onClick={() => toggleSort("duration")}>
            {t("耗时")}<span className={styles.sortMark} data-active={sort.key === "duration" || undefined}>{sort.key === "duration" && !sort.descending ? "↑" : "↓"}</span>
          </button>
          <span role="columnheader" title={t("发出请求到收到第一个字的时间")}>{t("首字耗时")}</span>
          <button type="button" role="columnheader" className={styles.sortable} aria-sort={sort.key === "tokens" ? (sort.descending ? "descending" : "ascending") : "none"} onClick={() => toggleSort("tokens")}>
            Token<span className={styles.sortMark} data-active={sort.key === "tokens" || undefined}>{sort.key === "tokens" && !sort.descending ? "↑" : "↓"}</span>
          </button>
          <span className={styles.actionsCell} role="columnheader">{t("操作")}</span>
        </div>
        {rows.map((call) => {
          const total = call.total_tokens ?? (call.input_tokens ?? 0) + (call.output_tokens ?? 0);
          const isOpen = expanded === call.call_id;
          const degradationReasons = callDegradationReasons(call);
          return <div key={call.call_id} className={styles.rowGroup}>
            <div className={styles.row} role="row" data-open={isOpen || undefined} onClick={(event) => {
              if ((event.target as Element).closest("button, a, input, label, [role='button']")) return;
              setExpanded(isOpen ? null : call.call_id);
            }}>
              <button
                type="button"
                className={styles.expanderCell}
                aria-expanded={isOpen}
                aria-label={isOpen ? t("收起详情") : t("展开详情")}
                onClick={() => setExpanded(isOpen ? null : call.call_id)}
              >
                <Icon icon={chevronRightIcon} size="1em" className={styles.chevron} />
              </button>
              <span role="cell"><StatusPill tone={callStatusTone(call.status)} title={call.status}>{callStatusLabel(call.status)}</StatusPill></span>
              <span className={styles.model} role="cell">
                <span className={styles.modelName} title={call.display_name}>{call.display_name || call.model_id}</span>
                <span className={styles.modelId} title={call.model_id}>{call.model_id}</span>
                {(call.purpose === "compaction-summary" || degradationReasons.length > 0) && <span className={styles.badges}>
                  {call.purpose === "compaction-summary" && <span className={styles.purposeBadge}>{t("压缩摘要")}</span>}
                  {degradationReasons.length > 0 && (
                    <TooltipTrigger label={degradationReasons.join(locale === "zh-CN" ? "；" : "; ")}>
                      <span className={styles.degradedBadge}>{t("已降级")}</span>
                    </TooltipTrigger>
                  )}
                </span>}
              </span>
              <span className={styles.time} role="cell" title={Number.isFinite(call.created_at_ms) ? new Date(call.created_at_ms).toLocaleString() : "-"}>
                {formatRelativeTime(call.created_at_ms, locale)}
              </span>
              <span role="cell">
                <span className={styles.route} data-route={call.route}>{callRouteLabel(call)}</span>
              </span>
              <span className={styles.number} role="cell">{formatDuration(call.duration_ms)}</span>
              <span className={styles.number} role="cell">{formatDuration(call.ttfb_ms)}</span>
              <span className={styles.tokens} role="cell">
                <span className={styles.tokenValue}>{total > 0 ? formatCompactInteger(total) : "-"}</span>
                <span className={styles.tokenMeter}>
                  <Meter
                    height={4}
                    ariaLabel={t("{tokens} Token 的构成", { tokens: formatCompactInteger(total) })}
                    segments={[
                      { value: call.input_tokens ?? 0, color: palette.input, label: t("输入（非缓存）") },
                      { value: call.cache_read_tokens ?? 0, color: palette.cacheRead, label: t("缓存输入") },
                      { value: call.cache_write_tokens ?? 0, color: palette.cacheWrite, label: t("缓存写入") },
                      { value: call.output_tokens ?? 0, color: palette.output, label: t("模型输出") },
                    ]}
                  />
                </span>
              </span>
              <span className={styles.actionsCell} role="cell">
                <TooltipTrigger label={t("查看详情")}>
                  <button type="button" className={styles.rowAction} aria-label={t("查看详情")} onClick={() => onDetails(call)}>
                    <Icon icon={eyeIcon} size="1.05em" />
                  </button>
                </TooltipTrigger>
              </span>
            </div>
            {isOpen && <div className={styles.expansion}>
              <div className={styles.expansionHeader}>
                <Button size="small" onClick={() => onDetails(call)}>{t("查看完整详情")}</Button>
              </div>
              <CallFacts call={call} />
            </div>}
          </div>;
        })}
      </div>
    </ScrollableContent>
    <Pagination
      page={currentPage}
      pageCount={pageCount}
      pageSize={effectivePageSize}
      total={totalCount}
      onPageChange={pagination ? pagination.onPageChange : setPage}
      onPageSizeChange={pagination
        ? pagination.onPageSizeChange
        : (next) => { setPageSize(next); setPage(1); }}
    />
  </div>;
}
