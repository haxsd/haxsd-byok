import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  api,
  type AntigravityExecutorSettings,
  type AntigravityExecutorStatus,
  type PluginRuntimePhase,
  type PluginRuntimeStatus,
} from "../../shared/api";
import { useI18n } from "../../i18n/store";
import { PageContent } from "../../shell/layout/PageContent";
import { appStore, useAppStore } from "../../shared/store/appStore";
import { Card } from "../../shared/ui/Card";
import { Button } from "../../shared/ui/Button";
import { EmptyState } from "../../shared/ui/EmptyState";
import { Modal } from "../../shared/ui/Modal";
import { PageTitle } from "../../shared/ui/PageTitle";
import { SearchInput } from "../../shared/ui/SearchInput";
import { ServiceOfflineState } from "../../shared/ui/ServiceOfflineState";
import { StatusPill, type StatusTone } from "../../shared/ui/StatusPill";
import { alertCircleIcon, puzzleIcon } from "../../shared/ui/icons";
import { useMessage } from "../../shared/ui/message";
import { PluginAddPanel, PluginSettingsPanel } from "./PluginResourcePanels";
import { IntegrationCard } from "./integrations/IntegrationCard";
import { OrchestratorPlusModal } from "./integrations/OrchestratorPlusModal";
import { antigravityExecutorHostState } from "./integrationPill";
import { ProviderPluginCard } from "./providers/ProviderPluginCard";
import {
  accountConfiguredCount,
  accountModelTotal,
  matchesPluginQuery,
  partitionPlugins,
  type PluginDialogMode,
} from "./pluginSections";
import styles from "./PluginManagementPage.module.scss";
import toolbar from "../../shared/ui/Toolbar.module.scss";

const ORCHESTRATOR_PLUS_PLUGIN_ID = "dev.cursorbyok.plugins.orchestrator-plus";

