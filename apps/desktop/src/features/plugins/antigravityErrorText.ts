// Antigravity 宿主错误的界面说法。
//
// 管理接口的报错是英文服务端原句（服务端不知道界面语言），直接显示就是中文界面里的一行
// 英文。这里按已知原因给出用户能照着做的说法；认不出的原因保留服务端原句，但折叠进
// “详情”，主提示只给可读的兜底。
//
// 表里的 match 是服务端原句里的稳定片段（server/src/antigravity/*）：改服务端文案时这里
// 要跟着改，测试会盯住这些片段仍然被翻译。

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
  { match: "Antigravity Hub is already running", text: () => t("Antigravity Hub 已在运行，请先彻底退出所有 Antigravity 进程（包括系统托盘），再回来点击「应用」。") },
  { match: "Antigravity Hub exited immediately after launch", text: () => t("Antigravity Hub 启动后立即退出。请先手动启动一次确认安装正常，再重试。"), keepDetail: true },
  { match: "Antigravity Hub did not exit after force close", text: () => t("强制关闭后 Antigravity Hub 仍未退出，请手动完全退出所有 Antigravity 进程（包括系统托盘）后重试。") },
  { match: "enable the Antigravity gateway before launching Hub", text: () => t("先应用并启用 Antigravity 网关，再启动 Antigravity。") },
  // ---- 设置 / 绑定 ----
  { match: "Antigravity models require a configured context window", text: () => t("勾选的模型未配置上下文窗口：请先在模型页编辑这些模型，展开「高级」并填写有效的上下文窗口 Token（4096–10000000），再回到这里应用。"), keepDetail: true },
  { match: "Antigravity gateway needs at least one model", text: () => t("没有可用的模型：模型库为空，或勾选的模型都没有可用角色。先在模型页添加模型，再回到这里选择。") },
  { match: "all Antigravity bindings reference deleted models", text: () => t("已保存的绑定全部指向已删除的模型。请重新勾选要暴露的模型后再次应用。") },
  { match: "Antigravity model binding references an unknown model", text: () => t("保存的绑定里有一个模型已经不在模型库中。刷新后重新勾选要暴露的模型。") },
  { match: "duplicate Antigravity model binding", text: () => t("同一个模型被重复绑定。刷新后重新选择。") },
  { match: "Antigravity model binding must include a model hash", text: () => t("模型绑定缺少模型标识。刷新后重新选择。") },
  { match: "Antigravity gateway port must be non-zero", text: () => t("端口不能为 0。") },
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
