import { useEffect, useMemo, useState } from "react";
import {
  api,
  type AntigravityExecutorSettings,
  type AntigravityExecutorStatus,
  type Model,
  type PluginDescriptor,
} from "../../../shared/api";
import { useI18n } from "../../../i18n/store";
import { Button } from "../../../shared/ui/Button";
import { ConfirmDialog } from "../../../shared/ui/ConfirmDialog";
import { FormField, TextInput } from "../../../shared/ui/FormControls";
import { Modal } from "../../../shared/ui/Modal";
import { ModelSelect } from "../../../shared/ui/ModelSelect";
import { StatusPill } from "../../../shared/ui/StatusPill";
import { Switch } from "../../../shared/ui/Switch";
import { useMessage } from "../../../shared/ui/message";
import { useAppStoreSelector } from "../../../shared/store/appStore";
import { portInputValue } from "../../../shared/utils/portInput";
import {
  antigravityExecutorHostState,
  integrationPill,
  integrationStatusSummary,
} from "../integrationPill";
import { buildOrchestratorModelOptions } from "./orchestratorModelOptions";
import styles from "./OrchestratorPlusModal.module.scss";

const DEFAULT_PORT = 43_122;

export function OrchestratorPlusModal({
  open,
  settings,
  status,
  models,
  plugins,
  loading,
  loadError,
  onRetry,
  onClose,
  onSaved,
}: {
  open: boolean;
  settings: AntigravityExecutorSettings | null;
  status: AntigravityExecutorStatus | null;
  models: Model[];
  plugins: PluginDescriptor[];
  loading: boolean;
  loadError?: string | null;
  onRetry?: () => void;
  onClose: () => void;
  onSaved: (status: AntigravityExecutorStatus) => void;
}) {
  const { locale } = useI18n();
  const message = useMessage();
  const [enabled, setEnabled] = useState(false);
  const [modelId, setModelId] = useState("");
  const [port, setPort] = useState(DEFAULT_PORT);
  const [restartHubOnDisable, setRestartHubOnDisable] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [pendingLaunch, setPendingLaunch] = useState<"executor" | "native" | null>(null);
  const developerMode = useAppStoreSelector((state) => state.developerMode);

  const settingsKey = settings
    ? `${settings.enabled}:${settings.port}:${settings.model_id}`
    : "";

  useEffect(() => {
    if (!open) return;
    setEnabled(settings?.enabled ?? status?.enabled ?? false);
    setModelId(settings?.model_id ?? status?.model_id ?? "");
    setPort(settings?.port ?? status?.port ?? DEFAULT_PORT);
    setRestartHubOnDisable(false);
    setError(null);
    // 仅在弹窗打开或服务端 Settings 变化时同步草稿，避免轮询 Status 覆盖用户输入。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, settingsKey]);

  const modelOptions = useMemo(
    () => buildOrchestratorModelOptions(models, plugins, locale, modelId),
    [models, plugins, locale, modelId],
  );

  const hostState = antigravityExecutorHostState(status);
  const badge = integrationPill(hostState);
  const summary = integrationStatusSummary(hostState);
  const wasEnabled = Boolean(settings?.enabled);
  const settingsReady = settings !== null;
  const formDisabled = busy || loading || !settingsReady;
  const canLaunchHub = Boolean(status?.enabled && status?.listening && status?.hub_installed);
  const canRestartNativeHub = Boolean(status?.hub_installed && !status?.enabled && (status?.hub_running || status?.has_residual_config));
  const showResidualWarning = Boolean(!status?.enabled && status?.has_residual_config);
  const canCleanup = showResidualWarning;

  const save = async () => {
    if (busy || loading || !settingsReady) return;
    if (!Number.isInteger(port) || port < 1024 || port > 65535) {
      setError(t("端口范围须在 1024–65535 之间。"));
      return;
    }
    if (enabled && !modelId.trim()) {
      setError(t("启用前请先选择一个执行模型。"));
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const next = await api.setAntigravityExecutorSettings({
        enabled,
        port,
        model_id: modelId.trim(),
        restart_hub: !enabled && restartHubOnDisable,
      });
      onSaved(next);
      message(t("Orchestrator++ 设置已保存"));
    } catch (cause) {
      setError(errorText(cause));
      message.error(cause);
    } finally {
      setBusy(false);
    }
  };

  const launch = async (direct: boolean) => {
    if (busy || loading) return;
    setBusy(true);
    setError(null);
    try {
      const next = await api.launchAntigravityExecutorHub({ restart: true, direct });
      onSaved(next);
      message(direct ? t("已以原生模式重启 Antigravity Hub") : t("已重启 Antigravity Hub"));
    } catch (cause) {
      setError(errorText(cause));
      message.error(cause);
    } finally {
      setBusy(false);
    }
  };

  const cleanup = async () => {
    if (busy || loading) return;
    setBusy(true);
    setError(null);
    try {
      const next = await api.cleanupAntigravityExecutorResidual();
      onSaved(next);
      message(t("已清理自定义执行模型残留配置"));
    } catch (cause) {
      setError(errorText(cause));
      message.error(cause);
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <Modal
        open={open}
        wide
        busy={busy}
        title="Orchestrator++"
        onClose={onClose}
        onSubmit={() => void save()}
        submitLabel={t("保存并应用")}
        submitDisabled={loading || busy || !settingsReady}
      >
      <div className={styles.content}>
        <div className={styles.headerRow}>
          <p className={styles.lead}>
            {t("仅替换 Antigravity Orchestrator 模式的执行模型（Executor Model），不改动主模型列表与 Orchestrator 规划模型；关闭插件或退出应用时自动清理残留配置，使 Antigravity 无损退回官方原生执行模型。")}
          </p>
          <StatusPill tone={badge.tone}>{badge.label}</StatusPill>
        </div>

        <div className={styles.statusCard}>
          {summary ? (
            <>
              <div className={styles.statusLines}>
                <span className={styles.statusLine} data-tone={badge.tone}>{summary.gateway}</span>
                <span className={styles.statusLine}>{summary.clients}</span>
                {(status?.model_display_name || status?.model_id) && (
                  <span className={styles.statusLine}>
                    {t("执行模型：{model}", { model: status.model_display_name || status.model_id })}
                  </span>
                )}
                {developerMode && status?.listening && (
                  <span className={styles.statusLine}>
                    {t("模型目录 {catalog} · 角色实验 {experiments} · 执行请求 {requests}", {
                      catalog: status.catalog_fetches,
                      experiments: status.experiments_fetches,
                      requests: status.executor_requests,
                    })}
                  </span>
                )}
              </div>
            </>
          ) : (
            <span className={styles.statusLine}>{t("暂时读不到接入状态。")}</span>
          )}
          {status?.last_error && (
            <div className={styles.errorBox} role="alert">
              {t("最近一次错误：{error}", { error: status.last_error })}
            </div>
          )}
          {loadError && !settingsReady && (
            <div className={styles.warningBox} role="alert">
              <span>{t("读取配置失败：{error}", { error: loadError })}</span>
              {onRetry && (
                <Button size="small" variant="secondary" disabled={busy || loading} onClick={onRetry}>
                  {t("重试")}
                </Button>
              )}
            </div>
          )}
          {showResidualWarning && (
            <div className={styles.warningBox} role="status">
              <span>{t("检测到 Antigravity 配置文件（.gemini/config/config.json）中仍存在自定义执行模型残留，建议清理以退回官方原生执行模型。")}</span>
              <Button size="small" variant="secondary" disabled={busy || loading || !canCleanup} onClick={() => void cleanup()}>
                {t("清理残留配置")}
              </Button>
            </div>
          )}
        </div>

        <div className={styles.form}>
          <div className={styles.switchRow}>
            <div className={styles.switchCopy}>
              <strong>{t("启用 Orchestrator++ 自定义执行模型")}</strong>
              <span>{t("开启后仅向 Antigravity 暴露一个自定义执行模型槽位，其余官方模型与 Orchestrator 规划不受影响。")}</span>
            </div>
            <Switch
              checked={enabled}
              label={t("启用 Orchestrator++")}
              disabled={formDisabled}
              onChange={setEnabled}
            />
          </div>

          {!enabled && (wasEnabled || status?.hub_running) && (
            <label className={styles.checkLine}>
              <input
                type="checkbox"
                checked={restartHubOnDisable}
                disabled={formDisabled}
                onChange={(event) => setRestartHubOnDisable(event.target.checked)}
              />
              <span>{t("关闭后同时以原生模式重启 Antigravity Hub")}</span>
            </label>
          )}

          <FormField label={t("执行模型")} hint={t("仅选择模型库中已配置的单个模型，复用现有路由与凭据")}>
            <ModelSelect
              mode="single"
              label={t("选择执行模型")}
              emptySummary={t("请选择执行模型")}
              options={modelOptions}
              value={modelId}
              disabled={formDisabled}
              onChange={setModelId}
            />
            {modelOptions.length === 0 && (
              <small className={styles.fieldNote}>{t("模型库为空，请先在模型管理中添加并配置模型。")}</small>
            )}
          </FormField>

          <FormField label={t("本地网关端口")} hint={t("仅监听本机回环地址 127.0.0.1，范围 1024–65535")}>
            <TextInput
              aria-label={t("本地网关端口")}
              type="number"
              min={1024}
              max={65535}
              value={port}
              disabled={formDisabled}
              onChange={(event) => setPort(portInputValue(event.target.value))}
            />
          </FormField>

          {error && <div className={styles.errorBox} role="alert">{error}</div>}
        </div>

        <div className={styles.actionRow}>
          <Button disabled={busy || loading || !canLaunchHub} onClick={() => setPendingLaunch("executor")}>
            {t("启动 / 重启 Antigravity Hub")}
          </Button>
          <Button disabled={busy || loading || !canRestartNativeHub} onClick={() => setPendingLaunch("native")}>
            {t("原生模式重启 Hub")}
          </Button>
          <Button className={canCleanup ? styles.dangerAction : styles.cleanupAction} disabled={busy || loading || !canCleanup} onClick={() => void cleanup()}>
            {t("清理残留配置")}
          </Button>
        </div>

        <div className={styles.guide}>
          <strong>{t("使用说明")}</strong>
          <ol>
            <li>{t("在 Antigravity Hub 中使用 Orchestrator 模式；主模型与 Orchestrator 规划模型仍保持官方原生配置。")}</li>
            <li>{t("在模型下拉中选择「Executor Only」分组中的执行模型，请求将经本地网关转发到你配置的已就绪模型。")}</li>
            <li>{t("关闭本扩展或退出应用时，网关自动停止并清理 Antigravity 配置文件（.gemini/config/config.json）中的自定义残留；重启 Antigravity Hub 即可回到原生执行模型。")}</li>
          </ol>
        </div>
      </div>
      </Modal>
      <ConfirmDialog
        open={pendingLaunch !== null}
        destructive
        title={pendingLaunch === "native" ? t("原生模式重启 Antigravity Hub？") : t("重启 Antigravity Hub？")}
        cancelLabel={t("取消")}
        confirmLabel={t("确认重启")}
        busy={busy}
        onCancel={() => setPendingLaunch(null)}
        onConfirm={() => {
          const direct = pendingLaunch === "native";
          setPendingLaunch(null);
          void launch(direct);
        }}
      >
        <p>{pendingLaunch === "native"
          ? t("这会以原生模式重启正在运行的 Antigravity Hub（未保存的编辑可能受影响），是否继续？")
          : t("这会重启正在运行的 Antigravity Hub（未保存的编辑可能受影响），是否继续？")}</p>
      </ConfirmDialog>
    </>
  );
}

function errorText(cause: unknown) {
  return cause instanceof Error ? cause.message : String(cause);
}
