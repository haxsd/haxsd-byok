import type { AntigravityStatus } from "../../shared/api";
import type { PathStage } from "../../shared/ui/ConnectionPath";
import type { EntryStatus, StatusTone } from "../../shell/connectionStatus";

/**
 * Antigravity 接入状态的唯一推导口径。
 *
 * 顶栏/切换 Tab、接入页 Hero/阶段条、面板客户端状态行全部从这里取结论，
 * 避免同一份网关状态在几个页面各写一套判断，出现「网关已监听就误报绿已接入」的分歧。
 */
export type AntigravityConnectionState =
  | "checking"
  | "error"
  | "disabled"
  | "pending-start"
  | "hub-missing"
  | "connected"
  | "restart-hub"
  | "awaiting-hub";

export interface AntigravityConnectionView {
  state: AntigravityConnectionState;
  tone: StatusTone;
  label: string;
  title: string;
  description: string;
  /** 是否已完整接管：无错误、网关监听中、且 Hub 已连入本机网关。 */
  active: boolean;
  clientPillTone: StatusTone;
  clientPillLabel: string;
  clientDetail: string;
  hubStageState: NonNullable<PathStage["state"]>;
  hubStageDetail: string;
  gatewayStageState: NonNullable<PathStage["state"]>;
  gatewayStageDetail: string;
}

