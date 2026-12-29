import type { CapabilityCheck, ModelCapabilityProbeResult } from "../../shared/api";
import { useAppStoreSelector } from "../../shared/store/appStore";
import { Button } from "../../shared/ui/Button";
import controls from "../../shared/ui/Controls.module.scss";
import { Icon } from "../../shared/ui/Icon";
import { Modal } from "../../shared/ui/Modal";
import { StatusPill, type StatusTone } from "../../shared/ui/StatusPill";
import { refreshIcon } from "../../shared/ui/icons";
import styles from "./ModelCapabilityProbeModal.module.scss";

export type CapabilityProbeState =
  | { status: "loading" }
  | { status: "success"; result: ModelCapabilityProbeResult }
  | { status: "error"; error: string }
  | { status: "cancelled" };

function checkTitle(id: string): string {
  switch (id) {
    case "output_limit":
      return t("输出上限");
    case "thinking":
      return t("推理能力");
    case "tools":
      return t("工具调用");
    case "cache":
      return t("提示缓存");
    default:
      return id;
  }
}

function checkTone(status: string): StatusTone {
  switch (status) {
    case "pass":
      return "ok";
    case "warn":
      return "warn";
    case "fail":
      return "bad";
    default:
      return "idle";
  }
}

function checkStatusLabel(status: string): string {
  switch (status) {
    case "pass":
      return t("通过");
    case "warn":
      return t("警告");
    case "fail":
      return t("失败");
    case "skipped":
      return t("已跳过");
    default:
      return status;
  }
}

