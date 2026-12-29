import { useEffect, useState } from "react";
import { useNavigate } from "react-router-dom";
import { api, configuredPluginModels, type CodexSettings, type CodexUiCacheStatus } from "../../shared/api";
import { useI18n } from "../../i18n/store";
import { appStore, useAppStore } from "../../shared/store/appStore";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { TitledCard } from "../../shared/ui/TitledCard";
import { StatusHero } from "../../shared/ui/StatusHero";
import { StatusPill } from "../../shared/ui/StatusPill";
import { PageTitle } from "../../shared/ui/PageTitle";
import { useMessage } from "../../shared/ui/message";
import { PageContent } from "../../shell/layout/PageContent";
import { ConfirmDialog } from "../../shared/ui/ConfirmDialog";
import { clientErrorText } from "../harness/harnessErrorText";
import { CodexConflictCard } from "./CodexConflictCard";
import { CodexUiCacheNote } from "./CodexUiCacheNote";
import { CodexSettingsForm, type CodexLockReason } from "./CodexSettingsForm";
import { codexModelAvailability, codexModelSelectionBlocked } from "./codexModelOptions";
import {
  codexActionGate,
  codexApplyNeedsSignInConfirm,
  codexClientStage,
  codexConnectionView,
  codexLoginView,
  codexVerdictDescription,
} from "./codexConnectionView";
import { HarnessCapabilities } from "../harness/HarnessCapabilities";
import { Icon } from "../../shared/ui/Icon";
import { alertCircleIcon, settingsIcon } from "../../shared/ui/icons";
import styles from "./CodexSettingsPage.module.scss";

/**
 * 保存/应用/撤销共用的刷新语义：操作失败也要读取一次真实状态，避免卡片停在旧值；
 * 刷新失败只保留/暴露原错误，不能把失败伪装成成功。
 */
export async function runCodexAction(
  operation: () => Promise<void>,
  onError: (cause: unknown) => void,
): Promise<void> {
  try {
    await operation();
    await appStore.refresh();
  } catch (cause) {
    onError(cause);
    await appStore.refresh().catch(() => undefined);
  }
}

/** 页面共用的一条错误提示；测试也通过它验证真实 A→B 失败文案。 */
export function CodexErrorAlert({ cause }: { cause: unknown }) {
  return <div className={styles.errorBanner} role="alert">
    <Icon icon={alertCircleIcon} size="1.05em" />
    <span>{clientErrorText(cause)}</span>
  </div>;
}

