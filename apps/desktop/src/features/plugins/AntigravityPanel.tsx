import { useCallback, useEffect, useRef, useState } from "react";
import {
  api,
  type AntigravityModelStatus,
  type AntigravityStatus,
} from "../../shared/api";
import { Button } from "../../shared/ui/Button";
import { Checkbox } from "../../shared/ui/Checkbox";
import { ConfirmDialog } from "../../shared/ui/ConfirmDialog";
import { EmptyState } from "../../shared/ui/EmptyState";
import { SearchInput } from "../../shared/ui/SearchInput";
import { StatusPill } from "../../shared/ui/StatusPill";
import { alertCircleIcon, providerIcon } from "../../shared/ui/icons";
import { antigravityConnectionView } from "./antigravityConnectionView";
import { antigravityErrorText, type AntigravityErrorText } from "./antigravityErrorText";
import styles from "./AntigravityPanel.module.scss";

const DEFAULT_PORT = 43_122;

type BusyKind = "apply" | "revert" | null;
type RoleKey = "enabled" | "orchestrator" | "executor";

/**
 * 已选模型 = 勾选 + 至少有一个角色 + 配置了有效的上下文窗口。
 *
 * 服务端目录会跳过“两个角色都关掉”或“未配置有效上下文窗口”的模型
 * （server/src/antigravity/source.rs），所以只勾选或未配窗口都不算可暴露模型：
 * 这里按同一口径计数，避免按钮可点、应用后却报“没有可用模型”。
 */
export function selectedModelCount(models: AntigravityModelStatus[]): number {
  return models.filter(
    (model) => model.enabled && (model.orchestrator || model.executor) && model.hasContextWindow,
  ).length;
}

/**
 * Orchestrator++（Antigravity 接入）的宿主面板。
 *
 * 面向用户只有两个动作：应用（保存模型选择、启用网关、以接入模式启动 Antigravity Hub）
 * 和撤销（停用网关）。端口由宿主决定，不暴露给用户；CLI/IDE 不属于当前接入范围。
 * 面板不新增独立页面，入口在插件卡片里。
 */
