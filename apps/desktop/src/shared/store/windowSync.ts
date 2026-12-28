import { isThemeId, type ThemeId } from "../theme/theme";
import type { LocalePreference } from "../../i18n/runtime";

export type WindowSyncMessage =
  | { kind: "theme"; theme: ThemeId }
  | { kind: "locale"; preference: LocalePreference }
  | { kind: "developerMode"; enabled: boolean };

const CHANNEL_NAME = "haxsd-byok-ui-sync";
export const WINDOW_SYNC_STORAGE_KEY = "haxsd-byok.ui-sync";

function createChannel(): BroadcastChannel | null {
  if (typeof BroadcastChannel === "undefined") return null;
  try {
    return new BroadcastChannel(CHANNEL_NAME);
  } catch {
    return null;
  }
}

export function parseWindowSyncMessage(value: unknown): WindowSyncMessage | null {
  if (!value || typeof value !== "object") return null;
  const record = value as Record<string, unknown>;
  if (record.kind === "theme" && typeof record.theme === "string" && isThemeId(record.theme)) {
    return { kind: "theme", theme: record.theme };
  }
  if (record.kind === "locale" && (
    record.preference === "system"
    || record.preference === "zh-CN"
    || record.preference === "en-US"
    || record.preference === "ru-RU"
  )) {
    return { kind: "locale", preference: record.preference };
  }
  if (record.kind === "developerMode" && typeof record.enabled === "boolean") {
    return { kind: "developerMode", enabled: record.enabled };
  }
  return null;
}

export function broadcastWindowSync(message: WindowSyncMessage) {
  const channel = createChannel();
  if (channel) {
    try {
      channel.postMessage(message);
    } catch {
      // 通道可能已关闭，忽略即可。
    } finally {
      channel.close();
    }
  }
  try {
    if (typeof window !== "undefined" && window.localStorage) {
      window.localStorage.setItem(WINDOW_SYNC_STORAGE_KEY, JSON.stringify({ ...message, ts: Date.now() }));
    }
  } catch {
    // 隐私模式或存储不可用时忽略，BroadcastChannel 已尽力广播。
  }
}

export function subscribeWindowSync(onMessage: (message: WindowSyncMessage) => void): () => void {
  if (typeof window === "undefined") return () => undefined;
  const channel = createChannel();
  const handleRaw = (raw: unknown) => {
    const parsed = parseWindowSyncMessage(raw);
    if (parsed) onMessage(parsed);
  };
  const onChannelMessage = (event: MessageEvent) => handleRaw(event.data);
  channel?.addEventListener("message", onChannelMessage);
  const onStorage = (event: StorageEvent) => {
    if (event.key !== WINDOW_SYNC_STORAGE_KEY || !event.newValue) return;
    try {
      handleRaw(JSON.parse(event.newValue));
    } catch {
      // 忽略非法同步载荷。
    }
  };
  window.addEventListener("storage", onStorage);
  return () => {
    channel?.removeEventListener("message", onChannelMessage);
    channel?.close();
    window.removeEventListener("storage", onStorage);
  };
}