export function CodexSettingsPage() {
  const { models, plugins, codexStatus, developerMode } = useAppStore();
  const { locale } = useI18n();
  const navigate = useNavigate();
  const [saved, setSaved] = useState<CodexSettings | null>(null);
  const [draft, setDraft] = useState<CodexSettings | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const [uiCache, setUiCache] = useState<CodexUiCacheStatus | null>(null);
  const [uiCacheError, setUiCacheError] = useState<unknown>(null);
  const [reloadKey, setReloadKey] = useState(0);
  // 未登录 ChatGPT 时点「应用到 Codex」先确认：Work 界面可能无法新建任务。
  const [confirmApply, setConfirmApply] = useState(false);
  const [confirmForce, setConfirmForce] = useState(false);
  const [confirmRestore, setConfirmRestore] = useState(false);
  const message = useMessage();
  // 模型库里的插件模型只是为了让设置页说清「为什么它们不能选」，不进入 Codex 目录。
  const pluginModels = configuredPluginModels(plugins);
  useEffect(() => {
    let disposed = false;
    setError(null);
    void api.codexSettings().then(settings => { if (!disposed) { setSaved(settings); setDraft(settings); setError(null); } })
      .catch(cause => { if (!disposed) setError(cause); });
    return () => { disposed = true; };
  }, [reloadKey]);
  useEffect(() => {
    // 这是国内网络下 Codex 官方 Statsig 开关的界面回退说明，只在中文界面显示。
    if (locale !== "zh-CN") {
      setUiCache(null);
      setUiCacheError(null);
      return;
    }
    let disposed = false;
    setUiCacheError(null);
    void api.codexUiCache().then(status => { if (!disposed) setUiCache(status); })
      .catch(cause => { if (!disposed) setUiCacheError(cause); });
    return () => { disposed = true; };
  }, [locale, reloadKey]);
  const view = codexConnectionView(codexStatus);
  const login = codexLoginView(codexStatus);
  const clientStage = codexClientStage(codexStatus);
  const modelCount = saved?.model_hashes.length ?? 0;
  const modelAvailability = draft ? codexModelAvailability(models, pluginModels, draft.model_hashes) : null;
  const modelSelectionBlocked = modelAvailability ? codexModelSelectionBlocked(modelAvailability) : false;
  const dirty = JSON.stringify(saved) !== JSON.stringify(draft);
  const applied = Boolean(codexStatus?.configured && codexStatus.conflict_kind === "none");
  const hybridNeedsLogin = Boolean(draft?.mode === "hybrid" && codexStatus && !codexStatus.chatgpt_signed_in);
  const locked = Boolean(codexStatus && codexStatus.conflict_kind !== "none");
  const lockReason: CodexLockReason = codexStatus?.conflict_kind === "unreadable"
    ? "unreadable"
    : codexStatus?.conflict_kind === "foreign_provider" && !codexStatus.restorable
      ? "foreign"
      : codexStatus?.restorable
        ? "restore"
        : "blocked";
  // 两个按钮的可用条件集中在 codexConnectionView 里：撤销看接管凭证（restorable），
  // 应用只允许在没有冲突/策略覆盖/半写状态时点击。
  const gate = codexActionGate(codexStatus, { dirty, enabled: Boolean(saved?.enabled) });
  const action = async (operation: () => Promise<void>) => {
    setBusy(true); setError(null);
    try { await runCodexAction(operation, setError); }
    catch (cause) {
      setError(cause);
      message.error(clientErrorText(cause));
    }
    finally { setBusy(false); }
  };
  const repairUiCache = () => action(async () => {
    const next = await api.repairCodexUiCache();
    setUiCache(next);
    if (next.state === "ready") message(t("Codex 界面缓存已恢复"));
    else if (next.state === "blocked") message(t("请先完全退出 Codex，再恢复界面缓存"));
  });
  const save = () => {
    if (!draft || modelSelectionBlocked) return;
    return action(async () => {
      const canEnable = draft.model_hashes.length > 0 && Boolean(draft.default_model_hash);
      const settings = await api.setCodexSettings({ ...draft, enabled: applied || canEnable });
      setSaved(settings); setDraft(settings); message(t("Codex 设置已保存"));
    });
  };
  const apply = () => action(async () => {
    if (draft && (dirty || !saved?.enabled)) {
      const settings = await api.setCodexSettings({ ...draft, enabled: true });
      setSaved(settings); setDraft(settings);
    }
    await api.applyCodex();
    message(t("Codex 配置已应用。请完全退出 Codex 后重开，让客户端读取新的模型配置。"));
  });
  const requestApply = () => {
    if (codexApplyNeedsSignInConfirm(codexStatus)) {
      setConfirmApply(true);
      return;
    }
    void apply();
  };
  const restore = () => action(async () => {
    const status = await api.restoreCodex();
    message(status.restore_preserved.length > 0
      ? t("Codex 配置已恢复；这些你后来改过的字段已保留：{fields}", { fields: status.restore_preserved.join(", ") })
      : t("Codex 配置已恢复"));
  });
  const forceApply = () => action(async () => {
    await api.applyCodex(true);
    message(t("已强制接管 Codex 配置。请完全退出 Codex 后重开。"));
  });
  const primary = (() => {
    if (!draft || !saved) return { label: t("读取中…"), disabled: true, run: () => undefined };
    const selectableCount = modelAvailability
      ? modelAvailability.options.length
        - modelAvailability.blockedPluginSelections.length
        - modelAvailability.blockedContextSelections.length
        - modelAvailability.missingSelections.length
      : models.length;
    if (models.length === 0 || selectableCount <= 0) {
      return { label: t("管理模型"), disabled: false, run: () => void navigate("/models") };
    }
    if (!draft.model_hashes.length) {
      return { label: t("请先选择模型"), disabled: true, run: () => undefined };
    }
    if (!applied) {
      return { label: t("应用到 Codex"), disabled: busy || locked || modelSelectionBlocked, run: requestApply };
    }
    if (dirty) {
      return { label: t("保存"), disabled: busy || locked || modelSelectionBlocked, run: () => void save() };
    }
    return { label: t("查看调用记录"), disabled: false, run: () => void navigate("/calls") };
  })();
  const alertCause = error ?? codexStatus?.last_error ?? codexStatus?.managed_error;
  const content = <div className={styles.page}>
    <Card as="section">
      <StatusHero
        connected={view.state === "taken-over"}
        tone={view.tone === "bad" ? "bad" : view.tone === "warn" ? "warn" : view.state === "taken-over" ? "ok" : "idle"}
        title={view.label}
        description={codexVerdictDescription(view.state)}
        stages={[
          { key: "codex", label: "Codex", detail: clientStage.detail, state: clientStage.state },
          { key: "gateway", label: t("本机网关"), detail: !codexStatus ? t("读取中…") : codexStatus.listening ? t("运行中") : t("未监听"), state: !codexStatus ? "unknown" : codexStatus.listening ? "up" : view.state === "disabled" ? "unknown" : "down" },
          { key: "models", label: t("模型库"), detail: modelCount ? t("{count} 个模型", { count: modelCount }) : t("未选择模型"), state: modelCount ? "up" : "unknown", onClick: () => void navigate("/models") },
        ]}
        steps={[]}
        action={<>
          {gate.restore && <Button size="small" disabled={busy} onClick={() => setConfirmRestore(true)}>{t("撤销接管")}</Button>}
          <Button size="small" variant="primary" disabled={primary.disabled} onClick={primary.run}>{primary.label}</Button>
        </>}
        aside={<div className={styles.aside}>
          <StatusPill tone={login.tone} title={login.title}>{login.label}</StatusPill>
        </div>}
        footnotes={<div className={styles.facts}>
          <span>{t("接入模式")}：{codexStatus?.mode === "hybrid" ? t("混合模式") : t("本地模式")}</span>
          {developerMode && <span className={styles.home} title={codexStatus?.home}>{t("配置目录")}：{codexStatus?.home ?? t("读取中…")}</span>}
          {developerMode && codexStatus && <span title={t("cloud/enterprise 策略未在本地核对")}>{t("受管要求：仅本地系统")}</span>}
        </div>}
      />
      {alertCause && <CodexErrorAlert cause={alertCause} />}
    </Card>
    <CodexConflictCard status={codexStatus} onForce={() => setConfirmForce(true)} forceBusy={busy} />
    {locale === "zh-CN" && <CodexUiCacheNote status={uiCache} busy={busy} error={uiCacheError} onRepair={() => void repairUiCache()} />}
    <TitledCard title={t("接入配置")} icon={settingsIcon} collapsible defaultExpanded storageKey="codex-settings" badge={<StatusPill tone="idle">{t("{count} 个模型", { count: modelCount })}</StatusPill>}>
      {draft
        ? <CodexSettingsForm draft={draft} models={models} pluginModels={pluginModels} locked={locked || busy} lockReason={lockReason} applied={applied} hybridNeedsLogin={hybridNeedsLogin} onChange={setDraft} />
        : error
          ? <div className={styles.note}><span>{t("读取失败")}</span><Button size="small" onClick={() => setReloadKey(key => key + 1)}>{t("重试")}</Button></div>
          : <p className={styles.note}>{t("加载中…")}</p>}
    </TitledCard>
    <HarnessCapabilities client="codex" collapsible />
    {dirty && !locked && <Card className={styles.saveBar}>
      <span>{t("有未保存的改动")}</span>
      <div className={styles.saveBarActions}>
        <Button size="small" disabled={busy} onClick={() => { if (saved) setDraft(saved); }}>{t("放弃改动")}</Button>
        <Button size="small" variant="primary" disabled={busy || modelSelectionBlocked} onClick={() => void save()}>{t("保存")}</Button>
      </div>
    </Card>}
  </div>;
  return <>
    <ConfirmDialog
      open={confirmRestore}
      destructive
      title={t("撤销 Codex 接管？")}
      cancelLabel={t("取消")}
      confirmLabel={t("撤销接管")}
      busy={busy}
      onCancel={() => setConfirmRestore(false)}
      onConfirm={() => { setConfirmRestore(false); void restore(); }}
    >
      <p>{t("撤销会把 Codex 配置还原为接管前的基线；若之后还要使用本机网关，可再次应用。")}</p>
    </ConfirmDialog>
    <ConfirmDialog
      open={confirmForce}
      destructive
      title={t("强制接管 Codex？")}
      cancelLabel={t("取消")}
      confirmLabel={t("覆盖并接管")}
      busy={busy}
      onCancel={() => setConfirmForce(false)}
      onConfirm={() => { setConfirmForce(false); void forceApply(); }}
    >
      <p>{t("这会覆盖 Codex 当前的模型服务配置与路由，并保留一份可恢复基线；撤销接管时会还原。现有 Codex 进程不会被结束。")}</p>
    </ConfirmDialog>
    <ConfirmDialog
      open={confirmApply}
      title={t("还没登录 ChatGPT")}
      confirmLabel={t("仍然应用")}
      busy={busy}
      onCancel={() => setConfirmApply(false)}
      onConfirm={() => { setConfirmApply(false); void apply(); }}
    >
      <p>{t("接管只替换模型路由，不修改 Codex 的登录方式或界面模式。未登录时 Work 界面可能无法新建任务，建议先登录。")}</p>
    </ConfirmDialog>
    <PageContent
      title={<PageTitle
        title="Codex"
        status={<StatusPill tone={view.tone}>{view.label}</StatusPill>}
        meta={t("模型请求走本机网关，工具与审批仍由 Codex 执行")}
      />}
      sections={[{ key: "codex", estimatedHeight: 820, content }]}
    />
  </>;
}
