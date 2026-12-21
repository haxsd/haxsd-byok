// 集成插件的状态 pill 与摘要：从宿主事实派生，而不是把“插件声明了集成”当成“已配置”。
//
// 集成插件没有 provider/账号，插件安装成功不代表接入已启用。宿主事实包括网关开关、
// 是否监听与模型数量；Hub 是当前目标客户端，CLI/IDE 不属于当前接入范围。

import type { AntigravityExecutorStatus } from "../../shared/api";
import type { StatusTone } from "../../shared/ui/StatusPill";

/** 宿主读到的集成运行事实；null 表示还没读到（例如首屏请求失败）。 */
export interface IntegrationHostState {
  enabled: boolean;
  listening: boolean;
  /** Hub 接入已启用；当前由“网关已监听”派生。 */
  hubApplied: boolean;
  /** 以下为卡片摘要字段；局部数据可以省略。 */
  port?: number;
  models?: number;
  /** 宿主最近一次启动/接管错误；不直接展示原文。 */
  error?: string | null;
  /** 当前选中的执行模型显示名（Orchestrator++）。 */
  executorModelLabel?: string | null;
  /** 本机是否检测到 Antigravity Hub。 */
  hubInstalled?: boolean;
  /** Antigravity Hub 当前是否在运行。 */
  hubRunning?: boolean;
  /** 关闭插件后 ~/.gemini/config/config.json 是否仍有自定义执行模型残留。 */
  hasResidualConfig?: boolean;
  /** 已转发的执行请求计数。 */
  executorRequests?: number;
}

export interface IntegrationPillState {
  tone: StatusTone;
  label: string;
}

export interface IntegrationStatusSummary {
  gateway: string;
  clients: string;
}

export function antigravityExecutorHostState(status: AntigravityExecutorStatus | null): IntegrationHostState | null {
  if (!status) return null;
  const modelLabel = status.model_display_name || status.model_id || null;
  return {
    enabled: status.enabled,
    listening: status.listening,
    hubApplied: status.listening,
    port: status.port,
    models: status.listening && status.model_id ? 1 : 0,
    error: status.last_error,
    executorModelLabel: modelLabel,
    hubInstalled: status.hub_installed,
    hubRunning: status.hub_running,
    hasResidualConfig: status.has_residual_config,
    executorRequests: status.executor_requests,
  };
}

export function integrationPill(state: IntegrationHostState | null): IntegrationPillState {
  if (!state) return { tone: "info", label: t("状态待确认") };
  const gatewayReady = state.enabled && state.listening;
  if (state.error && !gatewayReady) return { tone: "bad", label: t("需要处理") };
  if (gatewayReady) {
    if (state.hubRunning === true) return { tone: "ok", label: t("运行中") };
    if (state.hubRunning === false) return { tone: "warn", label: t("待启动 Hub") };
    return state.hubApplied
      ? { tone: "ok", label: t("运行中") }
      : { tone: "warn", label: t("运行中·未接入") };
  }
  if (!state.enabled && state.hasResidualConfig) return { tone: "warn", label: t("存在残留配置") };
  // 已启用接入但网关没在跑：端口被占用/启动失败后会停在这里，撤销仍然可用。
  if (state.hubApplied) return { tone: "warn", label: t("已接入·网关未运行") };
  if (state.enabled) return { tone: "warn", label: t("已启用·未监听") };
  return { tone: "idle", label: t("未启用") };
}

/**
 * 卡片上的两行事实摘要。网关和客户端分开描述，避免“已启用”被误读成整条链路可用；
 * 模板只引用翻译好的短句，不把宿主内部错误原文透到卡片上。
 */
export function integrationStatusSummary(state: IntegrationHostState | null): IntegrationStatusSummary | null {
  if (!state) return null;
  const gateway = state.error && !state.listening
    ? t("网关状态需要处理")
    : state.listening
      ? state.port
        ? t("网关 127.0.0.1:{port} 运行中", { port: state.port })
        : t("网关运行中")
      : state.enabled
        ? t("网关已启用，但未监听")
        : t("网关未启用");
  const clients = state.hubRunning === true
    ? t("Hub 运行中")
    : state.hubInstalled === true
      ? t("已安装 · Hub 待启动")
      : state.hubInstalled === false
        ? t("未检测到 Antigravity Hub")
        : state.hubApplied
          ? t("Hub 接入已启用")
          : t("Hub 接入未启用");
  return { gateway, clients };
}

/** 扩展正在监听或存在残留时显示摘要；否则回退到模型数。 */
export function integrationModelSummary(state: IntegrationHostState | null): string | null {
  if (!state) return null;
  if (state.hasResidualConfig && !state.enabled) {
    return t("检测到 ~/.gemini/config/config.json 残留自定义配置");
  }
  if (state.executorModelLabel) {
    return t("执行模型：{model}", { model: state.executorModelLabel });
  }
  if (!state.listening || state.models === undefined) return null;
  return t("{count} 个模型可用", { count: state.models });
}
