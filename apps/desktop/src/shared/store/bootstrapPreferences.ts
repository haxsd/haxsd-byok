import { api } from "../api";
import { applyRemoteLocalePreference } from "../../i18n/store";
import { applyRemoteDeveloperMode, applyThemePreference } from "./appStore";
import { loadUiPreferences, preferencesFromSettings } from "./uiPreferences";

/**
 * 启动时把界面偏好从服务端读回来，并接到各自的落点上。
 *
 * 主题与语言各有自己的 store（一个管 `documentElement.dataset.theme`，一个管全局 `t()`），
 * 其余几项（教程已读、待核对升级、Devin 宿主路径、卡片折叠）直接读 `useUiPreferences()`。
 *
 * 服务不可达时不阻塞启动：界面用默认值继续，离线横幅会说明原因；`index.tsx` 会定时重试，
 * 服务恢复后主题与语言仍能接上。抛错不在这里吞掉——调用点自己决定要不要提示。
 */
export async function bootstrapUiPreferences() {
  const preferences = await loadUiPreferences();
  if (preferences.theme) applyThemePreference(preferences.theme, { persistPreview: true });
  if (preferences.locale) applyRemoteLocalePreference(preferences.locale);
}

/** 独立窗口回到前台时轻量对齐服务端偏好，不写回也不覆盖用户未保存的草稿。 */
export async function syncPreferencesFromServer() {
  const settings = await api.desktopSettings();
  const preferences = preferencesFromSettings(settings);
  if (preferences.theme) applyThemePreference(preferences.theme, { persistPreview: true });
  if (preferences.locale) applyRemoteLocalePreference(preferences.locale);
  if (typeof settings?.developer_mode === "boolean") applyRemoteDeveloperMode(settings.developer_mode);
}
