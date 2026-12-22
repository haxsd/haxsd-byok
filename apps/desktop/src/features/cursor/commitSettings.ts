import { api, type CommitSettingsView } from "../../shared/api";
import type { Locale } from "../../i18n/runtime";

/**
 * 读提交信息设置：**只读**。
 *
 * 默认提示词的语言由服务端自动跟随应用语言（`accept-language`），读取路径不得产生任何写入。
 */
export async function loadCommitSettings(locale: Locale): Promise<CommitSettingsView> {
  return api.commitSettings(locale);
}