export function AntigravityPanel({ embedded = false, externalStatus, externalLoadError = null, onExternalRefresh, onStatusChange, onOpenModels }: {
  embedded?: boolean;
  externalStatus?: AntigravityStatus | null;
  externalLoadError?: unknown;
  onExternalRefresh?: () => void;
  onStatusChange?: (status: AntigravityStatus) => void;
  onOpenModels?: () => void;
} = {}) {
  const controlled = typeof onExternalRefresh === "function";
  const [localStatus, setLocalStatus] = useState<AntigravityStatus | null>(null);
  const [models, setModels] = useState<AntigravityModelStatus[]>([]);
  const [localLoading, setLocalLoading] = useState(true);
  const [localLoadCause, setLocalLoadCause] = useState<unknown>(null);
  const [actionCause, setActionCause] = useState<unknown>(null);
  const [busy, setBusy] = useState<BusyKind>(null);
  const [confirmForceRestart, setConfirmForceRestart] = useState(false);
  const [confirmRevert, setConfirmRevert] = useState(false);
  const [modelQuery, setModelQuery] = useState("");
  const modelsDirty = useRef(false);
  // 读状态是异步的：卸载后或旧请求后到时写状态会对已卸载组件 setState，
  // 旧响应还会覆盖新选择，所以用「挂载标记 + 请求序号」双保险。
  const mounted = useRef(true);
  const requestSeq = useRef(0);
  const inflight = useRef<AbortController | null>(null);

  const status = controlled ? (externalStatus ?? null) : localStatus;
  const loading = controlled ? !status && externalLoadError == null : localLoading;
  const loadCause = controlled ? externalLoadError : localLoadCause;

  const applyStatus = useCallback((next: AntigravityStatus) => {
    if (!controlled) setLocalStatus(next);
    modelsDirty.current = false;
    setModels(next.models);
    setActionCause(next.error);
    onStatusChange?.(next);
  }, [controlled, onStatusChange]);

  useEffect(() => {
    if (!controlled || !status || modelsDirty.current) return;
    setModels(status.models);
  }, [controlled, status]);

  const refresh = useCallback(async () => {
    if (controlled) {
      onExternalRefresh?.();
      return;
    }
    inflight.current?.abort();
    const controller = new AbortController();
    inflight.current = controller;
    const seq = (requestSeq.current += 1);
    setLocalLoading(true);
    setLocalLoadCause(null);
    setActionCause(null);
    try {
      const next = await api.antigravityStatus(controller.signal);
      if (!mounted.current || seq !== requestSeq.current) return;
      applyStatus(next);
    } catch (cause) {
      if (!mounted.current || seq !== requestSeq.current || controller.signal.aborted) return;
      setLocalLoadCause(cause);
    } finally {
      if (mounted.current && seq === requestSeq.current) setLocalLoading(false);
    }
  }, [applyStatus, controlled, onExternalRefresh]);

  useEffect(() => {
    mounted.current = true;
    if (!controlled) void refresh();
    return () => {
      mounted.current = false;
      inflight.current?.abort();
    };
  }, [controlled, refresh]);

  const bindings = useCallback(() => models.map((model) => ({
    modelHash: model.modelHash,
    enabled: model.enabled,
    orchestrator: model.enabled && model.orchestrator,
    executor: model.enabled && model.executor,
  })), [models]);

  const run = (kind: Exclude<BusyKind, null>, action: () => Promise<void>) => {
    if (busy) return;
    setBusy(kind);
    setActionCause(null);
    void action()
      .catch((cause) => {
        setActionCause(cause);
      })
      .finally(() => setBusy(null));
  };

  const port = status?.port ?? DEFAULT_PORT;

  const apply = (forceRestart = false) => {
    if (!forceRestart && status?.hubRunning && !status.hubConnected) {
      setActionCause(null);
      setConfirmForceRestart(true);
      return;
    }
    run("apply", async () => {
      const next = await api.setAntigravity({ enabled: true, port, bindings: bindings() });
      if (next.error) {
        applyStatus(next);
        return;
      }
      if (!next.hubExe) {
        // 网关起来了但本机没装 Hub：必须明确说清，否则用户只看到“已启用”却没有任何客户端可用。
        applyStatus({ ...next, error: "Antigravity Hub was not found" });
        return;
      }
      applyStatus(next);
      if (next.hubConnected && next.hubRunning) {
        return;
      }
      if (!forceRestart && next.hubRunning && !next.hubConnected) {
        if (!mounted.current) return;
        setConfirmForceRestart(true);
        return;
      }
      try {
        const shouldForceRestart = forceRestart && next.hubRunning && !next.hubConnected;
        const launched = await api.launchAntigravity(shouldForceRestart ? { forceRestart: true } : undefined);
        if (mounted.current) applyStatus(launched);
      } catch (cause) {
        if (!mounted.current) return;
        const raw = cause instanceof Error ? cause.message : String(cause);
        if (!forceRestart && raw.toLowerCase().includes("already running")) {
          setConfirmForceRestart(true);
          return;
        }
        setActionCause(cause);
      }
    });
  };

  const revert = () => run("revert", async () => {
    applyStatus(await api.setAntigravity({ enabled: false, port, bindings: bindings() }));
  });

  const selectAvailable = () => {
    if (busy || loading) return;
    modelsDirty.current = true;
    setModels((rows) => rows.map((row) => row.hasContextWindow ? { ...row, enabled: true, orchestrator: true, executor: true } : row));
  };
  const clearSelection = () => {
    if (busy || loading) return;
    modelsDirty.current = true;
    setModels((rows) => rows.map((row) => ({ ...row, enabled: false, orchestrator: false, executor: false })));
  };

  const toggle = (hash: string, key: RoleKey) => {
    if (busy || loading) return;
    modelsDirty.current = true;
    setModels((rows) => rows.map((row) => (
      row.modelHash === hash ? { ...row, [key]: !row[key] } : row
    )));
  };

  return <>
    <AntigravityPanelView
      loading={loading}
      loadCause={loadCause}
      actionCause={actionCause}
      status={status}
      models={models}
      busy={busy}
      confirmForceRestart={confirmForceRestart}
      embedded={embedded}
      modelQuery={modelQuery}
      onModelQueryChange={setModelQuery}
      onSelectAvailable={selectAvailable}
      onClearSelection={clearSelection}
      onOpenModels={onOpenModels}
      onRetry={() => void refresh()}
      onToggle={toggle}
      onApply={() => apply(false)}
      onRevert={() => setConfirmRevert(true)}
      onCancelForceRestart={() => setConfirmForceRestart(false)}
      onConfirmForceRestart={() => {
        setConfirmForceRestart(false);
        apply(true);
      }}
    />
    <ConfirmDialog
      open={confirmRevert}
      destructive
      busy={busy !== null}
      title={t("撤销 Antigravity 接入？")}
      cancelLabel={t("取消")}
      confirmLabel={t("撤销并停止网关")}
      onCancel={() => setConfirmRevert(false)}
      onConfirm={() => {
        setConfirmRevert(false);
        void revert();
      }}
    >
      <p>{t("撤销会停用本机网关并停止模型暴露；之后可在 Antigravity 中恢复使用官方模型。")}</p>
    </ConfirmDialog>
  </>;
}

