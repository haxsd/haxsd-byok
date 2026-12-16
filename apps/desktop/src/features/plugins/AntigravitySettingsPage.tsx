import { useCallback, useEffect } from "react";
import { useNavigate } from "react-router-dom";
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
import { antigravityErrorText } from "./antigravityErrorText";
import styles from "./AntigravitySettingsPage.module.scss";

/**
 * Antigravity 一等接入页：与 Grok Build、Devin、Codex、Claude 同级。
 *
 * 页面只负责状态结论与三阶段链路，模型分配与网关控制仍复用 AntigravityPanel，
 * 避免同一套状态机在两个入口各写一份。
 */
export function AntigravitySettingsPage() {
  const navigate = useNavigate();
  const status = useAppStoreSelector((state) => state.antigravityStatus);
  const libraryModelCount = useAppStoreSelector((state) => state.models.length);

  useEffect(() => {
    if (appStore.getSnapshot().antigravityStatus === null) void appStore.refreshAntigravityStatus();
  }, []);

  const syncStatus = useCallback((next: AntigravityStatus) => {
    appStore.setAntigravityStatus(next);
  }, []);

  const errorText = status?.error ? antigravityErrorText(new Error(status.error)).message : null;
  const listening = status?.listening === true;
  const hubConnected = status?.hubConnected === true;
  const heroTone = errorText ? "bad" : hubConnected ? "ok" : listening ? "warn" : "idle";
  const statusLabel = !status
    ? t("读取中…")
    : errorText
      ? t("需要处理")
      : hubConnected
        ? t("已连通")
        : listening
          ? t("待接入 Hub")
          : status.enabled
            ? t("待启动")
            : t("未接入");
  const title = !status
    ? t("读取中…")
    : errorText
      ? t("需要处理")
      : hubConnected
        ? t("已连通")
        : listening
          ? t("网关运行中，等待 Hub 接入")
          : status.enabled
            ? t("已启用，等待启动")
            : t("未接入");
  const description = !status
    ? t("正在读取 Antigravity 接入状态…")
    : errorText
      ? t("网关启动或连接失败，请查看下方详情。")
      : hubConnected
        ? t("本机网关正在为 Antigravity Hub 提供模型库里的模型。")
        : listening
          ? t("本机网关已监听端口 {port}；重启 Antigravity Hub 后就会连入。", { port: status.port })
          : status.enabled
            ? t("配置已保存，但网关尚未监听；请在下方重新应用。")
            : t("启用后，模型库里的模型会出现在 Antigravity 的模型选择器中。");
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
      detail: !status
        ? t("读取中…")
        : status.listening
          ? t("监听 {port}", { port: status.port })
          : status.enabled
            ? t("未监听")
            : t("未启用"),
      state: status?.listening && !status.error ? "up" : status?.error ? "down" : "unknown",
    },
    {
      key: "hub",
      label: "Antigravity Hub",
      detail: hubConnected
        ? t("已连通")
        : status?.hubRunning
          ? t("运行中，未接入")
          : listening
            ? t("待重启 Hub")
            : t("未启动"),
      state: hubConnected ? "up" : status?.hubRunning || listening ? "down" : "unknown",
    },
  ];

  const content = <div className={styles.page}>
    <Card as="section">
      <StatusHero
        connected={heroTone === "ok"}
        tone={heroTone}
        title={title}
        description={description}
        stages={stages}
        steps={[]}
      />
    </Card>
    <TitledCard title={t("模型分配与网关控制")}>
      <AntigravityPanel
        embedded
        onStatusChange={syncStatus}
        onOpenModels={() => void navigate("/models")}
      />
    </TitledCard>
    <HarnessCapabilities client="antigravity" collapsible />
  </div>;

  return <PageContent
    title={<PageTitle
      title="Antigravity"
      status={<StatusPill tone={heroTone}>{statusLabel}</StatusPill>}
      meta={t("通过 Orchestrator++ 网关把模型库里的模型接入 Antigravity Hub")}
    />}
    sections={[{ key: "antigravity", estimatedHeight: 900, content }]}
  />;
}