function formatDurationMs(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "--";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(1)} s`;
}

function metaNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function metaString(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function providerTypeLabel(providerType: string): string {
  switch (providerType) {
    case "openai": return "OpenAI";
    case "anthropic": return "Anthropic";
    default: return providerType;
  }
}

function checkSummary(check: CapabilityCheck): string {
  const meta = (check.meta ?? {}) as Record<string, unknown>;
  const tokens = metaNumber(meta.tokens);
  const errorText = metaString(meta.error);
  const tool = metaString(meta.tool);
  const count = metaNumber(meta.valid_count);
  const read = metaNumber(meta.cache_read_tokens);
  switch (check.code) {
    case "anthropic_max_output_fallback":
      return tokens == null ? check.summary : t("未单独设置输出上限，将使用兜底值 {tokens}", { tokens });
    case "anthropic_output_limit_low":
      return tokens == null ? check.summary : t("输出上限 {tokens} 偏低（建议至少 8192）", { tokens });
    case "anthropic_output_limit_pass":
      return tokens == null ? check.summary : t("当前生效输出上限为 {tokens}", { tokens });
    case "output_limit_low":
      return tokens == null ? check.summary : t("输出上限 {tokens} 偏低（建议至少 4096）", { tokens });
    case "output_limit_configured":
      return tokens == null ? check.summary : t("当前生效输出上限为 {tokens}", { tokens });
    case "output_limit_provider_default":
      return t("未单独设置输出上限，将使用服务商默认值");
    case "thinking_skipped":
      return t("未设置思考参数，已跳过思考能力检测");
    case "thinking_probe_failed":
      return errorText == null ? check.summary : t("思考能力探测失败：{error}", { error: errorText });
    case "thinking_degraded":
      return t("思考请求发生自动降级");
    case "thinking_observed":
      return t("已观测到思考输出");
    case "thinking_not_observed":
      return t("请求成功，但本次未返回思考内容");
    case "tools_probe_failed":
      return errorText == null ? check.summary : t("工具调用探测失败：{error}", { error: errorText });
    case "tools_parallel_pass":
      return t("成功并行生成两个合法工具调用");
    case "tools_single":
      return tool == null ? check.summary : t("仅观测到 1 个合法工具调用：{tool}", { tool });
    case "tools_incomplete":
      return count == null ? check.summary : t("工具调用不完整或参数非法（合法 {count} 个）", { count });
    case "cache_first_probe_failed":
      return errorText == null ? check.summary : t("提示缓存第 1 轮探测失败：{error}", { error: errorText });
    case "cache_second_probe_failed":
      return errorText == null ? check.summary : t("提示缓存第 2 轮探测失败：{error}", { error: errorText });
    case "cache_hit":
      return read == null ? check.summary : t("第 2 轮命中提示缓存（读取 {read} Token）", { read });
    case "cache_miss":
      return t("第 2 轮未命中提示缓存");
    default:
      return check.summary;
  }
}

function CheckRow({ check, developerMode }: { check: CapabilityCheck; developerMode: boolean }) {
  return <li className={styles.checkRow}>
    <div className={styles.checkHeader}>
      <span className={styles.checkTitle}>{checkTitle(check.id)}</span>
      <StatusPill tone={checkTone(check.status)}>{checkStatusLabel(check.status)}</StatusPill>
      <span className={styles.checkDuration}>{formatDurationMs(check.duration_ms)}</span>
    </div>
    <p className={styles.checkSummary}>{checkSummary(check)}</p>
    {developerMode && check.detail && <p className={styles.checkDetail}>{check.detail}</p>}
  </li>;
}

export function ModelCapabilityProbeModal({
  open,
  modelName,
  state,
  onRetry,
  onCancel,
  onClose,
}: {
  open: boolean;
  modelName: string;
  state: CapabilityProbeState;
  onRetry: () => void;
  onCancel: () => void;
  onClose: () => void;
}) {
  const developerMode = useAppStoreSelector((state) => state.developerMode);
  return <Modal
    open={open}
    title={t("能力体检 · {model}", { model: modelName })}
    busy={false}
    onClose={onClose}
    closeLabel={t("关闭")}
    secondaryAction={
      state.status === "loading"
        ? <Button onClick={onCancel}>{t("取消体检")}</Button>
        : state.status === "success"
          ? <Button variant="primary" onClick={onRetry}>{t("重新体检")}</Button>
          : <Button variant="primary" onClick={onRetry}>{t("重试")}</Button>
    }
  >
    {state.status === "loading" && <div className={styles.stateBlock}>
      <div className={styles.loadingRow}>
        <Icon icon={refreshIcon} size="1.15em" className={controls.spin} />
        <p className={styles.statusText}>{t("正在体检模型能力…")}</p>
      </div>
      <p className={styles.loadingHint}>{t("正在依次探测输出上限、推理、工具调用与提示缓存，通常需要 10–30 秒。")}</p>
    </div>}

    {state.status === "cancelled" && <div className={styles.stateBlock}>
      <p className={styles.statusText}>{t("体检已取消")}</p>
    </div>}

    {state.status === "error" && <div className={styles.stateBlock}>
      <p className={styles.errorText}>{t("体检失败：{error}", { error: state.error })}</p>
    </div>}

    {state.status === "success" && <div className={styles.result}>
      <div className={styles.summaryGrid}>
        <div className={styles.summaryItem}>
          <span className={styles.metaLabel}>{t("模型 ID")}</span>
          <span className={styles.metaValue}>{state.result.model_id}</span>
        </div>
        <div className={styles.summaryItem}>
          <span className={styles.metaLabel}>{t("协议类型")}</span>
          <span className={styles.metaValue}>{providerTypeLabel(state.result.provider_type)}</span>
        </div>
        <div className={styles.summaryItem}>
          <span className={styles.metaLabel}>{t("总耗时")}</span>
          <span className={styles.metaValue}>{formatDurationMs(state.result.duration_ms)}</span>
        </div>
        <div className={styles.summaryItem}>
          <span className={styles.metaLabel}>{t("生效输出上限")}</span>
          <span className={styles.metaValue}>
            {state.result.effective_max_output_tokens == null
              ? t("未配置")
              : state.result.effective_max_output_tokens.toLocaleString()}
          </span>
        </div>
      </div>
      {state.result.max_output_fallback && <p className={styles.fallbackWarning}>
        {state.result.effective_max_output_tokens == null
          ? t("未配置输出上限，当前使用兜底值")
          : t("未配置输出上限，当前使用兜底值 {tokens}", { tokens: state.result.effective_max_output_tokens.toLocaleString() })}
      </p>}
      <ul className={styles.checkList}>
        {state.result.checks.map((check) => <CheckRow key={check.id} check={check} developerMode={developerMode} />)}
      </ul>
    </div>}
  </Modal>;
}
