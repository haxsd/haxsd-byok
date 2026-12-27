import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type { Locale } from "../../../i18n/runtime";
import { useI18n } from "../../../i18n/store";
import { useTooltip, type TooltipAnchor } from "../../../shared/ui/Tooltip";
import { calendarTargetIndex } from "./calendarNavigation";
import styles from "./ContributionCalendarChart.module.scss";

export type ContributionDay = {
  date: string;
  tokens: number;
};

const DAY_IN_MS = 24 * 60 * 60 * 1000;
const CELL_GAP = 3;
/** Cell edge in CSS pixels: the grid used to stretch its cells to the card width,
 *  which drew 13px squares across a 1280px page. It now grows only until the squares
 *  are comfortable to point at, then stops. */
const MIN_CELL_SIZE = 9;
const MAX_CELL_SIZE = 20;
const WEEKDAY_COLUMN = 30;
const ROUNDED = 2;
/** Height of the strip above the grid that carries the month labels. The weekday
 *  labels live in a sibling column, so they have to add this offset themselves:
 *  without it every label sat one row too high and named the day above it. */
const MONTH_STRIP_HEIGHT = 16;

type Cell = ContributionDay & {
  column: number;
  row: number;
  level: number;
};

function parseDate(date: string) {
  return new Date(`${date}T00:00:00Z`);
}

/** Monday-first weekday index, which is how the calendar is read in both locales. */
function mondayIndex(date: Date) {
  return (date.getUTCDay() + 6) % 7;
}

function quartileLevel(tokens: number, sortedNonZero: number[]): number {
  if (tokens <= 0 || sortedNonZero.length === 0) return 0;
  const rank = sortedNonZero.findIndex((value) => value >= tokens);
  const ratio = (rank + 1) / sortedNonZero.length;
  if (ratio <= 0.25) return 1;
  if (ratio <= 0.5) return 2;
  if (ratio <= 0.75) return 3;
  return 4;
}

function buildCalendar(data: ContributionDay[], locale: Locale) {
  if (data.length === 0) return null;
  const monthFormatter = new Intl.DateTimeFormat(locale, { month: "short", timeZone: "UTC" });
  const sortedNonZero = data.map(({ tokens }) => tokens).filter((tokens) => tokens > 0).sort((a, b) => a - b);
  const firstDate = parseDate(data[0].date);
  const gridStart = new Date(firstDate.getTime() - mondayIndex(firstDate) * DAY_IN_MS);
  const cells: Cell[] = data.map((day) => {
    const date = parseDate(day.date);
    const daysFromStart = Math.round((date.getTime() - gridStart.getTime()) / DAY_IN_MS);
    return {
      ...day,
      column: Math.floor(daysFromStart / 7),
      row: mondayIndex(date),
      level: quartileLevel(day.tokens, sortedNonZero),
    };
  });
  const columnCount = cells.at(-1)!.column + 1;
  const monthTicks = cells.reduce<Array<{ key: string; text: string; column: number }>>((ticks, cell) => {
    const date = parseDate(cell.date);
    const key = `${date.getUTCFullYear()}-${date.getUTCMonth()}`;
    const prev = ticks.at(-1);
    if (prev?.key !== key && (!prev || cell.column - prev.column >= 3)) {
      ticks.push({ key, text: monthFormatter.format(date), column: cell.column });
    }
    return ticks;
  }, []);
  return { cells, columnCount, monthTicks, hasActivity: sortedNonZero.length > 0 };
}

/**
 * 过去一年的用量热力图。
 *
 * 画在 SVG 而不是 canvas 上：一格一个 <rect> 本来就是可聚焦、可悬停、可点击的元素，
 * 而 canvas 版本必须手工把鼠标坐标映射回格子、自己读主题色、自己做尺寸重算。
 * 371 个 rect 在一个桌面窗口里没有任何性能问题，换来的是一条真实的交互路径。
 */
