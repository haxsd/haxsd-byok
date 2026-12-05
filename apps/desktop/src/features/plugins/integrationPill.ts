// 集成插件的状态 pill 与摘要：从宿主事实派生，而不是把“插件声明了集成”当成“已配置”。
//
// 集成插件没有 provider/账号，插件安装成功不代表接入已启用。宿主事实包括网关开关、
// 是否监听、模型数量，以及 IDE/CLI 两端是否已应用接管；卡片状态和摘要都只看这些事实。

import type { StatusTone } from "../../shared/ui/StatusPill";

/** 宿主读到的集成运行事实；null 表示还没读到（例如首屏请求失败）。 */
export interface IntegrationHostState {
  enabled: boolean;
  listening: boolean;
  /** 任一客户端（IDE/CLI）已应用接管。 */
  clientApplied: boolean;
  /** 以下为卡片摘要字段；旧测试/局部数据可以省略。 */
  port?: number;
  models?: number;
  ideApplied?: boolean;
  cliApplied?: boolean;
  /** 宿主最近一次启动/接管错误；不直接展示原文。 */
  error?: string | null;
}

export interface IntegrationPillState {
  tone: StatusTone;
  label: string;
}

export interface IntegrationStatusSummary {
  gateway: string;
  clients: string;
}

export function integrationPill(state: IntegrationHostState | null): IntegrationPillState {
  if (!state) return { tone: "info", label: t("状态待确认") };
  const gatewayReady = state.enabled && state.listening;
  if (state.error && !gatewayReady) return { tone: "bad", label: t("需要处理") };
  if (gatewayReady && state.clientApplied) return { tone: "ok", label: t("运行中") };
  if (gatewayReady) return { tone: "warn", label: t("运行中·未接管") };
  // 已写客户端但网关没在跑：端口被占用/启动失败后会停在这里，撤销仍然可用。
  if (state.clientApplied) return { tone: "warn", label: t("已接管·网关未运行") };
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
  const clients = state.ideApplied !== undefined && state.cliApplied !== undefined
    ? state.ideApplied && state.cliApplied
      ? t("IDE 与 CLI 均已接管")
      : state.ideApplied
        ? t("IDE 已接管 · CLI 未接管")
        : state.cliApplied
          ? t("IDE 未接管 · CLI 已接管")
          : t("IDE 与 CLI 均未接管")
    : state.clientApplied
      ? t("客户端已接管")
      : t("客户端未接管");
  return { gateway, clients };
}

/** 扩展正在监听时才显示模型数；否则数字没有意义。 */
export function integrationModelSummary(state: IntegrationHostState | null): string | null {
  if (!state?.listening || state.models === undefined) return null;
  return t("{count} 个模型可用", { count: state.models });
}
