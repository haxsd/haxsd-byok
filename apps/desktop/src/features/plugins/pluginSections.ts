import { pluginText, type PluginDescriptor } from "../../shared/api";

/** 插件弹窗的三种用途；账号类和扩展类共用页面壳，但打开不同的面板。 */
export type PluginDialogMode = "add" | "settings" | "integration";

export interface PluginSections {
  accounts: PluginDescriptor[];
  integrations: PluginDescriptor[];
}

/**
 * 插件是分发单元，能力按声明派生，不额外引入 type 字段：
 * - providers/resources 存在 → 账号接入能力；
 * - integrations 存在 → 宿主功能扩展。
 *
 * 同一个插件可以两者都有，所以这里返回两个集合而不是二选一；页面按 section 渲染。
 */
export function hasAccountSurface(plugin: PluginDescriptor): boolean {
  return plugin.providers.length > 0 || plugin.resources.length > 0;
}

export function hasIntegrationSurface(plugin: PluginDescriptor): boolean {
  return (plugin.integrations ?? []).length > 0;
}

export function partitionPlugins(plugins: PluginDescriptor[]): PluginSections {
  return {
    // 没有声明任何能力的旧插件按账号类处理，避免升级后从页面上消失。
    accounts: plugins.filter((plugin) => hasAccountSurface(plugin) || !hasIntegrationSurface(plugin)),
    integrations: plugins.filter(hasIntegrationSurface),
  };
}

/** 搜索范围包含插件名/作者，以及账号与扩展的显示名，避免只能靠插件名找功能。 */
export function matchesPluginQuery(plugin: PluginDescriptor, query: string, locale: string): boolean {
  const normalized = query.trim().toLowerCase();
  if (!normalized) return true;
  const fields = [
    plugin.name,
    plugin.id,
    plugin.author ?? "",
    ...plugin.providers.map((provider) => pluginText(provider.displayName, locale)),
    ...plugin.resources.map((resource) => pluginText(resource.displayName, locale)),
    ...(plugin.integrations ?? []).map((integration) => pluginText(integration.displayName, locale)),
  ];
  return fields.some((field) => field.toLowerCase().includes(normalized));
}

export function pluginAccountCount(plugin: PluginDescriptor): number {
  return plugin.resources.reduce((total, resource) => total + resource.resources.length, 0);
}

/** 模型总数与启用数分开：停用的模型也要在卡片上看得见。 */
export function pluginModelCounts(plugin: PluginDescriptor): { total: number; enabled: number } {
  return plugin.providers.reduce(
    (counts, provider) => ({
      total: counts.total + provider.models.length,
      enabled: counts.enabled + provider.models.filter((model) => model.enabled).length,
    }),
    { total: 0, enabled: 0 },
  );
}

export function isAccountConfigured(plugin: PluginDescriptor): boolean {
  return plugin.providers.some((provider) => provider.configured);
}

export function accountConfiguredCount(plugins: PluginDescriptor[]): number {
  return plugins.filter(isAccountConfigured).length;
}

/** 顶部“账号模型”只统计已配置账号提供的、当前启用的模型。 */
export function accountModelTotal(plugins: PluginDescriptor[]): number {
  return plugins.reduce(
    (total, plugin) => total + plugin.providers.reduce(
      (count, provider) => count + (provider.configured
        ? provider.models.filter((model) => model.enabled).length
        : 0),
      0,
    ),
    0,
  );
}
