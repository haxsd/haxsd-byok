import type { IconifyIcon } from "@iconify/react";
import cursorIconUrl from "../../shared/assets/icons/cursor.svg";
import { navAntigravityIcon, navCodexIcon, navDevinIcon } from "../../shared/ui/navIcons";
import { terminalIcon } from "../../shared/ui/icons";
import type { AntigravityStatus, ClaudeStatus, ClaudeTakeover, CodexStatus, CursorHarnessStatus, DevinHostStatus, DevinStatus } from "../../shared/api";
import type { EntryStatus, StatusTone } from "../../shell/connectionStatus";
import { cursorEntryStatus, devinEntryStatus } from "../../shell/connectionStatus";
import { codexConnectionView } from "../codex/codexConnectionView";
import { claudeConnectionView } from "../claude/claudeConnectionView";
import { antigravityConnectionView, antigravityEntryStatus } from "../plugins/antigravityConnectionView";

/**
 * 客户端接入模块的清单。
 *
 * 导航栏只留一个「接入」入口，具体客户端在接入页里切换：接一个新客户端时改这里
 * 一处即可，顶栏不会跟着变长。每个客户端自己的页面、路由与状态推导都留在原处，
 * 模块之间仍然互不影响。
 */
export interface HarnessClientEntry {
  /** 该客户端是否正在通过本机网关工作；聚合文案只用它计数。 */
  active: boolean;
  status: EntryStatus<string> | null;
}

export type HarnessClientId = "cursor" | "devin" | "codex" | "claude" | "antigravity";

export const DEFAULT_VISIBLE_HARNESS_CLIENTS: readonly HarnessClientId[] = ["cursor", "codex", "antigravity"];

export interface HarnessClient {
  id: HarnessClientId;
  path: string;
  label: string;
  icon: IconifyIcon | string;
  entry(state: HarnessState): HarnessClientEntry;
}

export interface HarnessState {
  cursorHarness: CursorHarnessStatus | null;
  devinStatus: DevinStatus | null;
  devinHostStatus: DevinHostStatus | null;
  codexStatus: CodexStatus | null;
  claudeStatus: ClaudeStatus | null;
  claudeTakeover: ClaudeTakeover | null;
  antigravityStatus?: AntigravityStatus | null;
  antigravityError?: unknown;
}

export const harnessClients: HarnessClient[] = [
  {
    id: "cursor",
    path: "/harness/cursor",
    label: "Grok Build",
    icon: cursorIconUrl,
    entry: ({ cursorHarness }) => {
      const status = cursorEntryStatus(cursorHarness);
      return { active: status?.state === "taken-over", status };
    },
  },
  {
    id: "devin",
    path: "/harness/devin",
    label: "Devin",
    icon: navDevinIcon,
    entry: ({ devinStatus, devinHostStatus }) => {
      const status = devinEntryStatus(devinStatus, devinHostStatus);
      return { active: status?.state === "taken-over", status };
    },
  },
  {
    id: "codex",
    path: "/harness/codex",
    label: "Codex",
    icon: navCodexIcon,
    entry: ({ codexStatus }) => {
      const status = codexConnectionView(codexStatus);
      return { active: status.state === "taken-over", status };
    },
  },
  {
    id: "claude",
    path: "/harness/claude",
    label: "Claude",
    // 通用终端图标：这里不打包 Anthropic / Claude 的商标 Logo。
    icon: terminalIcon,
    entry: ({ claudeStatus, claudeTakeover }) => {
      const status = claudeConnectionView(claudeStatus, claudeTakeover);
      return { active: status.state === "taken-over", status };
    },
  },
  {
    id: "antigravity",
    path: "/harness/antigravity",
    label: "Antigravity",
    icon: navAntigravityIcon,
    entry: ({ antigravityStatus, antigravityError }) => {
      const status = antigravityEntryStatus(antigravityStatus ?? null, antigravityError);
      const view = antigravityConnectionView(antigravityStatus ?? null, antigravityError);
      return { active: view.active, status };
    },
  },
];

/** 当前路径属于哪个客户端；不属于任何客户端时返回 null。 */
export function harnessClientAt(pathname: string): HarnessClient | null {
  return harnessClients.find(
    (client) => pathname === client.path || pathname.startsWith(`${client.path}/`),
  ) ?? null;
}

/**
 * 把持久化值规范成按清单顺序去重的客户端 ID 列表；非法或过滤后为空时返回 null（调用方回退默认）。
 */
export function normalizeVisibleHarnessClientIds(raw: unknown): HarnessClientId[] | null {
  if (!Array.isArray(raw)) return null;
  const selected = new Set<string>();
  for (const entry of raw) {
    if (typeof entry === "string") selected.add(entry);
  }
  const ordered = harnessClients.filter((client) => selected.has(client.id)).map((client) => client.id);
  return ordered.length > 0 ? ordered : null;
}

/** 按声明顺序返回当前应当出现在顶栏与切换栏中的接入客户端列表。 */
export function visibleHarnessClients(ids?: readonly HarnessClientId[] | null): HarnessClient[] {
  const activeIds = normalizeVisibleHarnessClientIds(ids) ?? DEFAULT_VISIBLE_HARNESS_CLIENTS;
  const idSet = new Set<HarnessClientId>(activeIds);
  return harnessClients.filter((client) => idSet.has(client.id));
}

/**
 * 顶部「接入」入口的状态：文案只用计数，单个客户端的细节放在页面内的切换项里。
 *
 * 部分接入是正常用法（很多人只用一两个客户端），不能因为没接满就整项变黄；
 * 只有硬冲突仍用红色提示。
 */
export function harnessEntryStatus(state: HarnessState, clients: readonly HarnessClient[] = harnessClients): EntryStatus<string> {
  const entries = clients.map((client) => client.entry(state));
  const active = entries.filter((entry) => entry.active).length;
  const total = entries.length;
  const tone: StatusTone = entries.some((entry) => entry.status?.tone === "bad")
    ? "bad"
    : total > 0 && active === total ? "ok" : "idle";
  return {
    state: active === 0 ? "none-active" : `${active}-active`,
    tone,
    label: active === 0 ? t("未接入") : t("{active}/{total} 已接入", { active, total }),
  };
}
