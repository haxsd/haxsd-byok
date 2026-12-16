import { useCallback, useEffect } from "react";
import { useKeepAliveContext } from "keepalive-for-react";
import { useLocation, useNavigate } from "react-router-dom";
import type { AntigravityStatus } from "../../shared/api";
import { appStore, useAppStoreSelector } from "../../shared/store/appStore";
import { Card } from "../../shared/ui/Card";
import type { PathStage } from "../../shared/ui/ConnectionPath";
import { PageTitle } from "../../shared/ui/PageTitle";
import { StatusHero } from "../../shared/ui/StatusHero";
import { StatusPill } from "../../shared/ui/StatusPill";
import { TitledCard } from "../../shared/ui/TitledCard";
import { PageContent } from "../../shell/layout/PageContent";
import { HarnessCapabilities } from "../harness/HarnessCapabilities";
import { AntigravityPanel } from "./AntigravityPanel";
import { antigravityConnectionView } from "./antigravityConnectionView";
import styles from "./AntigravitySettingsPage.module.scss";

/**
 * Antigravity 一等接入页：与 Grok Build、Devin、Codex、Claude 同级。
 *
 * 页面只负责状态结论与三阶段链路，模型分配与网关控制仍复用 AntigravityPanel，
 * 避免同一套状态机在两个入口各写一份。
 */
export function AntigravitySettingsPage() {
  const navigate = useNavigate();
  const location = useLocation();
  const { active } = useKeepAliveContext();
  const pageActive = active && location.pathname === "/harness/antigravity";
  const refreshSeq = useAppStoreSelector((state) => state.refreshSeq);
  const status = useAppStoreSelector((state) => state.antigravityStatus);
  const loadError = useAppStoreSelector((state) => state.antigravityError);
  const libraryModelCount = useAppStoreSelector((state) => state.models.length);

  useEffect(() => {
    if (!pageActive) return;
    void appStore.refreshAntigravityStatus();
  }, [pageActive, refreshSeq]);

  const syncStatus = useCallback((next: AntigravityStatus) => {
    appStore.setAntigravityStatus(next);
  }, []);
  const refreshStatus = useCallback(() => {
    void appStore.refreshAntigravityStatus();
  }, []);

  const view = antigravityConnectionView(status, loadError);
  const assigned = status?.models.filter((model) => model.enabled && (model.orchestrator || model.executor) && model.hasContextWindow).length ?? 0;
  const stages: PathStage[] = [
    {
      key: "models",
      label: t("本机模型库"),
      detail: libraryModelCount > 0
        ? assigned > 0
          ? t("{count} 个模型 · 已选 {assigned}", { count: libraryModelCount, assigned })
          : t("{count} 个模型", { count: libraryModelCount })
        : t("还没有模型"),
      state: libraryModelCount > 0 ? "up" : "unknown",
    },
    {
      key: "gateway",
      label: "Orchestrator++",
      detail: view.gatewayStageDetail,
      state: view.gatewayStageState,
    },
    {
      key: "hub",
      label: "Antigravity Hub",
      detail: view.hubStageDetail,
      state: view.hubStageState,
    },
  ];

  const content = <div className={styles.page}>
    <Card as="section">
      <StatusHero
        connected={view.active}
        tone={view.tone}
        title={view.title}
        description={view.description}
        stages={stages}
        steps={[]}
      />
    </Card>
    <TitledCard
      title={t("模型分配与网关控制")}
      badge={<StatusPill tone="idle">{t("已选 {count} 个模型", { count: assigned })}</StatusPill>}
    >
      <AntigravityPanel
        embedded
        externalStatus={status}
        externalLoadError={loadError}
        onExternalRefresh={refreshStatus}
        onStatusChange={syncStatus}
        onOpenModels={() => void navigate("/models")}
      />
    </TitledCard>
    <HarnessCapabilities client="antigravity" collapsible />
  </div>;

  return <PageContent
    title={<PageTitle
      title="Antigravity"
      status={<StatusPill tone={view.tone}>{view.label}</StatusPill>}
      meta={t("通过 Orchestrator++ 网关把模型库里的模型接入 Antigravity Hub")}
    />}
    sections={[{ key: "antigravity", estimatedHeight: 900, content }]}
  />;
}
