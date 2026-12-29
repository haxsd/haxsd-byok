import { useEffect, useMemo, useRef, useState } from "react";
import type { IconifyIcon } from "@iconify/react/offline";
import KeepAliveRouteOutlet from "keepalive-for-react-router";
import { NavLink, useLocation, useNavigate } from "react-router-dom";
import { PageLayout } from "./layout/PageLayout";
import controls from "../shared/ui/Controls.module.scss";
import { Icon } from "../shared/ui/Icon";
import { StatusPill } from "../shared/ui/StatusPill";
import { TooltipTrigger } from "../shared/ui/TooltipTrigger";
import { navCallsIcon, navHarnessIcon, navModelsIcon, navOverviewIcon, navPluginsIcon, navSettingsIcon, navTutorialIcon } from "../shared/ui/navIcons";
import { refreshIcon, searchIcon } from "../shared/ui/icons";
import { appStore, useAppStoreSelector } from "../shared/store/appStore";
import { desktopPlatform } from "../shared/native/platform";
import { configuredPluginModels } from "../shared/api";
import { saveUiPreferences, useUiPreferences } from "../shared/store/uiPreferences";
import { MessageProvider } from "../shared/ui/MessageProvider";
import { useMessage } from "../shared/ui/message";
import { useAvailableUpdate } from "../features/settings/startupUpdateCheck";
import styles from "./AppLayout.module.scss";
import { CommandPalette } from "./CommandPalette";
import { localServiceStatus } from "./connectionStatus";
import { harnessClientAt, harnessClients, harnessEntryStatus, visibleHarnessClients } from "../features/harness/harnessClients";
import { HarnessTabs } from "../features/harness/HarnessTabs";
import { OfflineBanner } from "./OfflineBanner";
import { DevinTakeoverBanner } from "./DevinTakeoverBanner";
import { PageActionsTarget } from "./PageActions";
import { PageCacheErrorBoundary, PageErrorBoundary } from "./PageErrorBoundary";

type MenuItem =
  | { kind: "page"; id: string; path: string; label: string; icon: IconifyIcon | string; status?: { tone: string; label: string } }
  | { kind: "group"; label: string };

const keptAlivePages = ["/", "/calls", "/models", "/settings", "/harness/cursor", "/harness/devin", "/harness/codex", "/harness/claude", "/plugins", "/tutorial"];
/** 教程从「外部文档」变成产品内页面后，这个标记表示「打开过」。存在服务端，见 uiPreferences.ts。 */

