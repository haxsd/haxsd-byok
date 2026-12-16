import { useState } from "react";
import type { ModelType } from "../../shared/api";
import { modelPresets, presetEndpoint, trimTrailingSlash, type ModelPreset } from "../../shared/utils/modelPresets";
import styles from "./CursorPresetChips.module.scss";

/** 常用服务商预设：点击按当前协议类型自动填充对应端点与默认模型 */
export function CursorPresetChips({ type, baseUrl, onPick, collapsible = false, defaultOpen = true }: {
  type: ModelType;
  baseUrl: string;
  onPick: (preset: ModelPreset) => void;
  collapsible?: boolean;
  defaultOpen?: boolean;
}) {
  const [open, setOpen] = useState(defaultOpen);
  const matched = modelPresets.find((preset) => trimTrailingSlash(baseUrl) === trimTrailingSlash(presetEndpoint(preset, type).baseUrl));
  if (collapsible && !open) {
    return <div className={styles.wrap}>
      <button type="button" className={styles.toggle} aria-expanded={false} onClick={() => setOpen(true)}>
        {t("展开常用预设")}
        {matched && <span className={styles.matched}>{matched.name()}</span>}
      </button>
    </div>;
  }
  return <div className={styles.wrap}>
    <span className={styles.label}>{t("常用预设")}</span>
    <div className={styles.chips}>
      {modelPresets.map((preset) => {
        const active = trimTrailingSlash(baseUrl) === trimTrailingSlash(presetEndpoint(preset, type).baseUrl);
        return <button
          type="button"
          key={preset.key}
          className={active ? `${styles.chip} ${styles.active}` : styles.chip}
          title={preset.keyHint()}
          onClick={() => onPick(preset)}
        >
          <img className={styles.icon} src={preset.icon} alt="" />
          {preset.name()}
        </button>;
      })}
    </div>
    {collapsible && <button type="button" className={styles.toggle} aria-expanded={true} onClick={() => setOpen(false)}>{t("收起预设")}</button>}
  </div>;
}
