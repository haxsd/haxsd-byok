import { useCallback, useEffect, useState } from "react";
import {
  api,
  type AntigravityModelStatus,
  type AntigravityStatus,
  type AntigravityTakeover,
} from "../../shared/api";
import { Card } from "../../shared/ui/Card";
import { StatusPill } from "../../shared/ui/StatusPill";
import styles from "./AntigravityPanel.module.scss";

/**
 * Orchestrator++（Antigravity 接入）的宿主入口。
 *
 * 放在插件页顶部，不新增独立接管页面：启用后由宿主网关提供模型目录，
 * “启动 Antigravity”用带环境变量的新进程打开 Hub；IDE/CLI 的写入是显式动作。
 */
export function AntigravityPanel() {
  const [status, setStatus] = useState<AntigravityStatus | null>(null);
  const [models, setModels] = useState<AntigravityModelStatus[]>([]);
  const [port, setPort] = useState(43_122);
  const [takeover, setTakeover] = useState<AntigravityTakeover | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const refreshTakeover = useCallback(async () => {
    try {
      setTakeover(await api.antigravityTakeover());
    } catch {
      setTakeover(null);
    }
  }, []);

  const applyStatus = useCallback((next: AntigravityStatus) => {
    setStatus(next);
    setModels(next.models);
    setPort(next.port);
    setError(next.error);
  }, []);

  const refresh = useCallback(async () => {
    try {
      applyStatus(await api.antigravityStatus());
      await refreshTakeover();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    }
  }, [applyStatus, refreshTakeover]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const run = async (action: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await action();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setBusy(false);
    }
  };

  const save = (enabled: boolean) => run(async () => {
    const bindings = models.map((model) => ({
      modelHash: model.modelHash,
      enabled: model.enabled,
      orchestrator: model.enabled && model.orchestrator,
      executor: model.enabled && model.executor,
    }));
    applyStatus(await api.setAntigravity({ enabled, port, bindings }));
    await refreshTakeover();
  });

  const toggle = (hash: string, key: "enabled" | "orchestrator" | "executor") => {
    setModels((rows) => rows.map((row) => (
      row.modelHash === hash ? { ...row, [key]: !row[key] } : row
    )));
  };

  const applied = status?.listening === true;
  const selected = models.filter((model) => model.enabled).length;

  return <Card className={styles.panel}>
    <div className={styles.header}>
      <div>
        <div className={styles.title}>{t("Orchestrator++（Antigravity 接入）")}</div>
        <div className={styles.hint}>
          {t("模型来自本机模型库；启用后在 Antigravity 的模型选择器和 Orchestrator/Executor 角色里出现。")}
        </div>
      </div>
      <StatusPill tone={applied ? "ok" : "idle"}>
        {applied ? t("网关运行中") : t("未启用")}
      </StatusPill>
    </div>

    {error && <div className={styles.error} role="alert">{error}</div>}

    <div className={styles.controls}>
      <label className={styles.portLabel}>
        {t("端口")}
        <input
          className={styles.port}
          type="number"
          min={1}
          max={65535}
          value={port}
          onChange={(event) => setPort(Number(event.target.value) || 0)}
          disabled={busy}
        />
      </label>
      <span className={styles.hint}>
        {t("已选 {selected} 个模型；未勾选时不会启用。", { selected })}
      </span>
    </div>

    <div className={styles.models}>
      {models.length === 0
        ? <div className={styles.hint}>{t("模型库为空，请先在模型页添加模型。")}</div>
        : models.map((model) => <div className={styles.model} key={model.modelHash}>
            <input
              type="checkbox"
              aria-label={model.displayName}
              checked={model.enabled}
              onChange={() => toggle(model.modelHash, "enabled")}
              disabled={busy}
            />
            <span className={styles.modelName}>{model.displayName}</span>
            <span className={styles.roles}>
              <label>
                <input
                  type="checkbox"
                  checked={model.orchestrator}
                  onChange={() => toggle(model.modelHash, "orchestrator")}
                  disabled={busy || !model.enabled}
                />
                Orchestrator
              </label>
              <label>
                <input
                  type="checkbox"
                  checked={model.executor}
                  onChange={() => toggle(model.modelHash, "executor")}
                  disabled={busy || !model.enabled}
                />
                Executor
              </label>
            </span>
          </div>)}
    </div>

    <div className={styles.actions}>
      <button type="button" className={styles.primary} onClick={() => void save(true)} disabled={busy || selected === 0}>
        {t("保存并启用")}
      </button>
      <button type="button" className={styles.secondary} onClick={() => void save(false)} disabled={busy}>
        {t("停用")}
      </button>
      <button
        type="button"
        className={styles.secondary}
        onClick={() => void run(async () => applyStatus(await api.launchAntigravity()))}
        disabled={busy || !applied}
        title={status?.hubExe ?? t("未检测到 Antigravity Hub")}
      >
        {t("启动 Antigravity")}
      </button>
      <button
        type="button"
        className={styles.secondary}
        onClick={() => void run(async () => setTakeover(await api.setAntigravityTakeover("apply")))}
        disabled={busy || !applied}
      >
        {t("应用到 IDE/CLI")}
      </button>
      <button
        type="button"
        className={styles.secondary}
        onClick={() => void run(async () => setTakeover(await api.setAntigravityTakeover("revert")))}
        disabled={busy || !applied}
      >
        {t("撤销 IDE/CLI")}
      </button>
    </div>

    <div className={styles.takeover}>
      {takeover && (["ide", "cli"] as const).map((kind) => {
        const client = takeover[kind];
        return <div className={styles.takeoverRow} key={kind}>
          <span className={styles.takeoverName}>{kind === "ide" ? "IDE" : "CLI"}</span>
          <StatusPill tone={client.applied ? "ok" : client.exists ? "idle" : "warn"}>
            {client.applied ? t("已应用") : client.exists ? t("未应用") : t("未找到")}
          </StatusPill>
          {client.path && <span className={styles.path} title={client.path}>{client.path}</span>}
          {client.detail && <span className={styles.hint}>{client.detail}</span>}
        </div>;
      })}
    </div>

    <div className={styles.hint}>
      {t("Hub 需要先完全退出；启动会用网关环境变量打开新进程。IDE settings.json 写回后不保留 JSONC 注释。")}
    </div>
  </Card>;
}
