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
import { providerIcon } from "../../shared/ui/icons";
import styles from "./AntigravityPanel.module.scss";

const DEFAULT_PORT = 43_122;

type BusyKind = "apply" | "revert" | null;

function asError(cause: unknown) {
  return cause instanceof Error ? cause.message : String(cause);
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
  const [busy, setBusy] = useState<BusyKind>(null);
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
    setError(next.error);
  }, []);

  const refresh = useCallback(async () => {
    try {
      applyStatus(await api.antigravityStatus());
      await refreshTakeover();
    } catch (cause) {
      setError(asError(cause));
    }
  }, [applyStatus, refreshTakeover]);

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
    setError(null);
    void action()
      .catch((cause) => setError(asError(cause)))
      .finally(() => setBusy(null));
  };

  const port = status?.port ?? DEFAULT_PORT;
  const applied = status?.listening === true;
  const selected = models.filter((model) => model.enabled).length;
  const clientsApplied = takeover !== null && (takeover.ide.applied || takeover.cli.applied);

  const apply = () => run("apply", async () => {
    const next = await api.setAntigravity({ enabled: true, port, bindings: bindings() });
    applyStatus(next);
    setTakeover(await api.setAntigravityTakeover("apply"));
    if (next.hubExe) {
      try {
        applyStatus(await api.launchAntigravity());
      } catch (cause) {
        setError(asError(cause));
      }
    }
  });

  const revert = () => run("revert", async () => {
    setTakeover(await api.setAntigravityTakeover("revert"));
    applyStatus(await api.setAntigravity({ enabled: false, port, bindings: bindings() }));
  });

  const toggle = (hash: string, key: "enabled" | "orchestrator" | "executor") => {
    if (busy) return;
    setModels((rows) => rows.map((row) => (
      row.modelHash === hash ? { ...row, [key]: !row[key] } : row
    )));
  };

  return <section className={styles.panel}>
    <header className={styles.header}>
      <div className={styles.intro}>
        <h3 className={styles.title}>{t("Orchestrator++（Antigravity 接入）")}</h3>
        <p className={styles.hint}>
          {t("模型来自本机模型库；启用后在 Antigravity 的模型选择器和 Orchestrator/Executor 角色里出现。")}
        </p>
      </div>
      <StatusPill tone={applied ? "ok" : "idle"}>{applied ? t("已启用") : t("未启用")}</StatusPill>
    </header>

    {error && <div className={styles.error} role="alert">{error}</div>}

    {models.length === 0
      ? <EmptyState compact icon={providerIcon} title={t("模型库为空，请先在模型页添加模型。")} />
      : <div className={styles.modelList} role="group" aria-label={t("选择模型")}>
          {models.map((model) => <div
            className={styles.modelRow}
            key={model.modelHash}
            data-enabled={model.enabled || undefined}
          >
            <Checkbox
              checked={model.enabled}
              disabled={busy !== null}
              label={model.displayName}
              onChange={() => toggle(model.modelHash, "enabled")}
            />
            <div className={styles.roles} aria-label="Orchestrator / Executor">
              {model.enabled && <>
                <button
                  type="button"
                  className={styles.role}
                  data-active={model.orchestrator || undefined}
                  aria-pressed={model.orchestrator}
                  disabled={busy !== null}
                  onClick={() => toggle(model.modelHash, "orchestrator")}
                >Orchestrator</button>
                <button
                  type="button"
                  className={styles.role}
                  data-active={model.executor || undefined}
                  aria-pressed={model.executor}
                  disabled={busy !== null}
                  onClick={() => toggle(model.modelHash, "executor")}
                >Executor</button>
              </>}
            </div>
          </div>)}
        </div>}

    <div className={styles.summary}>
      <span>{t("已选 {selected} 个模型；未勾选时不会启用。", { selected })}</span>
      {takeover && <div className={styles.clients}>
        {(["ide", "cli"] as const).map((kind) => {
          const client = takeover[kind];
          return <span className={styles.client} key={kind} title={client.path ?? undefined}>
            <span className={styles.clientName}>{kind === "ide" ? "Antigravity IDE" : "Antigravity CLI"}</span>
            <StatusPill tone={client.applied ? "ok" : client.exists ? "idle" : "warn"}>
              {client.applied ? t("已应用") : client.exists ? t("未应用") : t("未找到")}
            </StatusPill>
          </span>;
        })}
      </div>}
    </div>

    <footer className={styles.footer}>
      <p className={styles.note}>
        {t("应用会自动以接入模式启动 Antigravity；如果它已经在运行，请完全退出后重新打开。")}
      </p>
      <div className={styles.actions}>
        <Button
          onClick={() => void revert()}
          disabled={busy !== null || (!applied && !clientsApplied)}
        >{busy === "revert" ? t("撤销中…") : t("撤销")}</Button>
        <Button
          variant="primary"
          onClick={() => void apply()}
          disabled={busy !== null || selected === 0}
        >{busy === "apply" ? t("应用中…") : t("应用")}</Button>
      </div>
    </footer>
  </section>;
}
