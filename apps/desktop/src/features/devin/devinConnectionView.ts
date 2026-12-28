//! 接入状态的推导：状态面板回答的是"现在通没通"，所以它只读已保存的配置与
//! 服务端报告的监听状态。表单草稿只决定编辑与保存（`pendingChanges`），不得
//! 让一个还没保存的开关看起来已经生效。

import type { DevinHostPorts, DevinHostStatus, DevinSettings, DevinStatus, Model } from "../../shared/api";
import type { PathStage, PathState } from "../../shared/ui/ConnectionPath";
import type { StatusTone } from "../../shared/ui/StatusPill";
import { effectiveBindingModelHash } from "./devinBindingEdits";

export interface DevinConnectionInput {
  /** 表单草稿：只用来判断"有未保存的改动"。 */
  draft: DevinSettings;
  /** 服务端已保存的配置：所有状态结论的事实来源。 */
  saved: DevinSettings;
  models: Model[];
  hostStatus: DevinHostStatus | null;
  /** 服务端报告的网关监听状态；null 表示还没问到。 */
  gateway: { listening: boolean; ready: boolean } | null;
  devinCalls: number | null;
  /** 最近一次 Devin 调用是否成功；null 表示还没有调用或读不到。 */
  lastCallSuccess: boolean | null;
}

export interface DevinGatewayState {
  tone: StatusTone;
  label: string;
  /** 已保存开启，且端口确实在监听。 */
  ready: boolean;
  /** 已保存开启，但端口还没监听：重启应用后才会生效。 */
  pendingRestart: boolean;
  listening: boolean | null;
}

export interface DevinConnectionStep {
  key: "model" | "gateway" | "connect" | "verify";
  label: string;
  hint: string;
}

export interface DevinConnectionView {
  /** 草稿与已保存配置不同：界面据此提示"有未保存的改动"。 */
  pendingChanges: boolean;
  /** 页面标题右侧的状态。 */
  summary: { tone: StatusTone; label: string };
  gateway: DevinGatewayState;
  hero: {
    connected: boolean;
    title: string;
    description: string;
    stages: PathStage[];
    /** 还没完成的步骤；全部完成时为空。 */
    steps: DevinConnectionStep[];
  };
}

/**
 * The host settings file only stores the API and inference endpoints. Its
 * local API port is normally null (unknown), which must mean "not compared"
 * rather than "mismatch".
 */
function optionalPortMatches(hostPort: number | null | undefined, wanted: number | null | undefined): boolean {
  return hostPort == null || wanted == null || hostPort === wanted;
}

export function devinPointsAtGateway(host: DevinHostStatus | null, ports: DevinHostPorts | null): boolean {
  return host?.configured === true
    && host.extension.compatible
    && host.extension.patched
    && ports !== null
    && host.ports?.api_port === ports.api_port
    && host.ports?.inference_port === ports.inference_port
    && optionalPortMatches(host.ports?.local_api_port, ports.local_api_port);
}

/**
 * 全局 Devin 接管修复横幅只在 Devin 板块已开启、网关已就绪、宿主机已写入旧配置且未在 Devin 页内时显示。
 * 未开启 Devin 板块时不打扰用户。
 */
export function shouldShowDevinTakeoverBanner(input: {
  offline: boolean;
  devinVisible: boolean;
  pathname: string;
  devinStatus: DevinStatus | null;
  host: DevinHostStatus | null;
}): boolean {
  const { offline, devinVisible, pathname, devinStatus, host } = input;
  if (offline || !devinVisible || !devinStatus?.enabled || !devinStatus.ready || !host?.configured) {
    return false;
  }
  if (pathname === "/harness/devin") return false;
  const ports: DevinHostPorts | null = devinStatus.bound_ports
    ? {
        api_port: devinStatus.bound_ports.api,
        inference_port: devinStatus.bound_ports.inference,
        local_api_port: devinStatus.bound_ports.local_api,
      }
    : null;
  return Boolean(ports && !devinPointsAtGateway(host, ports));
}