export function ContributionCalendarChart({ data, onSelectDay }: {
  data: ContributionDay[];
  /** 点击某一天把页面范围收窄到那一天。 */
  onSelectDay?: (date: string) => void;
}) {
  const { locale } = useI18n();
  const { show, hide } = useTooltip();
  const frameRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const cellRefs = useRef(new Map<string, SVGRectElement>());
  const [focused, setFocused] = useState<string | null>(null);
  const [cellSize, setCellSize] = useState(MIN_CELL_SIZE);
  const [overflowing, setOverflowing] = useState(false);
  const layout = useMemo(() => buildCalendar(data, locale), [data, locale]);
  const numberFormatter = useMemo(() => new Intl.NumberFormat(locale), [locale]);
  const weekdayFormatter = useMemo(() => new Intl.DateTimeFormat(locale, { weekday: "short", timeZone: "UTC" }), [locale]);
  const dateFormatter = useMemo(() => new Intl.DateTimeFormat(locale, { dateStyle: "medium", timeZone: "UTC" }), [locale]);
  const columnCount = layout?.columnCount ?? 0;

  // The cell is sized from the space the card actually has: small enough for a year
  // to fit without a horizontal scrollbar, and capped so the squares stay something
  // a person can aim at.
  useLayoutEffect(() => {
    const node = frameRef.current;
    if (!node || columnCount === 0) return;
    const update = () => {
      const available = node.clientWidth - WEEKDAY_COLUMN;
      const size = Math.floor((available - (columnCount - 1) * CELL_GAP) / columnCount);
      setCellSize(Math.max(MIN_CELL_SIZE, Math.min(MAX_CELL_SIZE, size)));
    };
    const observer = new ResizeObserver(update);
    observer.observe(node);
    update();
    return () => observer.disconnect();
  }, [columnCount]);

  // 窄屏（如 390px）横向溢出时默认滚到最新月份（右侧），并显示渐隐滚动提示。
  useLayoutEffect(() => {
    const scroller = scrollRef.current;
    if (!scroller) return;
    const sync = () => {
      const hasOverflow = scroller.scrollWidth > scroller.clientWidth + 2;
      setOverflowing(hasOverflow);
    };
    sync();
    if (scroller.scrollWidth > scroller.clientWidth + 2 && scroller.scrollLeft === 0) {
      scroller.scrollLeft = scroller.scrollWidth;
    }
    const observer = new ResizeObserver(sync);
    observer.observe(scroller);
    return () => observer.disconnect();
  }, [cellSize, columnCount]);

  if (!layout) return null;
  const activeDate = focused && layout.cells.some((cell) => cell.date === focused)
    ? focused
    : layout.cells[0]?.date;
  const width = columnCount * (cellSize + CELL_GAP) - CELL_GAP;
  const height = 7 * (cellSize + CELL_GAP) - CELL_GAP;
  const label = (cell: Cell) => `${dateFormatter.format(parseDate(cell.date))} · ${t("Token 用量：{tokens}", { tokens: numberFormatter.format(cell.tokens) })}`;
  const focusCell = (index: number) => {
    const target = layout.cells[index];
    if (!target) return;
    setFocused(target.date);
    cellRefs.current.get(target.date)?.focus();
  };

  const revealTooltip = (element: SVGRectElement, cell: Cell) => {
    const anchor: TooltipAnchor = {
      contextElement: element,
      getBoundingClientRect: () => element.getBoundingClientRect(),
    };
    show(anchor, undefined, <div className={styles.tooltipContent}>
      <strong>{dateFormatter.format(parseDate(cell.date))}</strong>
      <span>{t("Token 用量：{tokens}", { tokens: numberFormatter.format(cell.tokens) })}</span>
      {onSelectDay && <span className={styles.tooltipHint}>{t("点击查看这一天的调用")}</span>}
    </div>);
  };

  return <div className={styles.root}>
    <div ref={frameRef} className={styles.frame}>
      <div className={styles.weekdays} aria-hidden="true" style={{ height }}>
        {[1, 3, 5].map((row) => <span key={row} style={{ top: MONTH_STRIP_HEIGHT + row * (cellSize + CELL_GAP) + cellSize / 2 }}>
          {weekdayFormatter.format(new Date(Date.UTC(2024, 0, 1 + row)))}
        </span>)}
      </div>
      <div ref={scrollRef} className={styles.gridScroll} data-overflow={overflowing || undefined}>
      <svg
        className={styles.grid}
        width={width}
        height={height + MONTH_STRIP_HEIGHT}
        viewBox={`0 0 ${width} ${height + MONTH_STRIP_HEIGHT}`}
        /* role="img" 会把所有后代从无障碍树里摘掉（img 的子节点被视为装饰），
           而每一格是可以 Tab 到、可以按回车选中的按钮——那样键盘用户会停在
           365 个没有任何名字的元素上。可交互时用 group，让每一格自己说话。 */
        role={onSelectDay ? "group" : "img"}
        aria-label={t("过去一年的 Token 用量日历")}
      >
        {layout.monthTicks.map((tick) => <text
          key={tick.key}
          className={styles.month}
          x={tick.column * (cellSize + CELL_GAP)}
          y={9}
        >{tick.text}</text>)}
        <g transform={`translate(0 ${MONTH_STRIP_HEIGHT})`}>
          {layout.cells.map((cell) => <rect
            key={cell.date}
            ref={(node) => {
              if (node) cellRefs.current.set(cell.date, node);
              else cellRefs.current.delete(cell.date);
            }}
            className={styles.cell}
            data-level={cell.level}
            data-dim={cell.tokens === 0 || undefined}
            data-focused={focused === cell.date || undefined}
            x={cell.column * (cellSize + CELL_GAP)}
            y={cell.row * (cellSize + CELL_GAP)}
            width={cellSize}
            height={cellSize}
            rx={ROUNDED}
            tabIndex={onSelectDay ? (cell.date === activeDate ? 0 : -1) : undefined}
            role={onSelectDay ? "button" : undefined}
            aria-label={label(cell)}
            onMouseEnter={(event) => revealTooltip(event.currentTarget, cell)}
            onMouseLeave={hide}
            onFocus={(event) => { setFocused(cell.date); revealTooltip(event.currentTarget, cell); }}
            onBlur={() => { setFocused(null); hide(); }}
            onClick={onSelectDay ? () => onSelectDay(cell.date) : undefined}
            onKeyDown={onSelectDay ? (event) => {
              const index = layout.cells.findIndex((item) => item.date === cell.date);
              const next = calendarTargetIndex(layout.cells, index, event.key);
              if (next !== index) {
                event.preventDefault();
                focusCell(next);
                return;
              }
              if (event.key === "Enter" || event.key === " ") {
                event.preventDefault();
                onSelectDay(cell.date);
              }
            } : undefined}
          />)}
        </g>
      </svg>
      </div>
    </div>
    <div className={styles.legend}>
      <span>{t("少")}</span>
      {[0, 1, 2, 3, 4].map((level) => <span key={level} className={styles.legendCell} data-level={level} />)}
      <span>{t("多")}</span>
      {!layout.hasActivity && <span className={styles.legendHint}>{t("暂无年度用量记录")}</span>}
      {layout.hasActivity && onSelectDay && <span className={styles.legendHint}>{t("点一天看当天明细")}</span>}
      {overflowing && <span className={styles.scrollHint}>{t("左右滑动查看")}</span>}
    </div>
  </div>;
}
