import type { WebSearchProvider } from "../../shared/api";

/** 分组是纯展示：面板按种类的性质把 36 行分成三组，免得把 24 个免费源和 12 个商业 API 混排。 */
export type ProviderGroup = "general" | "structured" | "commercial";

export type ProviderGroupMeta = { id: ProviderGroup; labelKey: "通用网页搜索" | "结构化与垂直来源" | "商业搜索 API"; descriptionKey: string };

/**
 * 分组是纯展示：面板按种类的性质把 36 行分成三组，免得把 24 个免费源和 12 个商业 API 混排。
 * 这里只给出 i18n 的源文案（与 t() 的字面量一致），翻译在组件里用字面量 t() 完成。
 */
export const PROVIDER_GROUPS: ProviderGroupMeta[] = [
  { id: "general", labelKey: "通用网页搜索", descriptionKey: "直接抓取搜索引擎结果页；部分站点会返回人机校验，被跳过时不算失败。" },
  { id: "structured", labelKey: "结构化与垂直来源", descriptionKey: "JSON API 或专门的站点，稳定但只覆盖对应领域（百科、代码、软件包、论文）。" },
  { id: "commercial", labelKey: "商业搜索 API", descriptionKey: "需要自备 API Key 的服务（AnySearch 可匿名使用但额度很低）。测试按钮会发起一次真实搜索，按其计费规则可能收费。" },
];

const GROUP_BY_ID: Record<string, ProviderGroup> = {
  google: "general",
  bing: "general",
  brave: "general",
  duckduckgo: "general",
  duckduckgo_lite: "general",
  startpage: "general",
  yahoo: "general",
  mojeek: "general",
  qwant: "general",
  ecosia: "general",
  yandex: "general",
  baidu: "general",
  sogou: "general",
  so360: "general",
  naver: "general",
  seznam: "general",
  wikipedia: "structured",
  github: "structured",
  stackoverflow: "structured",
  crates_io: "structured",
  npm: "structured",
  pypi: "structured",
  arxiv: "structured",
  crossref: "structured",
  deepseek: "commercial",
  tavily: "commercial",
  brave_api: "commercial",
  exa: "commercial",
  serper: "commercial",
  bocha: "commercial",
  zhipu: "commercial",
  firecrawl: "commercial",
  parallel: "commercial",
  tinyfish: "commercial",
  keenable: "commercial",
  anysearch: "commercial",
  opencode: "commercial",
};

export function providerGroup(provider: Pick<WebSearchProvider, "id" | "kind">): ProviderGroup {
  return GROUP_BY_ID[provider.id] ?? (provider.kind === "api" ? "commercial" : "structured");
}

/** 面板里的显示名。未登记的新 id 直接显示 id，不猜名字。 */
const DISPLAY_NAMES: Record<string, string> = {
  google: "Google",
  bing: "Bing",
  brave: "Brave Search",
  duckduckgo: "DuckDuckGo（HTML）",
  duckduckgo_lite: "DuckDuckGo Lite",
  startpage: "Startpage",
  yahoo: "Yahoo",
  mojeek: "Mojeek",
  qwant: "Qwant",
  ecosia: "Ecosia",
  yandex: "Yandex",
  baidu: "百度",
  sogou: "搜狗",
  so360: "360 搜索",
  naver: "Naver",
  seznam: "Seznam",
  wikipedia: "Wikipedia",
  github: "GitHub",
  stackoverflow: "Stack Overflow",
  crates_io: "crates.io",
  npm: "npm",
  pypi: "PyPI",
  arxiv: "arXiv",
  crossref: "Crossref",
  deepseek: "DeepSeek Search",
  tavily: "Tavily",
  brave_api: "Brave Search API",
  exa: "Exa",
  serper: "Serper",
  bocha: "Bocha",
  zhipu: "Zhipu BigModel",
  firecrawl: "Firecrawl",
  parallel: "Parallel Search",
  tinyfish: "TinyFish Search",
  keenable: "Keenable",
  anysearch: "AnySearch",
  opencode: "OpenCode Web Search",
};

export function providerDisplayName(provider: Pick<WebSearchProvider, "id" | "name">): string {
  return DISPLAY_NAMES[provider.id] ?? provider.name ?? provider.id;
}

/** 一行右侧的状态徽标：需要 Key / 已保存 Key / 可匿名。返回 i18n 源文案（t() 的字面量）。 */
export function keyBadgeKey(provider: WebSearchProvider): { text: "无需 Key" | "Key 已保存" | "需要 API Key" | "可匿名使用"; tone: "ok" | "warn" | "muted" } {
  if (!provider.accepts_key) return { text: "无需 Key", tone: "muted" };
  if (provider.key_configured) return { text: "Key 已保存", tone: "ok" };
  if (provider.requires_key) return { text: "需要 API Key", tone: "warn" };
  return { text: "可匿名使用", tone: "muted" };
}

/**
 * 面板输入草稿。`keys` 只存用户正在输入的新 Key（明文不回传，已保存的 Key 不在里面）；
 * `enabled` 是开关草稿。与已保存状态比较得到是否有未保存修改。
 */
export type WebSearchDraft = {
  strategy: "multiple" | "single";
  enabled: string[];
  single_provider: string | null;
  keys: Record<string, string>;
  clear_keys: string[];
};

export function draftFromSaved(saved: { strategy: "multiple" | "single"; enabled: string[]; single_provider: string | null }): WebSearchDraft {
  return { strategy: saved.strategy, enabled: [...saved.enabled], single_provider: saved.single_provider, keys: {}, clear_keys: [] };
}

/** 是否有未保存修改（只针对开关/策略；新输入但未保存的 Key 由行内保存按钮自行提交）。 */
export function isDraftDirty(saved: { strategy: string; enabled: string[]; single_provider: string | null }, draft: WebSearchDraft): boolean {
  const same = (a: string[], b: string[]) =>
    a.length === b.length && [...a].sort().every((value, index) => value === [...b].sort()[index]);
  return saved.strategy !== draft.strategy
    || saved.single_provider !== draft.single_provider
    || !same(saved.enabled, draft.enabled);
}

/** 把一次 PUT 提交物组装出来。空的新 Key 不发送（沿用已保存）；clear_keys 只在显式清除时带。 */
export function buildSettingsInput(draft: WebSearchDraft) {
  const keys: Record<string, string> = {};
  for (const [id, key] of Object.entries(draft.keys)) {
    if (key.trim()) keys[id] = key.trim();
  }
  const input: { strategy: "multiple" | "single"; enabled: string[]; single_provider: string | null; keys?: Record<string, string>; clear_keys?: string[] } = {
    strategy: draft.strategy,
    enabled: [...draft.enabled],
    single_provider: draft.single_provider,
  };
  if (Object.keys(keys).length) input.keys = keys;
  if (draft.clear_keys.length) input.clear_keys = [...draft.clear_keys];
  return input;
}

/** 单引擎模式下"优先引擎"下拉里可用的候选项：已开启且可用的引擎（没有 Key 的付费 API 不可选）。 */
export function singleCandidates(providers: WebSearchProvider[], draft: WebSearchDraft): WebSearchProvider[] {
  return providers.filter(provider => draft.enabled.includes(provider.id) && (provider.keyless_allowed || provider.key_configured));
}

export function groupProviders(providers: WebSearchProvider[]): Array<ProviderGroupMeta & { providers: WebSearchProvider[] }> {
  return PROVIDER_GROUPS.map(group => ({
    ...group,
    providers: providers.filter(provider => providerGroup(provider) === group.id),
  }));
}