/**
 * 设置已经指向本机、但扩展补丁不完整时，可以只重打扩展，不用重写设置。
 * 兼容的 clean/patched 和 gate-only patched 都可修；未知结构（clean 但不兼容）
 * 不应假装能修，交给页面说明需要更新应用。
 */
export function devinHostRepairable(host: DevinHostStatus | null, ports: DevinHostPorts | null): boolean {
  if (!host?.configured || !host.extension.path || !ports) return false;
  if (devinPointsAtGateway(host, ports)) return false;
  if (
    host.ports?.api_port !== ports.api_port
    || host.ports?.inference_port !== ports.inference_port
    || !optionalPortMatches(host.ports?.local_api_port, ports.local_api_port)
  ) {
    return false;
  }
  return host.extension.compatible
    ? host.extension.clean || host.extension.patched
    : host.extension.patched;
}

export function devinConnectionView(input: DevinConnectionInput): DevinConnectionView {
  const { draft, saved, models, hostStatus, gateway: gatewayReading, devinCalls, lastCallSuccess } = input;
  const gatewayListening = gatewayReading?.listening ?? null;
  const gatewayReady = gatewayReading?.ready ?? false;

  const standard = saved.bindings.filter((binding) => binding.enabled);
  const defaultUid = saved.default_model_uid?.trim() || null;
  const defaultBinding = defaultUid
    ? standard.find((binding) => binding.model_uid.trim() === defaultUid) ?? null
    : null;
  const activeModel = defaultBinding
    ? models.find((model) => model.model_hash === effectiveBindingModelHash(defaultBinding)) ?? null
    : null;

  const savedEnabled = saved.enabled;
  const settingsConfigured = hostStatus?.configured ?? false;
  const extensionPatched = Boolean(hostStatus?.extension.compatible && hostStatus.extension.patched);
  const devinPointsHere = devinPointsAtGateway(hostStatus, saved);
  const allStagesUp = savedEnabled && devinPointsHere && gatewayReady && Boolean(activeModel);
  const devinState: "here" | "settings-only" | "patch-only" | "elsewhere" | "clean" | "unknown" = !savedEnabled
    ? "unknown"
    : devinPointsHere
      ? "here"
      : settingsConfigured && !extensionPatched
        ? "settings-only"
        : extensionPatched && !settingsConfigured
          ? "patch-only"
          : settingsConfigured
            ? "elsewhere"
            : hostStatus?.unconfigured
              ? "clean"
              : "unknown";
  const devinLabel = {
    here: t("已指向本机网关"),
    "settings-only": t("设置已写入，接入组件未生效"),
    "patch-only": t("接入组件已写入，缺服务地址"),
    elsewhere: t("已指向其他网关"),
    clean: t("尚未接管"),
    unknown: t("未知"),
  }[devinState];
  const devinTone: StatusTone = devinState === "here"
    ? "ok"
    : devinState === "settings-only" || devinState === "patch-only" || devinState === "clean"
      ? "warn"
      : "idle";

  const gateway: DevinGatewayState = {
    listening: gatewayListening,
    ready: savedEnabled && gatewayReady,
    pendingRestart: savedEnabled && gatewayReading !== null && !gatewayReady,
    tone: savedEnabled ? (gatewayReady ? "ok" : "warn") : gatewayListening === true ? "warn" : "idle",
    label: !savedEnabled
      ? gatewayListening === true
        ? t("已关闭（仍在监听，重启后停止）")
        : t("已关闭")
      : gatewayReading === null
        ? t("检查中…")
        : gatewayReady
          ? t("运行中")
          : gatewayListening
            ? t("端口已更改，重启后生效")
            : t("已启用，端口未监听"),
  };

  const gatewayStep: (DevinConnectionStep & { done: boolean }) | null = savedEnabled
    && gatewayReading !== null
    && !gatewayReady
    ? {
        key: "gateway",
        done: false,
        label: t("让本机网关就绪"),
        hint: gatewayListening
          ? t("端口已更改，重启后生效")
          : t("重启应用，让网关在保存的端口上监听"),
      }
    : null;
  const steps: (DevinConnectionStep & { done: boolean })[] = [
    {
      key: "model",
      done: savedEnabled && defaultBinding !== null && activeModel !== null,
      label: t("选择默认模型"),
      hint: !savedEnabled
        ? t("选择默认模型并保存设置")
        : !standard.length
          ? t("选择模型后保存")
          : !defaultUid
            ? t("选择默认模型后保存")
            : !defaultBinding
              ? t("默认模型已删除或已停用")
              : activeModel
                ? t("已选择 {model}", { model: activeModel.display_name })
                : t("模型已删除或不可用"),
    },
    ...(gatewayStep ? [gatewayStep] : []),
    {
      key: "connect",
      done: devinPointsHere,
      label: t("把 Devin 指到本机网关"),
      hint: devinPointsHere
        ? t("设置与兼容补丁均已写入")
        : devinState === "settings-only"
          ? t("设置已写入，但 Devin 仍不读取；重新写入接入配置")
          : devinState === "patch-only"
            ? t("兼容补丁已写入，重新写入服务地址")
            : t("用下面的接入设置完成"),
    },
    {
      key: "verify",
      done: lastCallSuccess === true || (lastCallSuccess === null && allStagesUp),
      label: t("在 Devin 里跑一次对话"),
      hint: devinCalls === null
        ? t("无法读取调用记录")
        : lastCallSuccess === true
          ? t("最近一次调用成功（共 {count} 条）", { count: devinCalls })
          : devinCalls > 0
            ? t("最近一次调用未成功，请检查模型或重新测试")
            : t("还没有 Devin 调用记录（不影响接管）"),
    },
  ];

  const stageState = (tone: StatusTone): PathState => tone === "ok" ? "up" : tone === "warn" ? "down" : "unknown";
  const stages: PathStage[] = [
    { key: "devin", label: "Devin", detail: devinLabel, state: stageState(devinTone) },
    {
      key: "gateway",
      label: t("本机网关"),
      detail: gateway.ready ? t("已运行") : gateway.label,
      state: stageState(gateway.tone),
    },
    {
      key: "model",
      label: t("模型库"),
      detail: activeModel
        ? activeModel.display_name
        : defaultUid
          ? defaultBinding
            ? t("模型已从模型库删除，请重新选择")
            : t("默认模型已删除或已停用")
          : standard.length
            ? t("未选择默认模型")
            : t("未绑定"),
      state: activeModel ? "up" : standard.length > 0 || defaultUid ? "down" : "unknown",
    },
  ];

  const outstanding = steps.filter((step) => !step.done);
  const connected = allStagesUp && lastCallSuccess !== false;
  const summary = {
    tone: connected ? "ok" as const : gateway.tone === "ok" ? "warn" as const : gateway.tone,
    label: connected
      ? t("已接管")
      : !savedEnabled
        ? gatewayListening === true
          ? t("已关闭（仍在监听，重启后停止）")
          : t("未启用")
        : gatewayReading === null
          ? t("检查中…")
          : t("待完成"),
  };
  const heroDescription = connected
    ? lastCallSuccess === true
      ? t("模型请求已走本机网关。")
      : devinCalls === 0
        ? t("配置与网关已就绪，现在可以在 Devin 里发起对话验证。")
        : t("模型请求已走本机网关。")
    : outstanding[0]?.label ?? t("检查中…");
  return {
    pendingChanges: JSON.stringify(draft) !== JSON.stringify(saved),
    summary,
    gateway,
    hero: {
      connected,
      title: connected
        ? t("已接管")
        : outstanding.length
          ? t("还差 {count} 步", { count: outstanding.length })
          : t("正在检查连接…"),
      description: heroDescription,
      stages,
      steps: outstanding.map(({ key, label, hint }) => ({ key, label, hint })),
    },
  };
}
