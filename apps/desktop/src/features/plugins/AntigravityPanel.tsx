import { useCallback, useEffect, useState } from "react";
import {
  api,
  type AntigravityModelStatus,
  type AntigravityStatus,
  type AntigravityTakeover,
} from "../../shared/api";
import { Button } from "../../shared/ui/Button";
import { Checkbox } from "../../shared/ui/Checkbox";
import { EmptyState } from "../../shared/ui/EmptyState";
import { StatusPill } from "../../shared/ui/StatusPill";
import { alertCircleIcon, providerIcon } from "../../shared/ui/icons";
import {
  antigravityErrorText,
  antigravityPreApplyWarning,
  antigravityTakeoverDetail,
  type AntigravityErrorText,
} from "./antigravityErrorText";
import styles from "./AntigravityPanel.module.scss";

const DEFAULT_PORT = 43_122;

type BusyKind = "apply" | "revert" | null;
type RoleKey = "enabled" | "orchestrator" | "executor";

/**
 * 已选模型 = 勾选且至少有一个角色。
 *
 * 服务端目录会跳过“两个角色都关掉”的模型（server/src/antigravity/source.rs），所以只勾选
 * 不分配角色不算选择：这里按同一口径计数，避免按钮可点、应用后却报“没有可用模型”。
 */
export function selectedModelCount(models: AntigravityModelStatus[]): number {
  return models.filter((model) => model.enabled && (model.orchestrator || model.executor)).length;
}

/**
 * Orchestrator++（Antigravity 接入）的宿主面板。
 *
 * 面向用户只有两个动作：应用（保存模型选择、启用网关、写回 IDE/CLI、以接入模式
 * 启动 Antigravity）和撤销（还原 IDE/CLI、停用网关）。端口由宿主决定，不暴露给用户。
 * 面板不新增独立页面，入口在插件卡片里。
 */
export function AntigravityPanel() {
  const [status, setStatus] = useState<AntigravityStatus | null>(null);
  const [models, setModels] = useState<AntigravityModelStatus[]>([]);
  const [takeover, setTakeover] = useState<AntigravityTakeover | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadCause, setLoadCause] = useState<unknown>(null);
  const [actionCause, setActionCause] = useState<unknown>(null);
  const [busy, setBusy] = useState<BusyKind>(null);

  const applyStatus = useCallback((next: AntigravityStatus) => {
    setStatus(next);
    setModels(next.models);
    setActionCause(next.error);
  }, []);

  const reloadTakeover = useCallback(async () => {
    try {
      setTakeover(await api.antigravityTakeover());
    } catch {
      // 主错误已经展示；接管状态读不回来时保留上一次快照。
    }
  }, []);

  const refresh = useCallback(async () => {
    setLoading(true);
    setLoadCause(null);
    setActionCause(null);
    try {
      const next = await api.antigravityStatus();
      const nextTakeover = await api.antigravityTakeover();
      applyStatus(next);
      setTakeover(nextTakeover);
    } catch (cause) {
      setLoadCause(cause);
    } finally {
      setLoading(false);
    }
  }, [applyStatus]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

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
      .catch(async (cause) => {
        setActionCause(cause);
        // 接管是两端分别写；失败时可能已经写下其中一端，重新读一次把真实状态显示出来。
        await reloadTakeover();
      })
      .finally(() => setBusy(null));
  };

  const port = status?.port ?? DEFAULT_PORT;

  const apply = () => run("apply", async () => {
    const next = await api.setAntigravity({ enabled: true, port, bindings: bindings() });
    applyStatus(next);
    if (next.error) return;
    try {
      setTakeover(await api.setAntigravityTakeover("apply"));
    } catch (cause) {
      setActionCause(cause);
      await reloadTakeover();
      return;
    }
    if (next.hubExe) {
      try {
        applyStatus(await api.launchAntigravity());
      } catch (cause) {
        setActionCause(cause);
      }
    }
  });

  const revert = () => run("revert", async () => {
    try {
      setTakeover(await api.setAntigravityTakeover("revert"));
    } catch (cause) {
      await reloadTakeover();
      throw cause;
    }
    applyStatus(await api.setAntigravity({ enabled: false, port, bindings: bindings() }));
  });

  const toggle = (hash: string, key: RoleKey) => {
    if (busy || loading) return;
    setModels((rows) => rows.map((row) => (
      row.modelHash === hash ? { ...row, [key]: !row[key] } : row
    )));
  };

  return <AntigravityPanelView
    loading={loading}
    loadCause={loadCause}
    actionCause={actionCause}
    status={status}
    models={models}
    takeover={takeover}
    busy={busy}
    onRetry={() => void refresh()}
    onToggle={toggle}
    onApply={() => void apply()}
    onRevert={() => void revert()}
  />;
}