export function antigravityConnectionView(
  status: AntigravityStatus | null,
  loadError?: unknown,
): AntigravityConnectionView {
  if (!status) {
    if (loadError != null) {
      return {
        state: "error",
        tone: "bad",
        label: t("读取失败"),
        title: t("读取失败"),
        description: t("无法读取 Antigravity 接入状态，请重试。"),
        active: false,
        clientPillTone: "bad",
        clientPillLabel: t("读取失败"),
        clientDetail: t("无法读取 Antigravity 接入状态，请重试。"),
        hubStageState: "unknown",
        hubStageDetail: t("读取中…"),
        gatewayStageState: "unknown",
        gatewayStageDetail: t("读取中…"),
      };
    }
    return {
      state: "checking",
      tone: "idle",
      label: t("读取中…"),
      title: t("读取中…"),
      description: t("正在读取 Antigravity 接入状态…"),
      active: false,
      clientPillTone: "idle",
      clientPillLabel: t("读取中…"),
      clientDetail: t("正在读取 Antigravity 接入状态…"),
      hubStageState: "unknown",
      hubStageDetail: t("读取中…"),
      gatewayStageState: "unknown",
      gatewayStageDetail: t("读取中…"),
    };
  }

  if (status.error) {
    const detail = t("网关启动或连接失败，请查看下方详情。");
    return {
      state: "error",
      tone: "bad",
      label: t("需要处理"),
      title: t("需要处理"),
      description: detail,
      active: false,
      clientPillTone: "bad",
      clientPillLabel: t("需要处理"),
      clientDetail: detail,
      gatewayStageState: "down",
      gatewayStageDetail: status.listening
        ? t("监听 {port}", { port: status.port })
        : status.enabled
          ? t("未监听")
          : t("未启用"),
      hubStageState: status.hubConnected
        ? "up"
        : status.hubRunning || status.listening
          ? "down"
          : "unknown",
      hubStageDetail: status.hubConnected
        ? t("已连通")
        : status.hubRunning
          ? t("运行中，未接入")
          : status.listening && !status.hubExe
            ? t("未检测到安装")
            : status.listening
              ? t("待接入 Hub")
              : t("未启动"),
    };
  }

  const gatewayStageState: NonNullable<PathStage["state"]> = status.listening ? "up" : "unknown";
  const gatewayStageDetail = status.listening
    ? t("监听 {port}", { port: status.port })
    : status.enabled
      ? t("未监听")
      : t("未启用");

  if (!status.enabled) {
    return {
      state: "disabled",
      tone: "idle",
      label: t("未接入"),
      title: t("未接入"),
      description: t("启用后，模型库里的模型会出现在 Antigravity 的模型选择器中。"),
      active: false,
      clientPillTone: "idle",
      clientPillLabel: t("未接入"),
      clientDetail: t("应用会启用本机网关，并以接入模式启动 Hub。"),
      gatewayStageState,
      gatewayStageDetail,
      hubStageState: "unknown",
      hubStageDetail: t("未启动"),
    };
  }

  if (!status.listening) {
    return {
      state: "pending-start",
      tone: "warn",
      label: t("待启动"),
      title: t("已启用，等待启动"),
      description: t("配置已保存，但网关尚未监听；请在下方重新应用。"),
      active: false,
      clientPillTone: "warn",
      clientPillLabel: t("待启动"),
      clientDetail: t("配置已保存，但网关尚未监听；请在下方重新应用。"),
      gatewayStageState,
      gatewayStageDetail,
      hubStageState: "unknown",
      hubStageDetail: t("未启动"),
    };
  }

  if (!status.hubExe) {
    return {
      state: "hub-missing",
      tone: "warn",
      label: t("未检测到 Hub"),
      title: t("未检测到 Hub"),
      description: t("网关已监听端口 {port}，但本机没有检测到 Antigravity Hub 安装；请安装 Hub 后重试。", { port: status.port }),
      active: false,
      clientPillTone: "warn",
      clientPillLabel: t("未检测到 Hub"),
      clientDetail: t("网关已监听端口 {port}，但本机没有检测到 Antigravity Hub 安装。", { port: status.port }),
      gatewayStageState,
      gatewayStageDetail,
      hubStageState: "down",
      hubStageDetail: t("未检测到安装"),
    };
  }

  if (status.hubConnected === true) {
    const detail = t("Hub 已连入本机网关；模型选择器出现即可使用。");
    return {
      state: "connected",
      tone: "ok",
      label: t("已连通"),
      title: t("已连通"),
      description: t("本机网关正在为 Antigravity Hub 提供模型库里的模型。"),
      active: true,
      clientPillTone: "ok",
      clientPillLabel: t("已连通"),
      clientDetail: detail,
      gatewayStageState,
      gatewayStageDetail,
      hubStageState: "up",
      hubStageDetail: t("已连通"),
    };
  }

  if (status.hubRunning) {
    const detail = t("网关已监听，但检测到 Hub 旧实例尚未退出；请彻底退出 Hub 后重启。");
    return {
      state: "restart-hub",
      tone: "warn",
      label: t("待重启 Hub"),
      title: t("网关运行中，等待重启 Hub"),
      description: detail,
      active: false,
      clientPillTone: "warn",
      clientPillLabel: t("待重启 Hub"),
      clientDetail: detail,
      gatewayStageState,
      gatewayStageDetail,
      hubStageState: "down",
      hubStageDetail: t("运行中，未接入"),
    };
  }

  const awaiting = t("本机网关已监听端口 {port}；启动或重启 Antigravity Hub 后就会连入。", { port: status.port });
  return {
    state: "awaiting-hub",
    tone: "warn",
    label: t("待接入 Hub"),
    title: t("网关运行中，等待 Hub 接入"),
    description: awaiting,
    active: false,
    clientPillTone: "warn",
    clientPillLabel: t("待接入 Hub"),
    clientDetail: awaiting,
    gatewayStageState,
    gatewayStageDetail,
    hubStageState: "down",
    hubStageDetail: t("待接入 Hub"),
  };
}

/** 供顶栏/切换 Tab 直接消费的 EntryStatus 投影。 */
export function antigravityEntryStatus(
  status: AntigravityStatus | null,
  loadError?: unknown,
): EntryStatus<AntigravityConnectionState> | null {
  if (!status && loadError == null) return null;
  const view = antigravityConnectionView(status, loadError);
  return { state: view.state, tone: view.tone, label: view.label };
}