export function AppLayout() {
  const busy = useAppStoreSelector((state) => state.busy);
  const cursorHarness = useAppStoreSelector((state) => state.cursorHarness);
  const devinStatus = useAppStoreSelector((state) => state.devinStatus);
  const devinHostStatus = useAppStoreSelector((state) => state.devinHostStatus);
  const codexStatus = useAppStoreSelector((state) => state.codexStatus);
  const claudeStatus = useAppStoreSelector((state) => state.claudeStatus);
  const claudeTakeover = useAppStoreSelector((state) => state.claudeTakeover);
  const models = useAppStoreSelector((state) => state.models);
  const plugins = useAppStoreSelector((state) => state.plugins);
  const offline = useAppStoreSelector((state) => state.offline);
  const error = useAppStoreSelector((state) => state.error);
  const availableUpdate = useAvailableUpdate();
  const location = useLocation();
  const navigate = useNavigate();
  const [leftActionTarget, setLeftActionTarget] = useState<HTMLDivElement | null>(null);
  const [rightActionTarget, setRightActionTarget] = useState<HTMLDivElement | null>(null);
  const pageActionsValue = useMemo(
    () => ({ left: leftActionTarget, right: rightActionTarget }),
    [leftActionTarget, rightActionTarget],
  );
  const [actionRegion, setActionRegion] = useState<HTMLDivElement | null>(null);
  // 「打开过教程」与可见接入客户端都存在服务端（见 uiPreferences.ts）。
  const uiPreferences = useUiPreferences();
  const tutorialRead = uiPreferences.tutorialRead === true;
  const visibleClients = visibleHarnessClients(uiPreferences.visibleHarnessClients);

  // 标题带里标题与动作区是同一行的两列，而动作区的宽度随页面动作变化（0~3 个按钮，
  // 每个页面还不一样）。把它的实测宽度写成 CSS 变量后，标题行才能据此让位；否则窄窗口
  // 下页面说明会被右对齐的按钮横向盖住（真实发生过：700px 的 Codex 页重叠约 69px）。
  // 动作区自身没有 padding，所以 border-box 宽度就是要让出的宽度，列间距由
  // --app-title-band-gap 单独给出。
  useEffect(() => {
    if (!actionRegion) return;
    const root = document.documentElement;
    const sync = () => {
      const width = Math.ceil(actionRegion.getBoundingClientRect().width);
      root.style.setProperty("--app-title-actions", `${width}px`);
    };
    sync();
    const observer = new ResizeObserver(sync);
    observer.observe(actionRegion);
    return () => {
      observer.disconnect();
      root.style.removeProperty("--app-title-actions");
    };
  }, [actionRegion]);

  // 全局错误（刷新失败、保存失败…）走顶部提示条。提示条由本布局渲染——它要读
  // --app-content-top 才能落在顶部三条带之下——所以这条接线也放在这里。
  const previousError = useRef<string | null>(null);
  const showMessage = useMessage();
  useEffect(() => {
    if (error && error !== previousError.current) showMessage(error, { tone: "error" });
    previousError.current = error;
  }, [error, showMessage]);

  // 窗口不在前台时给 <html> 打上 data-idle：全局样式据此暂停动画（见 styles/globals.scss）。
  // 用失焦 + 可见性两个信号：只按可见性判断的话，被其他窗口盖住但仍"可见"的窗口会照旧空转。
  useEffect(() => {
    const sync = () => {
      document.documentElement.toggleAttribute("data-idle", document.hidden || !document.hasFocus());
    };
    sync();
    window.addEventListener("focus", sync);
    window.addEventListener("blur", sync);
    document.addEventListener("visibilitychange", sync);
    return () => {
      window.removeEventListener("focus", sync);
      window.removeEventListener("blur", sync);
      document.removeEventListener("visibilitychange", sync);
      document.documentElement.removeAttribute("data-idle");
    };
  }, []);

  // 客户端状态挂在各自的接入页上（见 HarnessTabs）：Cursor 的接管模式和 Devin、
  // Codex 的网关状态互不代表对方，也都不是「整个应用」的状态。顶栏那一个入口只
  // 汇总成「几个客户端在用本机网关」；只有全接或硬冲突才着色，部分接入保持中性。
  const harnessState = { cursorHarness, devinStatus, devinHostStatus, codexStatus, claudeStatus, claudeTakeover };
  const harnessEntry = harnessEntryStatus(harnessState, visibleClients);
  // 接入页多一条切换带，窗口顶部的两条带依次往下排（见 .harnessModule / .harnessBar）。
  const currentClient = harnessClientAt(location.pathname);
  const fallbackHarnessPath = (visibleClients[0] ?? harnessClients[0]).path;
  const lastHarnessPathRef = useRef(fallbackHarnessPath);
  if (currentClient && visibleClients.some((client) => client.id === currentClient.id)) {
    lastHarnessPathRef.current = currentClient.path;
  } else if (!visibleClients.some((client) => client.path === lastHarnessPathRef.current)) {
    lastHarnessPathRef.current = fallbackHarnessPath;
  }
  // 当前停在隐藏客户端页（例如直达链接进入）时，顶栏入口仍指向当前页，切换带也临时
  // 带上该客户端，避免入口与切换带各自跳到不同客户端的割裂状态。
  const harnessNavPath = currentClient ? currentClient.path : lastHarnessPathRef.current;
  const tabClients = currentClient && !visibleClients.some((client) => client.id === currentClient.id)
    ? harnessClients.filter((client) => client.id === currentClient.id || visibleClients.some((visible) => visible.id === client.id))
    : visibleClients;
  // 全局那一颗只说一件事：本地管理服务能不能连上。
  const service = localServiceStatus(offline);

  // Groups stay in the list as separators: a horizontal bar has no room for the
  // section headings a vertical list used to carry.
  const menuItems: MenuItem[] = [
    { kind: "page", id: "overview", path: "/", label: t("概览"), icon: navOverviewIcon },
    { kind: "page", id: "calls", path: "/calls", label: t("调用"), icon: navCallsIcon },
    { kind: "group", label: t("接入模块") },
    // 客户端收成一个入口：接入页里切换，顶栏不随客户端数量变长。
    { kind: "page", id: "harness", path: harnessNavPath, label: t("接入"), icon: navHarnessIcon, status: harnessEntry },
    { kind: "group", label: t("共享") },
    { kind: "page", id: "models", path: "/models", label: t("模型库"), icon: navModelsIcon },
    { kind: "group", label: t("设置") },
    { kind: "page", id: "plugins", path: "/plugins", label: t("插件与扩展"), icon: navPluginsIcon },
    { kind: "page", id: "settings", path: "/settings", label: t("系统设置"), icon: navSettingsIcon },
    { kind: "page", id: "tutorial", path: "/tutorial", label: t("使用教程"), icon: navTutorialIcon },
  ];

  // 教程就在应用里，所以「未读」的判定是「还没打开过这一页」。
  useEffect(() => {
    if (location.pathname !== "/tutorial" || tutorialRead) return;
    void saveUiPreferences({ tutorialRead: true });
  }, [location.pathname, tutorialRead]);

  const renderIcon = (icon: IconifyIcon | string) => typeof icon === "string"
    ? <Icon src={icon} size="1.15em" />
    : <Icon icon={icon} size="1.15em" />;

  return <PageLayout className={[styles.root, currentClient && styles.harnessModule].filter(Boolean).join(" ")}>
    <CommandPalette />
    <OfflineBanner />
    <DevinTakeoverBanner />
    {/* 顶部提示条与离线提示一样挂在布局里：它的位置要读外壳的 --app-content-top
        （见 MessageProvider.module.scss），所以不落在 body 上。 */}
    <MessageProvider />
    <div className={styles.topBar}>
      <nav className={styles.navigation} aria-label={t("主菜单")}>
        {menuItems.map((item) => item.kind === "group"
          ? <span key={`group-${item.label}`} className={styles.navDivider} aria-hidden="true" />
          : <NavLink key={item.id} to={item.path} end={item.path === "/"} className={styles.navItem}>
            {renderIcon(item.icon)}
            <span>{item.label}</span>
            {item.path === "/tutorial" && !tutorialRead && <span className={styles.navDot} aria-hidden="true" />}
            {item.status && <span className={styles.navStatus} data-tone={item.status.tone}>{item.status.label}</span>}
          </NavLink>)}
      </nav>
      {/* 常驻状态只回答「本地管理服务连上了没有」。以前这里显示的是 Devin 网关，
          网关没启用就写「已关闭」——看起来像整个应用被关掉了，而实际上 Cursor
          模块可能正常。接入模块自己的状态放在切换带上（见 harnessBar），不在顶栏。
          调用次数不属于这里：它是一个要按范围读的统计结果（首页的「LLM 调用」卡片
          与「调用」页），常驻状态条里的那个累计值既与页面范围口径不一致，也读不出趋势。 */}
      <div className={styles.systemStatus} aria-label={t("运行状态")}>
        <TooltipTrigger label={offline ? t("本地管理服务未连接，点击重试") : t("本地管理服务已连接，点击查看诊断")} placement="bottom">
          <button
            type="button"
            className={styles.statusAction}
            aria-label={offline ? t("本地管理服务未连接，点击重试") : t("本地管理服务已连接，点击查看诊断")}
            onClick={() => {
              if (offline) void appStore.refresh();
              else void navigate("/settings?section=advanced");
            }}
          >
            <StatusPill tone={service.tone}>{service.label}</StatusPill>
          </button>
        </TooltipTrigger>
        <span className={`${styles.statusDivider} ${styles.statusFactDivider}`} aria-hidden="true" />
        <TooltipTrigger label={t("模型库里可用的模型，点击进入模型库")} placement="bottom">
          <button
            type="button"
            className={`${styles.statusAction} ${styles.statusFact}`}
            aria-label={t("模型库里可用的模型：{count} 个，点击进入模型库", { count: models.length + configuredPluginModels(plugins).length })}
            onClick={() => void navigate("/models")}
          >
            <strong>{models.length + configuredPluginModels(plugins).length}</strong>{t("个模型")}
          </button>
        </TooltipTrigger>
        {/* 启动时静默检查发现的更新：只留一个小标记，点进设置页的更新卡片。
            不是弹窗、也没有自动下载——是否安装由用户在更新卡片上决定。 */}
        {availableUpdate && <>
          <span className={styles.statusDivider} aria-hidden="true" />
          <TooltipTrigger label={t("有新版本 {version} 可以安装", { version: availableUpdate.version })} placement="bottom">
            <button
              type="button"
              className={styles.updateMarker}
              aria-label={t("有新版本 {version} 可以安装", { version: availableUpdate.version })}
              onClick={() => void navigate("/settings?section=about")}
            ><span className={styles.updateMarkerText}>{t("有新版本")}</span></button>
          </TooltipTrigger>
        </>}
        <span className={styles.statusDivider} aria-hidden="true" />
        {/* A keyboard shortcut nobody can see is a shortcut nobody uses. */}
        <TooltipTrigger label={t("搜索或执行命令")} placement="bottom">
          <button
            type="button"
            className={styles.commandButton}
            aria-label={t("搜索或执行命令")}
            onClick={() => window.dispatchEvent(new Event("byok:open-command-palette"))}
          >
            <Icon icon={searchIcon} size="1em" />
            <kbd>{desktopPlatform() === "macos" ? "⌘ K" : "Ctrl K"}</kbd>
          </button>
        </TooltipTrigger>
      </div>
    </div>
    {/* 接入页的客户端切换占导航条下面那条自己的带（.harnessBar）；标题带与页面内容
        由 --app-harness-band 一起下移，所以切换行不会压在页面标题与说明上。 */}
    {currentClient && <div className={styles.harnessBar}><HarnessTabs state={harnessState} clients={tabClients} /></div>}
    <div ref={setActionRegion} className={styles.actionRegion}>
      <div ref={setLeftActionTarget} className={styles.pageActions} />
      {location.pathname !== "/" && <TooltipTrigger label={t("刷新")}><button type="button" className={controls.iconButton} aria-label={t("刷新")} disabled={busy} onClick={() => void appStore.refresh()}>
        <Icon className={busy ? controls.spin : ""} icon={refreshIcon} size="1.1em" />
      </button></TooltipTrigger>}
      <div ref={setRightActionTarget} className={styles.pageActions} />
    </div>
    <main className={styles.content}>
      <PageActionsTarget.Provider value={pageActionsValue}>
        {/* 外层边界只是兜底（缓存容器自身出错的情形）：页面报错由每个缓存节点内部的
            PageCacheErrorBoundary 接住，不会连累其它页面的缓存状态。 */}
        <PageErrorBoundary resetKey={location.pathname}>
          <KeepAliveRouteOutlet
            activeCacheKey={location.pathname}
            include={keptAlivePages}
            max={keptAlivePages.length}
            enableActivity
            errorElement={PageCacheErrorBoundary}
            containerClassName={styles.keepAliveContainer}
            cacheNodeClassName={styles.keepAlivePage}
          />
        </PageErrorBoundary>
      </PageActionsTarget.Provider>
    </main>
  </PageLayout>;
}
