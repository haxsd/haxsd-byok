import { autoUpdate, computePosition, flip, offset, shift, size } from "@floating-ui/dom";
import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { timeRangeProblem } from "../../../shared/utils/parseTimeInput";
import { callClientLabel, callClientSources } from "../../../shared/utils/callStatus";
import controls from "../../../shared/ui/Controls.module.scss";
import { Icon } from "../../../shared/ui/Icon";
import { ModelSelect, type ModelSelectOption } from "../../../shared/ui/ModelSelect";
import { Select } from "../../../shared/ui/Select";
import { Segmented } from "../../../shared/ui/Segmented";
import { TooltipTrigger } from "../../../shared/ui/TooltipTrigger";
import { refreshIcon } from "../../../shared/ui/icons";
import styles from "./OverviewTimeRangeFilter.module.scss";

export type OverviewRangePreset = "ten-minutes" | "hour" | "today" | "week" | "month" | "custom";
export type QuickPreset = "four-hours" | "twenty-four-hours";

export function OverviewTimeRangeFilter({ value, quick, customOpen, customStart, customEnd, modelOptions, selectedModels, selectedClient, busy, onSelect, onQuickSelect, onCustomOpenChange, onCustomStartChange, onCustomEndChange, onSelectedModelsChange, onSelectedClientChange, onCustomApply, onRefresh, onClearFilters }: {
  value: OverviewRangePreset;
  quick: QuickPreset | null;
  customOpen: boolean;
  customStart: string;
  customEnd: string;
  modelOptions: ModelSelectOption[];
  selectedModels: string[];
  /** "all" 表示不按客户端筛选；其余值对应 `client_source`。 */
  selectedClient: string;
  busy: boolean;
  onSelect: (value: Exclude<OverviewRangePreset, "custom">) => void;
  onQuickSelect: (durationMs: number) => void;
  onCustomOpenChange: (open: boolean) => void;
  onCustomStartChange: (value: string) => void;
  onCustomEndChange: (value: string) => void;
  onSelectedModelsChange: (value: string[]) => void;
  onSelectedClientChange: (value: string) => void;
  onCustomApply: () => void;
  onRefresh: () => void;
  onClearFilters?: () => void;
}) {
  const presets: Array<{ value: Exclude<OverviewRangePreset, "custom">; label: string }> = [
    { value: "ten-minutes", label: t("10 分钟") },
    { value: "hour", label: t("1 小时") },
    { value: "today", label: t("今天") },
    { value: "week", label: t("7 天") },
    { value: "month", label: t("30 天") },
  ];
  const quickPresets: Array<{ value: QuickPreset; label: string }> = [
    { value: "four-hours", label: t("近4小时") },
    { value: "twenty-four-hours", label: t("近24小时") },
  ];
  const customButton = useRef<HTMLButtonElement>(null);
  const popover = useRef<HTMLDivElement>(null);
  const popoverId = useId();
  const [positioned, setPositioned] = useState(false);
  const [position, setPosition] = useState({ left: 0, top: 0, width: 320, maxHeight: 480 });

  useLayoutEffect(() => {
    if (!customOpen || !customButton.current || !popover.current) return;
    setPositioned(false);
    return autoUpdate(customButton.current, popover.current, () => void computePosition(customButton.current!, popover.current!, {
      placement: "bottom-end",
      middleware: [offset(6), flip({ padding: 10 }), shift({ padding: 10 }), size({
        padding: 10,
        apply: ({ availableHeight }) => setPosition((current) => ({
          ...current,
          maxHeight: Math.max(240, availableHeight),
        })),
      })],
    }).then(({ x, y }) => { setPosition((current) => ({ ...current, left: x, top: y })); setPositioned(true); }));
  }, [customOpen]);

  useEffect(() => {
    if (!customOpen) return;
    const closeOutside = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Node)) return;
      if (customButton.current?.contains(target) || popover.current?.contains(target)) return;
      if (target instanceof Element && target.closest("[data-floating-overlay]")) return;
      onCustomOpenChange(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      // 命令面板快捷键触发时收起自定义筛选浮层，避免两者叠影。
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
        onCustomOpenChange(false);
        return;
      }
      if (event.key === "Escape" && !event.defaultPrevented) {
        if (document.querySelector("[data-floating-overlay]")) return;
        event.preventDefault();
        onCustomOpenChange(false);
        customButton.current?.focus();
      }
    };
    const closeForPalette = () => onCustomOpenChange(false);
    document.addEventListener("pointerdown", closeOutside);
    document.addEventListener("keydown", onKeyDown);
    window.addEventListener("byok:open-command-palette", closeForPalette);
    return () => {
      document.removeEventListener("pointerdown", closeOutside);
      document.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("byok:open-command-palette", closeForPalette);
    };
  }, [customOpen, onCustomOpenChange]);

  // 「应用」按钮不可用时必须说出原因：只灰掉按钮，用户分不清是格式不认还是区间反了。
  const problem = timeRangeProblem(customStart, customEnd);
  const customValid = problem === null;
  const activeFilterCount = (selectedClient !== "all" ? 1 : 0) + selectedModels.length;
  const clearActive = activeFilterCount > 0 || value === "custom";
  return <div className={styles.root} aria-label={t("概览时间范围")}>
    <Segmented<OverviewRangePreset>
      ariaLabel={t("概览时间范围")}
      value={value}
      options={presets}
      onChange={(next) => { if (next !== "custom") onSelect(next); }}
    />
    <button
      ref={customButton}
      type="button"
      className={styles.customTrigger}
      aria-haspopup="dialog"
      aria-controls={customOpen ? popoverId : undefined}
      aria-expanded={customOpen}
      aria-pressed={value === "custom" || activeFilterCount > 0}
      onClick={() => onCustomOpenChange(!customOpen)}
    >{t("筛选")}{activeFilterCount > 0 && <span className={styles.filterBadge} aria-label={t("已启用 {count} 个筛选", { count: activeFilterCount })}>{activeFilterCount}</span>}</button>
    {clearActive && onClearFilters && <button type="button" className={styles.clearOutside} onClick={onClearFilters}>{t("清除筛选")}</button>}
    <TooltipTrigger label={t("刷新")}><button className={controls.iconButton} aria-label={t("刷新")} disabled={busy} onClick={onRefresh}>
      <Icon className={busy ? controls.spin : ""} icon={refreshIcon} size="1.1em" />
    </button></TooltipTrigger>
    {customOpen && createPortal(<div
      id={popoverId}
      ref={popover}
      className={styles.popover}
      role="dialog"
      aria-label={t("时间范围与筛选")}
      style={{ ...position, visibility: positioned ? undefined : "hidden" }}
      onPointerDown={(event) => event.stopPropagation()}
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          onCustomOpenChange(false);
          customButton.current?.focus();
        }
      }}
    >
      <div className={styles.popoverSection}>
        <div className={styles.popoverTitle}>{t("时间范围")}</div>
        <div className={styles.quickPresets} aria-label={t("快捷时间范围")}>
          {quickPresets.map((preset) => <button
            key={preset.value}
            type="button"
            aria-pressed={quick === preset.value}
            onClick={() => onQuickSelect(preset.value === "four-hours" ? 4 * 60 * 60_000 : 24 * 60 * 60_000)}
          >{preset.label}</button>)}
        </div>
        <label><span>{t("开始时间")}</span><input type="text" placeholder={t("如：2026-08-23 09:00、1小时前")} value={customStart} onChange={(event) => onCustomStartChange(event.target.value)} /></label>
        <label><span>{t("结束时间")}</span><input type="text" placeholder={t("如：现在、2026-08-23 18:00")} value={customEnd} onChange={(event) => onCustomEndChange(event.target.value)} /></label>
        {problem && (customStart.trim() !== "" || customEnd.trim() !== "") && <small className={styles.rangeProblem} role="alert">
          {problem === "order"
            ? t("开始时间必须早于结束时间。")
            : t("时间格式无法识别：请填 2026-08-23 09:00 这样的时间，或用「现在」「1小时前」。")}
        </small>}
        <div className={styles.applyRangeRow}>
          <button type="button" className={controls.primary} disabled={!customValid} onClick={onCustomApply}>{t("应用时间范围")}</button>
        </div>
      </div>
      <div className={styles.sectionDivider} />
      <div className={styles.popoverSection}>
        <div className={styles.popoverTitle}>{t("按客户端与模型筛选")}</div>
        <small className={styles.sectionHint}>{t("更改后立即生效。")}</small>
        <div className={styles.filterRow}><label>
          <span>{t("客户端")}</span>
          <Select
            ariaLabel={t("客户端来源")}
            value={selectedClient}
            options={[
              { value: "all", label: t("全部客户端") },
              ...callClientSources.map((source) => ({ value: source, label: callClientLabel(source) })),
            ]}
            onChange={onSelectedClientChange}
          />
        </label></div>
        <div className={styles.filterRow}><ModelSelect mode="multiple" placement="top-start" label={t("模型")} value={selectedModels} options={modelOptions} onChange={onSelectedModelsChange} /></div>
        {activeFilterCount > 0 && onClearFilters && <div className={styles.applyRangeRow}>
          <button type="button" className={controls.secondary} onClick={onClearFilters}>{t("清除筛选")}</button>
        </div>}
      </div>
      <div className={styles.popoverActions}>
        <button type="button" className={controls.secondary} onClick={() => onCustomOpenChange(false)}>{t("关闭")}</button>
      </div>
    </div>, document.body)}
  </div>;
}