export interface AntigravityPanelViewProps {
  loading: boolean;
  /** 首次加载失败的原因；非空时面板只显示错误态。 */
  loadCause: unknown;
  /** 最近一次操作失败的原因，或状态里带回来的启动错误。 */
  actionCause: unknown;
  status: AntigravityStatus | null;
  models: AntigravityModelStatus[];
  busy: BusyKind;
  confirmForceRestart?: boolean;
  onRetry: () => void;
  onToggle: (hash: string, key: RoleKey) => void;
  onApply: () => void;
  onRevert: () => void;
  onCancelForceRestart?: () => void;
  onConfirmForceRestart?: () => void;
  /** 嵌入独立接入页时隐藏面板自己的标题栏。 */
  embedded?: boolean;
  modelQuery?: string;
  onModelQueryChange?: (value: string) => void;
  onSelectAvailable?: () => void;
  onClearSelection?: () => void;
  onOpenModels?: () => void;
}

/**
 * 无状态视图，单独导出是为了测试能直接渲染各种状态（加载/错误/空态）。
 */
export function AntigravityPanelView({
  loading,
  loadCause,
  actionCause,
  status,
  models,
  busy,
  confirmForceRestart = false,
  onRetry,
  onToggle,
  onApply,
  onRevert,
  onCancelForceRestart,
  onConfirmForceRestart,
  embedded = false,
  modelQuery = "",
  onModelQueryChange,
  onSelectAvailable,
  onClearSelection,
  onOpenModels,
}: AntigravityPanelViewProps) {
  const applied = status?.listening === true;
  // 撤销 = 关掉已保存的启用状态；只看 listening 会在端口被占用时把用户卡死。
  const canRevert = status?.enabled === true || applied;
  const enabledModels = models.filter((model) => model.enabled);
  const roleReadyModels = enabledModels.filter((model) => model.orchestrator || model.executor);
  const selected = selectedModelCount(models);
  const missingWindowCount = roleReadyModels.length - selected;
  const roleMissing = enabledModels.length > 0 && roleReadyModels.length === 0;
  const windowMissingOnly = roleReadyModels.length > 0 && selected === 0;
  const disabled = busy !== null || loading;
  const loadError = loadCause !== null ? antigravityErrorText(loadCause) : null;
  const actionError = actionCause !== null ? antigravityErrorText(actionCause) : null;
  const modelNeedle = modelQuery.trim().toLowerCase();
  const visibleModels = modelNeedle
    ? models.filter((model) => [model.displayName, model.modelHash].some((field) => field.toLowerCase().includes(modelNeedle)))
    : models;

  return <section className={styles.panel} aria-busy={loading || busy !== null}>
    {!embedded && <header className={styles.header}>
      <div className={styles.intro}>
        <h3 className={styles.title}>{t("Orchestrator++（Antigravity 接入）")}</h3>
        <p className={styles.hint}>
          {t("模型来自本机模型库；启用后在 Antigravity 的模型选择器和 Orchestrator/Executor 角色里出现。")}
        </p>
      </div>
      {loading
        ? <StatusPill tone="idle">{t("检查中…")}</StatusPill>
        : <StatusPill tone={applied ? "ok" : "idle"}>{applied ? t("网关已启用") : t("网关未启用")}</StatusPill>}
    </header>}

    {actionError && <AntigravityErrorAlert error={actionError} />}

    {loading
      ? <div className={styles.loading} role="status" aria-live="polite">{t("正在加载模型与接管状态…")}</div>
      : loadError
        ? <EmptyState
            compact
            icon={alertCircleIcon}
            tone="bad"
            title={t("无法读取 Antigravity 接入状态")}
            description={<>
              <span>{loadError.message}</span>
              {loadError.detail && <details className={styles.errorDetails}>
                <summary>{t("详情")}</summary>
                <pre className={styles.errorDetailText}>{loadError.detail}</pre>
              </details>}
            </>}
            actions={<Button onClick={onRetry}>{t("重试")}</Button>}
          />
        : <>
            {models.length === 0
              ? <EmptyState compact icon={providerIcon} title={t("模型库为空，请先在模型页添加模型。")} />
              : <>
                  {onModelQueryChange && <div className={styles.modelToolbar}>
                    <SearchInput
                      className={styles.modelSearch}
                      value={modelQuery}
                      onValueChange={onModelQueryChange}
                      ariaLabel={t("搜索模型")}
                      placeholder={t("搜索模型名称或 ID…")}
                    />
                    <button type="button" className={styles.toolbarButton} disabled={disabled || !models.some((model) => model.hasContextWindow && !(model.enabled && model.orchestrator && model.executor))} onClick={onSelectAvailable}>{t("全选可用")}</button>
                    <button type="button" className={styles.toolbarButton} disabled={disabled || !models.some((model) => model.enabled)} onClick={onClearSelection}>{t("清空")}</button>
                  </div>}
                  <div className={styles.modelList} role="group" aria-label={t("Antigravity 模型与角色")}>
                    {visibleModels.length === 0
                      ? <p className={styles.emptyFilter}>{t("没有匹配的模型")}</p>
                      : visibleModels.map((model) => <div
                          className={styles.modelRow}
                          key={model.modelHash}
                          data-enabled={model.enabled || undefined}
                        >
                          <div className={styles.modelMain}>
                            <Checkbox
                              checked={model.enabled}
                              disabled={disabled}
                              label={model.displayName}
                              onChange={() => onToggle(model.modelHash, "enabled")}
                            />
                            {!model.hasContextWindow && (
                              <StatusPill tone="warn">{t("未填上下文窗口")}</StatusPill>
                            )}
                          </div>
                          <div className={styles.roles} role="group" aria-label={t("模型角色")}>
                            {model.enabled && <>
                              <button
                                type="button"
                                className={styles.role}
                                data-active={model.orchestrator || undefined}
                                aria-pressed={model.orchestrator}
                                disabled={disabled}
                                onClick={() => onToggle(model.modelHash, "orchestrator")}
                              >Orchestrator</button>
                              <button
                                type="button"
                                className={styles.role}
                                data-active={model.executor || undefined}
                                aria-pressed={model.executor}
                                disabled={disabled}
                                onClick={() => onToggle(model.modelHash, "executor")}
                              >Executor</button>
                            </>}
                          </div>
                        </div>)}
                  </div>
                </>}

            <div className={styles.summary}>
              <span>{t("已选 {selected} 个模型（需分配 Orchestrator 或 Executor 角色）。", { selected })}</span>
              {selected === 0 && models.length > 0 && <span className={styles.warning} role="note">
                {windowMissingOnly
                  ? t("勾选的模型未配置上下文窗口，无法暴露给 Antigravity：请先在模型页编辑模型，展开「高级」并填写上下文窗口 Token（4096–10000000）。")
                  : roleMissing
                    ? t("勾选的模型都没有分配角色：请至少给一个模型打开 Orchestrator 或 Executor，否则应用会没有可用模型。")
                    : t("还没有勾选模型：勾选并分配角色后才能应用。")}
              </span>}
              {selected > 0 && missingWindowCount > 0 && <span className={styles.warning} role="note">
                {t("另有 {count} 个已勾选模型未配置上下文窗口，应用时会自动跳过。", { count: missingWindowCount })}
              </span>}
              {onOpenModels && (windowMissingOnly || (selected > 0 && missingWindowCount > 0)) && <div className={styles.summaryActions}>
                <Button size="small" variant="ghost" onClick={onOpenModels}>{t("去模型库补全")}</Button>
              </div>}
            </div>

            <ul className={styles.clients}>
              {(() => {
                const connection = antigravityConnectionView(status, loadCause);
                return <li className={styles.client}>
                  <span className={styles.clientHead}>
                    <span className={styles.clientName}>{t("Antigravity Hub（当前客户端）")}</span>
                    <StatusPill tone={connection.clientPillTone}>{connection.clientPillLabel}</StatusPill>
                  </span>
                  <span className={styles.clientDetail}>{connection.clientDetail}</span>
                </li>;
              })()}
            </ul>

            <footer className={styles.footer}>
              <p className={styles.note}>
                {t("应用会启用本机网关，并以接入模式启动 Antigravity Hub；如果 Hub 已在运行，请完全退出后重新打开。Hub 是否生效以模型选择器出现为准。")}
              </p>
              <div className={styles.actions}>
                <Button
                  onClick={onRevert}
                  disabled={disabled || !canRevert}
                >{busy === "revert" ? t("撤销中…") : t("撤销")}</Button>
                <Button
                  variant="primary"
                  onClick={onApply}
                  disabled={disabled || selected === 0}
                >{busy === "apply" ? t("应用中…") : t("应用")}</Button>
              </div>
            </footer>
          </>}
    <ConfirmDialog
      open={confirmForceRestart}
      destructive
      busy={busy !== null}
      title={t("强制关闭并重启 Antigravity Hub？")}
      cancelLabel={t("取消")}
      confirmLabel={t("强制关闭并应用")}
      onCancel={() => onCancelForceRestart?.()}
      onConfirm={() => onConfirmForceRestart?.()}
    >
      <p>{t("检测到 Antigravity Hub 正在运行但尚未接入本机网关。强制关闭会立即结束所有 Antigravity 进程（未保存的更改可能丢失），随后自动应用配置并以接入模式重启 Hub。")}</p>
    </ConfirmDialog>
  </section>;
}

/** 操作错误：本地化主提示 + 可折叠的服务端原句。 */
export function AntigravityErrorAlert({ error }: { error: AntigravityErrorText }) {
  return <div className={styles.error} role="alert">
    <p className={styles.errorMessage}>{error.message}</p>
    {error.detail && <details className={styles.errorDetails}>
      <summary>{t("详情")}</summary>
      <pre className={styles.errorDetailText}>{error.detail}</pre>
    </details>}
  </div>;
}