export interface AntigravityPanelViewProps {
  loading: boolean;
  /** 首次加载失败的原因；非空时面板只显示错误态。 */
  loadCause: unknown;
  /** 最近一次操作失败的原因，或状态里带回来的启动错误。 */
  actionCause: unknown;
  status: AntigravityStatus | null;
  models: AntigravityModelStatus[];
  takeover: AntigravityTakeover | null;
  busy: BusyKind;
  onRetry: () => void;
  onToggle: (hash: string, key: RoleKey) => void;
  onApply: () => void;
  onRevert: () => void;
}

/**
 * 无状态视图，单独导出是为了测试能直接渲染各种状态（加载/错误/空态/接管 detail）。
 */
export function AntigravityPanelView({
  loading,
  loadCause,
  actionCause,
  status,
  models,
  takeover,
  busy,
  onRetry,
  onToggle,
  onApply,
  onRevert,
}: AntigravityPanelViewProps) {
  const applied = status?.listening === true;
  const enabledCount = models.filter((model) => model.enabled).length;
  const selected = selectedModelCount(models);
  const roleMissing = enabledCount > 0 && selected === 0;
  const disabled = busy !== null || loading;
  const loadError = loadCause !== null ? antigravityErrorText(loadCause) : null;
  const actionError = actionCause !== null ? antigravityErrorText(actionCause) : null;
  const preApplyWarning = antigravityPreApplyWarning(takeover);
  const clientsApplied = takeover !== null && (takeover.ide.applied || takeover.cli.applied);

  return <section className={styles.panel} aria-busy={loading || busy !== null}>
    <header className={styles.header}>
      <div className={styles.intro}>
        <h3 className={styles.title}>{t("Orchestrator++（Antigravity 接入）")}</h3>
        <p className={styles.hint}>
          {t("模型来自本机模型库；启用后在 Antigravity 的模型选择器和 Orchestrator/Executor 角色里出现。")}
        </p>
      </div>
      {loading
        ? <StatusPill tone="idle">{t("检查中…")}</StatusPill>
        : <StatusPill tone={applied ? "ok" : "idle"}>{applied ? t("已启用") : t("未启用")}</StatusPill>}
    </header>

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
              : <div className={styles.modelList} role="group" aria-label={t("Antigravity 模型与角色")}>
                  {models.map((model) => <div
                    className={styles.modelRow}
                    key={model.modelHash}
                    data-enabled={model.enabled || undefined}
                  >
                    <Checkbox
                      checked={model.enabled}
                      disabled={disabled}
                      label={model.displayName}
                      onChange={() => onToggle(model.modelHash, "enabled")}
                    />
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
                </div>}

            <div className={styles.summary}>
              <span>{t("已选 {selected} 个模型（需分配 Orchestrator 或 Executor 角色）。", { selected })}</span>
              {selected === 0 && models.length > 0 && <span className={styles.warning} role="note">
                {roleMissing
                  ? t("勾选的模型都没有分配角色：请至少给一个模型打开 Orchestrator 或 Executor，否则应用会没有可用模型。")
                  : t("还没有勾选模型：勾选并分配角色后才能应用。")}
              </span>}
            </div>

            {takeover && <ul className={styles.clients}>
              {(["ide", "cli"] as const).map((kind) => {
                const client = takeover[kind];
                const detail = antigravityTakeoverDetail(client.detail);
                return <li className={styles.client} key={kind}>
                  <span className={styles.clientHead}>
                    <span className={styles.clientName}>{kind === "ide" ? "Antigravity IDE" : "Antigravity CLI"}</span>
                    <StatusPill tone={client.applied ? "ok" : client.exists ? "idle" : "warn"}>
                      {client.applied ? t("已应用") : client.exists ? t("未应用") : t("未找到")}
                    </StatusPill>
                  </span>
                  {detail && <span className={styles.clientDetail} data-tone={detail.tone}>{detail.text}</span>}
                </li>;
              })}
            </ul>}

            {preApplyWarning && <p className={styles.warning} role="note">{preApplyWarning}</p>}

            <footer className={styles.footer}>
              <p className={styles.note}>
                {t("应用会自动以接入模式启动 Antigravity；如果它已经在运行，请完全退出后重新打开。")}
              </p>
              <div className={styles.actions}>
                <Button
                  onClick={onRevert}
                  disabled={disabled || (!applied && !clientsApplied)}
                >{busy === "revert" ? t("撤销中…") : t("撤销")}</Button>
                <Button
                  variant="primary"
                  onClick={onApply}
                  disabled={disabled || selected === 0}
                >{busy === "apply" ? t("应用中…") : t("应用")}</Button>
              </div>
            </footer>
          </>}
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
