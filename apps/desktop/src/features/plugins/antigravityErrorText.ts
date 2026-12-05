// Antigravity 宿主错误的界面说法，以及接管状态里 detail 的本地化摘要。
//
// 管理接口的报错是英文服务端原句（服务端不知道界面语言），直接显示就是中文界面里的一行
// 英文。这里按已知原因给出用户能照着做的说法；认不出的原因保留服务端原句，但折叠进
// “详情”，主提示只给可读的兜底。takeover.detail 描述的是 IDE/CLI 配置的可写性（JSONC
// 注释、解析失败、已写入模型数），同样翻成摘要后再展示。
//
// 表里的 match 是服务端原句里的稳定片段（server/src/antigravity/*）：改服务端文案时这里
// 要跟着改，测试会盯住这些片段仍然被翻译。

import type { AntigravityTakeover } from "../../shared/api";

export interface AntigravityErrorText {
  /** 主提示：本地化、可照着做的说法。 */
  message: string;
  /** 折叠详情：服务端原句。已知原因里只有解析/权限类保留，其余为 null。 */
  detail: string | null;
}

interface KnownReason {
  /** 服务端原句里的片段，按最长/最具体优先排列。 */
  match: string;
  text: () => string;
  /** 解析/权限类错误保留原句，折叠进详情里方便排查。 */
  keepDetail?: boolean;
}

const knownReasons: KnownReason[] = [
  // ---- 生命周期 / 启动 ----
  { match: "Antigravity Hub was not found", text: () => t("没有找到 Antigravity Hub。先安装 Antigravity，或手动启动一次再重试。") },
  { match: "cannot launch Antigravity Hub", text: () => t("启动 Antigravity Hub 失败。请确认 Antigravity 安装完整，并允许本应用启动它。") },
  { match: "Antigravity gateway cannot listen on", text: () => t("Antigravity 网关无法监听本机端口：端口可能被其它程序占用，或系统不允许绑定。关掉占用端口的程序后重试。") },
  { match: "enable the Antigravity gateway before launching Hub", text: () => t("先应用并启用 Antigravity 网关，再启动 Antigravity。") },
  { match: "enable the Antigravity gateway before touching client settings", text: () => t("先应用并启用 Antigravity 网关，再改写 IDE/CLI 设置。") },
  // ---- 设置 / 绑定 ----
  { match: "Antigravity gateway needs at least one model", text: () => t("没有可用的模型：模型库为空，或勾选的模型都没有可用角色。先在模型页添加模型，再回到这里选择。") },
  { match: "Antigravity model binding references an unknown model", text: () => t("保存的绑定里有一个模型已经不在模型库中。刷新后重新勾选要暴露的模型。") },
  { match: "duplicate Antigravity model binding", text: () => t("同一个模型被重复绑定。刷新后重新选择。") },
  { match: "Antigravity model binding must include a model hash", text: () => t("模型绑定缺少模型标识。刷新后重新选择。") },
  { match: "Antigravity gateway port must be non-zero", text: () => t("端口不能为 0。") },
  // ---- 接管时读写 IDE/CLI 配置 ----
  { match: "cannot parse IDE settings.json", text: () => t("IDE 的 settings.json 无法解析（JSONC 语法错误）。为避免写坏文件，本次没有改写。"), keepDetail: true },
  { match: "IDE settings.json is not a JSON object", text: () => t("IDE 的 settings.json 顶层不是对象。为避免写坏文件，本次没有改写。"), keepDetail: true },
  { match: "IDE jetski.cloudCodeUrl already points at a non-loopback URL", text: () => t("IDE 已经指向一个外部地址。为避免覆盖原有配置，本次没有改写；请先手动恢复原值。") },
  { match: "CLI settings.json is not valid JSON", text: () => t("CLI 的 settings.json 不是有效 JSON。为避免写坏文件，本次没有改写。"), keepDetail: true },
  { match: "CLI settings.json is not a JSON object", text: () => t("CLI 的 settings.json 顶层不是对象。为避免写坏文件，本次没有改写。"), keepDetail: true },
  { match: "has a non-object", text: () => t("设置文件里有类型不对的字段。为避免写坏文件，本次没有改写。"), keepDetail: true },
  { match: "has a non-array", text: () => t("设置文件里有类型不对的字段。为避免写坏文件，本次没有改写。"), keepDetail: true },
  { match: "cannot read settings.json", text: () => t("读不到 IDE 的设置文件（权限、文件被占用或路径不存在）。本次没有改写。"), keepDetail: true },
  { match: "cannot read CLI settings", text: () => t("读不到 CLI 的设置文件（权限、文件被占用或路径不存在）。本次没有改写。"), keepDetail: true },
  { match: "Permission denied", text: () => t("没有权限改写 IDE/CLI 的设置文件。请完全退出 Antigravity 后重试；仍失败时检查文件权限。"), keepDetail: true },
  { match: "Access is denied", text: () => t("没有权限改写 IDE/CLI 的设置文件。请完全退出 Antigravity 后重试；仍失败时检查文件权限。"), keepDetail: true },
  { match: "os error 5", text: () => t("没有权限改写 IDE/CLI 的设置文件。请完全退出 Antigravity 后重试；仍失败时检查文件权限。"), keepDetail: true },
];