export function PluginManagementPage() {
  const { pluginRuntime, plugins, offline, models, refreshSeq } = useAppStore();
  const { locale } = useI18n();
  const message = useMessage();
  const [progressOpen, setProgressOpen] = useState(false);
  const [starting, setStarting] = useState(false);
  const [selected, setSelected] = useState<{ pluginId: string; mode: PluginDialogMode } | null>(null);
  const [search, setSearch] = useState("");
  const [executorSettings, setExecutorSettings] = useState<AntigravityExecutorSettings | null>(null);
  const [executorStatus, setExecutorStatus] = useState<AntigravityExecutorStatus | null>(null);
  const [executorLoading, setExecutorLoading] = useState(false);
  const [executorLoadError, setExecutorLoadError] = useState<string | null>(null);
  const [executorOpen, setExecutorOpen] = useState(false);
  const cancelRequested = useRef(false);
  const selectedPlugin = selected ? plugins.find((plugin) => plugin.id === selected.pluginId) ?? null : null;
  const hasOrchestratorPlus = useMemo(
    () => plugins.some((plugin) => plugin.id === ORCHESTRATOR_PLUS_PLUGIN_ID),
    [plugins],
  );

  useEffect(() => {
    if (!hasOrchestratorPlus || offline) return;
    let active = true;
    void api.antigravityExecutorStatus().then((next) => {
      if (active) setExecutorStatus(next);
    }).catch((cause) => {
      if (!active) return;
      setExecutorStatus(null);
      console.warn("failed to read antigravity executor status", cause);
    });
    return () => {
      active = false;
    };
  }, [hasOrchestratorPlus, offline, refreshSeq]);

  const openOrchestratorPlus = useCallback(async () => {
    setExecutorOpen(true);
    setExecutorLoading(true);
    setExecutorLoadError(null);
    try {
      const [settings, status] = await Promise.all([
        api.antigravityExecutorSettings(),
        api.antigravityExecutorStatus(),
      ]);
      setExecutorSettings(settings);
      setExecutorStatus(status);
    } catch (cause) {
      setExecutorSettings(null);
      setExecutorLoadError(cause instanceof Error ? cause.message : String(cause));
      message.error(cause);
    } finally {
      setExecutorLoading(false);
    }
  }, [message]);

  const handleExecutorSaved = useCallback((next: AntigravityExecutorStatus) => {
    setExecutorStatus(next);
    setExecutorSettings({
      enabled: next.enabled,
      port: next.port,
      model_id: next.model_id,
    });
  }, []);

  useEffect(() => {
    if (!pluginRuntime) void appStore.refreshPluginRuntime();
  }, [pluginRuntime]);

  useEffect(() => {
    if (pluginRuntime?.state !== "initializing") return;
    if (!cancelRequested.current) setProgressOpen(true);
    // 递归 setTimeout：上一拍 settle 之后再排下一拍。固定 300ms interval 会在下载/校验
    // 慢于 300ms 时叠请求，失败时同一句错误被反复写进全局状态。
    let timer = 0;
    let cancelled = false;
    let inFlight = false;
    const tick = () => {
      if (cancelled || inFlight) return;
      inFlight = true;
      void appStore.refreshPluginRuntime().finally(() => {
        inFlight = false;
        if (!cancelled) timer = window.setTimeout(tick, 300);
      });
    };
    timer = window.setTimeout(tick, 300);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [pluginRuntime?.state]);

  const initialize = async () => {
    if (starting) return;
    cancelRequested.current = false;
    setStarting(true);
    setProgressOpen(true);
    const status = await appStore.initializePluginRuntime();
    setStarting(false);
    if (!status) {
      setProgressOpen(false);
    } else if (cancelRequested.current && status.state === "initializing") {
      void appStore.cancelPluginRuntimeInitialization();
    }
  };

  const closeProgress = () => {
    setProgressOpen(false);
    cancelRequested.current = true;
    if (pluginRuntime?.state === "initializing") {
      void appStore.cancelPluginRuntimeInitialization();
    }
  };

  const query = search.trim().toLowerCase();
  const sections = useMemo(() => partitionPlugins(plugins), [plugins]);
  const visibleAccounts = useMemo(
    () => sections.accounts.filter((plugin) => matchesPluginQuery(plugin, query, locale)),
    [sections.accounts, query, locale],
  );
  const visibleIntegrations = useMemo(
    () => sections.integrations.filter((plugin) => matchesPluginQuery(plugin, query, locale)),
    [sections.integrations, query, locale],
  );
  const ready = pluginRuntime?.state === "ready";

  const runtimeTone: StatusTone = !pluginRuntime
    ? "idle"
    : pluginRuntime.state === "ready"
      ? "ok"
      : pluginRuntime.state === "failed" || pluginRuntime.state === "unsupported"
        ? "bad"
        : pluginRuntime.state === "initializing"
          ? "info"
          : "warn";
  const runtimeLabel = !pluginRuntime
    ? t("检查中…")
    : pluginRuntime.state === "ready"
      ? t("已就绪")
      : pluginRuntime.state === "initializing"
        ? phaseText(pluginRuntime.phase)
        : pluginRuntime.state === "failed"
          ? t("初始化失败")
          : pluginRuntime.state === "unsupported"
            ? t("不受支持")
            : t("未初始化");
  const configuredAccounts = accountConfiguredCount(sections.accounts);
  const searching = Boolean(query);
  const nothingVisible = visibleAccounts.length === 0 && visibleIntegrations.length === 0;
  const matchedCount = visibleAccounts.length + visibleIntegrations.length;

  const renderIntegrationSection = (items: typeof sections.integrations) => items.length > 0 ? (
    <section className={styles.pluginSection} aria-labelledby="plugin-integrations-heading">
      <div className={styles.sectionHeader}>
        <div className={styles.sectionHeading}>
          <h2 id="plugin-integrations-heading">{t("功能扩展")}</h2>
          <span>{t("{count} 个扩展 · 由宿主提供本机能力", { count: items.length })}</span>
        </div>
      </div>
      <div className={styles.integrationGrid}>
        {items.map((plugin) => (
          <IntegrationCard
            key={plugin.id}
            plugin={plugin}
            hostState={plugin.id === ORCHESTRATOR_PLUS_PLUGIN_ID ? antigravityExecutorHostState(executorStatus) : null}
            onOpen={plugin.id === ORCHESTRATOR_PLUS_PLUGIN_ID ? () => void openOrchestratorPlus() : undefined}
          />
        ))}
      </div>
    </section>
  ) : null;
  const integrationSection = renderIntegrationSection(visibleIntegrations);

  const content = ready
    ? plugins.length === 0
      ? <div className={styles.page}>
        <EmptyState
          icon={puzzleIcon}
          title={t("还没有插件")}
          description={t("插件运行时已经就绪。已安装的插件及其账号、模型和扩展会显示在这里。")}
        />
      </div>
      : <div className={styles.page}>
        <Card className={styles.pluginToolbar}>
          <div className={styles.pluginFacts}>
            <div className={toolbar.facts}>
              <Fact label={t("插件")} value={String(plugins.length)} />
              <Fact
                label={t("账号接入")}
                value={String(sections.accounts.length)}
                tone={configuredAccounts > 0 ? "ok" : "none"}
              />
              <Fact label={t("账号模型")} value={String(accountModelTotal(sections.accounts))} />
              {sections.integrations.length > 0 && (
                <Fact label={t("功能扩展")} value={String(sections.integrations.length)} />
              )}
            </div>
          </div>
          <div className={styles.pluginFilters}>
            <SearchInput
              className={styles.pluginSearch}
              value={search}
              onValueChange={setSearch}
              ariaLabel={t("搜索插件或扩展")}
              placeholder={sections.integrations.length > 0 ? t("搜插件名称、账号或扩展…") : t("搜插件名称或账号…")}
            />
            <span className={toolbar.spacer} />
            {searching && <span className={toolbar.count}>{t("匹配 {shown} / {total} 个插件", { shown: matchedCount, total: plugins.length })}</span>}
          </div>
        </Card>
        {nothingVisible
          ? <EmptyState
            icon={puzzleIcon}
            title={searching ? t("没有匹配的插件") : t("还没有插件")}
            description={searching ? t("换个关键词，或清空搜索框。") : undefined}
            actions={searching ? <Button size="small" onClick={() => setSearch("")}>{t("清除筛选")}</Button> : undefined}
          />
          : <>
            {visibleAccounts.length > 0 && <section className={styles.pluginSection} aria-labelledby="plugin-accounts-heading">
              <div className={styles.sectionHeader}>
                <div className={styles.sectionHeading}>
                  <h2 id="plugin-accounts-heading">{t("账号接入")}</h2>
                  <span>{t("{count} 个插件 · {configured} 个已配置", {
                    count: visibleAccounts.length,
                    configured: accountConfiguredCount(visibleAccounts),
                  })}</span>
                </div>
              </div>
              <p className={styles.riskNote}>{t("订阅账号接入可能违反服务条款，风险由使用者承担。")}</p>
              <div className={styles.pluginGrid}>
                {visibleAccounts.map((plugin) => <ProviderPluginCard
                  key={plugin.id}
                  plugin={plugin}
                  onOpen={(pluginId, mode) => setSelected({ pluginId, mode })}
                />)}
              </div>
            </section>}
            {integrationSection}
          </>}
      </div>
    : offline
      ? <ServiceOfflineState />
      : sections.integrations.length > 0
        ? <div className={styles.page}>
          {renderIntegrationSection(sections.integrations)}
          <section className={styles.pluginSection} aria-labelledby="plugin-accounts-gate-heading">
            <div className={styles.sectionHeader}>
              <div className={styles.sectionHeading}>
                <h2 id="plugin-accounts-gate-heading">{t("账号接入")}</h2>
                <span>{t("需初始化插件运行时后使用")}</span>
              </div>
            </div>
            <RuntimeGate status={pluginRuntime} starting={starting} onInitialize={() => void initialize()} />
          </section>
        </div>
        : <RuntimeGate status={pluginRuntime} starting={starting} onInitialize={() => void initialize()} />;
  const estimatedHeight = plugins.length > 0
    ? Math.max(360, Math.ceil(plugins.length / 3) * 220 + 180)
    : 220;

  return <>
    <PageContent
      title={<PageTitle
        title={t("插件与扩展")}
        status={<StatusPill tone={runtimeTone}>{runtimeLabel}</StatusPill>}
        meta={sections.integrations.length > 0
          ? t("插件运行时 {version} · 账号接入第三方账号，功能扩展由宿主提供本机能力", {
              version: pluginRuntime?.version || "—",
            })
          : t("插件运行时 {version} · 接入第三方订阅账号与模型", {
              version: pluginRuntime?.version || "—",
            })}
      />}
      sections={[{
        key: "installed-plugins",
        estimatedHeight,
        content,
      }]}
    />
    <RuntimeProgressModal
      open={progressOpen}
      status={pluginRuntime}
      starting={starting}
      onClose={closeProgress}
    />
    <Modal
      fullHeight
      open={selectedPlugin !== null}
      title={selected?.mode === "settings"
        ? t("{name} 账号管理", { name: selectedPlugin?.name ?? "" })
        : t("添加 {name} 账号", { name: selectedPlugin?.name ?? "" })}
      onClose={() => setSelected(null)}
      closeLabel={t("完成")}
    >
      {selected?.mode === "add" && selectedPlugin && <PluginAddPanel plugin={selectedPlugin} onConfigured={() => setSelected(null)} />}
      {selected?.mode === "settings" && selectedPlugin && <PluginSettingsPanel plugin={selectedPlugin} />}
    </Modal>
    <OrchestratorPlusModal
      open={executorOpen}
      settings={executorSettings}
      status={executorStatus}
      models={models}
      plugins={plugins}
      loading={executorLoading}
      loadError={executorLoadError}
      onRetry={() => void openOrchestratorPlus()}
      onClose={() => setExecutorOpen(false)}
      onSaved={handleExecutorSaved}
    />
  </>;
}

function Fact({ label, value, tone = "none" }: { label: string; value: string; tone?: "none" | "ok" | "warn" | "bad" }) {
  return <div className={toolbar.fact}>
    <span className={toolbar.factLabel}>{label}</span>
    <span className={toolbar.factValue} data-tone={tone}>{value}</span>
  </div>;
}

/**
 * 插件运行时的引导。
 *
 * 这一步要下载几十兆的东西，所以它必须交代清楚「会发生什么」和「现在到哪一步了」：
 * 三个步骤对应三种状态，下载进度直接画在同一个位置，用户不需要在两个弹窗之间来回看。
 */
function RuntimeGate({ status, starting, onInitialize }: { status: PluginRuntimeStatus | null; starting: boolean; onInitialize: () => void }) {
  const checking = status === null;
  const initializing = starting || status?.state === "initializing";
  const failed = status?.state === "failed";
  const unsupported = status?.state === "unsupported";
  const downloaded = status?.downloaded_bytes ?? 0;
  const total = status?.total_bytes ?? null;
  const percent = total && total > 0 ? Math.min(100, Math.round((downloaded / total) * 100)) : null;

  return <EmptyState
    icon={unsupported || failed ? alertCircleIcon : puzzleIcon}
    tone={unsupported || failed ? "bad" : "info"}
    title={checking
      ? t("正在检查插件运行时")
      : failed
        ? t("插件运行时初始化失败")
        : unsupported
          ? t("当前系统不支持插件运行时")
          : initializing
            ? phaseText(status?.phase ?? null)
            : t("需要先初始化插件运行时")}
    description={failed
      ? status.error ?? t("请重试初始化；下载失败通常是网络问题。")
      : unsupported
        ? status.error ?? t("当前操作系统或 CPU 架构暂不受支持")
        : t("初始化会下载并安装插件运行时；完成之后，才能添加插件账号并把它们的模型接入共享模型库。")}
    steps={!failed && !unsupported && !initializing ? [
      { title: t("下载运行时"), detail: t("来自插件的发布源，只下一次。") },
      { title: t("安装并校验"), detail: t("应用会校验下载文件的完整性。") },
      { title: t("插件出现在下方"), detail: t("之后即可添加账号、同步模型。") },
    ] : undefined}
    actions={!unsupported && <>
      {initializing && <span className={styles.progress}>
        <span className={styles.progressBar} role="progressbar" aria-label={t("下载进度")} aria-valuemin={0} aria-valuemax={100} aria-valuenow={percent ?? undefined}>
          <span className={styles.progressFill} style={{ width: `${percent ?? 100}%` }} />
        </span>
        <small>{total ? t("已下载 {downloaded} / {total}", { downloaded: formatBytes(downloaded), total: formatBytes(total) }) : t("已下载 {downloaded}", { downloaded: formatBytes(downloaded) })}</small>
      </span>}
      <button type="button" className={styles.primaryAction} disabled={checking || initializing} onClick={onInitialize}>
        {checking ? t("检查中…") : initializing ? t("初始化中…") : failed ? t("重新初始化插件") : t("初始化插件")}
      </button>
    </>}
  />;
}

function RuntimeProgressModal({ open, status, starting, onClose }: { open: boolean; status: PluginRuntimeStatus | null; starting: boolean; onClose: () => void }) {
  const initializing = starting || status?.state === "initializing";
  const downloaded = status?.downloaded_bytes ?? 0;
  const total = status?.total_bytes ?? null;
  const percent = total && total > 0 ? Math.min(100, Math.round((downloaded / total) * 100)) : null;
  const stage = status?.state === "ready"
    ? t("插件运行时初始化完成")
    : status?.state === "failed"
      ? t("插件运行时初始化失败")
      : phaseText(status?.phase ?? null);

  return <Modal
    open={open}
    title={t("初始化插件运行时")}
    closeLabel={status?.state === "ready" ? t("完成") : initializing ? t("取消") : t("关闭")}
    onClose={onClose}
  >
    <div className={styles.progressContent} aria-live="polite">
      <strong>{stage}</strong>
      {status?.phase === "downloading" && <>
        <div className={styles.progressBar} role="progressbar" aria-label={t("下载进度")} aria-valuemin={0} aria-valuemax={100} aria-valuenow={percent ?? undefined}>
          <div className={styles.progressFill} style={{ width: `${percent ?? 100}%` }} />
        </div>
        <span>
          {total ? t("已下载 {downloaded} / {total}", { downloaded: formatBytes(downloaded), total: formatBytes(total) }) : t("已下载 {downloaded}", { downloaded: formatBytes(downloaded) })}
        </span>
      </>}
      {status?.state === "failed" && <span className={styles.error}>{t("请重试初始化")}</span>}
      {status?.state === "ready" && <span>{t("插件运行时 {version} 已安装，可以开始使用插件。", { version: status.version })}</span>}
    </div>
  </Modal>;
}

function phaseText(phase: PluginRuntimePhase | null) {
  switch (phase) {
    case "checking": return t("正在检查插件运行时");
    case "downloading": return t("正在下载插件运行时");
    case "verifying": return t("正在验证插件运行时下载文件");
    case "installing": return t("正在安装插件运行时");
    case "validating": return t("正在验证插件运行时");
    default: return t("正在准备插件运行时");
  }
}

function formatBytes(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value < 10 ? value.toFixed(1) : value.toFixed(0)} ${units[unit]}`;
}
