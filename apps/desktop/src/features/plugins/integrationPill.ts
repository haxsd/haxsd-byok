// 集成插件的状态 pill：从宿主事实派生，而不是把“插件声明了集成”当成“已配置”。
//
// 集成插件没有 provider/账号，插件安装成功不代表接入已启用。宿主事实只有三项：
// 网关已开启、网关正在监听、以及任一客户端已应用接管；pill 就按这三项聚合。

import type { StatusTone } from "../../shared/ui/StatusPill";

/** 宿主读到的集成运行事实；null 表示还没读到（例如首屏请求失败）。 */
export interface IntegrationHostState {
  enabled: boolean;
  listening: boolean;
  /** 任一客户端（IDE/CLI）已应用接管。 */
  clientApplied: boolean;
}

export interface IntegrationPillState {
  tone: StatusTone;
  label: string;
}

export function integrationPill(state: IntegrationHostState | null): IntegrationPillState {
  if (!state) return { tone: "info", label: t("含集成") };
  const gatewayReady = state.enabled && state.listening;
  if (gatewayReady && state.clientApplied) return { tone: "ok", label: t("已启用") };
  if (gatewayReady) return { tone: "warn", label: t("已启用·未接管") };
  // 已写客户端但网关没在跑：端口被占用/启动失败后会停在这里，撤销仍然可用。
  if (state.clientApplied) return { tone: "warn", label: t("已接管·网关未运行") };
  return { tone: "idle", label: t("未启用") };
}