/** 服务端错误前缀：`configuration error: …`、`io error: …` 等。 */
const errorPrefix = /^[a-z][a-z ]* error: /;

function rawCause(cause: unknown): string {
  if (cause instanceof Error) return cause.message;
  if (typeof cause === "string") return cause;
  if (cause && typeof cause === "object" && "message" in cause) {
    return String((cause as { message: unknown }).message ?? "");
  }
  return String(cause ?? "");
}

/**
 * 界面要显示给用户的错误说法。
 *
 * 认得出的原因给本地化说法；认不出的原因用可读兜底，服务端原句只进详情折叠。
 */
export function antigravityErrorText(cause: unknown): AntigravityErrorText {
  const raw = rawCause(cause).trim();
  if (!raw) return { message: t("操作失败，请重试。"), detail: null };
  for (const reason of knownReasons) {
    if (!raw.includes(reason.match)) continue;
    const cleaned = raw.replace(errorPrefix, "");
    return {
      message: reason.text(),
      detail: reason.keepDetail ? cleaned : null,
    };
  }
  return {
    message: t("Antigravity 操作失败，请重试；如果仍然失败，展开详情可以看到服务端原话。"),
    detail: raw.replace(errorPrefix, ""),
  };
}

export interface TakeoverDetailText {
  text: string;
  tone: "info" | "warn";
}

/**
 * IDE/CLI 接管状态 detail 的本地化摘要。
 *
 * 认不出的 detail 返回 null：detail 是服务端英文原句，直接渲染等于在中文界面里露出英文；
 * 认得出的情况已经覆盖了当前服务端能产生的全部 detail。
 */
export function antigravityTakeoverDetail(detail: string | null): TakeoverDetailText | null {
  if (!detail) return null;
  if (detail.includes("JSONC comments are not preserved")) {
    return { text: t("写回会丢失 IDE 设置里的 JSONC 注释。"), tone: "warn" };
  }
  if (detail.startsWith("Antigravity IDE still points at an earlier gateway endpoint")) {
    return { text: t("IDE 还指向上一个网关地址；重新应用会改成当前地址。"), tone: "warn" };
  }
  if (detail.startsWith("Antigravity CLI still contains models from an earlier gateway endpoint")) {
    return { text: t("CLI 里还留着上一个网关地址的模型；重新应用会清理。"), tone: "warn" };
  }
  if (detail.startsWith("Antigravity IDE settings path is not available")) {
    return { text: t("找不到 IDE 的设置文件位置（可能尚未安装或从未启动）。"), tone: "warn" };
  }
  if (detail.startsWith("Antigravity CLI settings path is not available")) {
    return { text: t("找不到 CLI 的设置文件位置。"), tone: "warn" };
  }
  if (detail.startsWith("settings.json cannot be parsed as JSONC")) {
    return { text: t("IDE 设置无法按 JSONC 解析；写回会中止，文件保持原样。"), tone: "warn" };
  }
  if (detail.startsWith("cannot read settings.json")) {
    return { text: t("读不到 IDE 的设置文件；写回会中止。"), tone: "warn" };
  }
  if (detail.startsWith("CLI settings.json is not valid JSON")) {
    return { text: t("CLI 设置不是有效 JSON；写回会中止，文件保持原样。"), tone: "warn" };
  }
  if (detail.startsWith("cannot read CLI settings")) {
    return { text: t("读不到 CLI 的设置文件；写回会中止。"), tone: "warn" };
  }
  const configured = /^(\d+)\/(\d+) configured model\(s\)$/.exec(detail);
  if (configured) {
    return {
      text: t("CLI 已写入 {applied}/{total} 个模型。", { applied: configured[1], total: configured[2] }),
      tone: "info",
    };
  }
  return null;
}

/**
 * 应用接管前必须说清的风险。
 *
 * IDE 的 settings.json 允许注释，写回时会被重排掉；这一步发生在用户点“应用”之后，
 * 所以提示要出现在按钮之前。已应用过时 detail 会自己说明注释丢失，不再重复。
 */
export function antigravityPreApplyWarning(takeover: AntigravityTakeover | null): string | null {
  if (!takeover?.ide.exists || takeover.ide.applied) return null;
  return t("应用会改写 IDE 的 settings.json，其中的 JSONC 注释不会被保留。");
}
