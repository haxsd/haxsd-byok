import type { CustomSearchProvider, WebSearchProvider } from "../../shared/api";

/** 分组是纯展示：面板按种类的性质把 21 个内置源和自定义源分成四组。 */
export type ProviderGroup = "general" | "structured" | "commercial" | "custom";

export type ProviderGroupMeta = {
  id: ProviderGroup;
  labelKey: "通用网页搜索" | "结构化与垂直来源" | "商业搜索 API" | "自定义搜索 API";
  descriptionKey: string;
};

/**
 * 分组是纯展示：面板按种类的性质把 21 个内置源和自定义搜索 API 分组。
 * 这里只给出 i18n 的源文案（与 t() 的字面量一致），翻译在组件里用字面量 t() 完成。
 */
export const PROVIDER_GROUPS: ProviderGroupMeta[] = [
  { id: "general", labelKey: "通用网页搜索", descriptionKey: "直接抓取搜索引擎结果页；部分站点会返回人机校验，被跳过时不算失败。" },
  { id: "structured", labelKey: "结构化与垂直来源", descriptionKey: "JSON API 或专门的站点，稳定但只覆盖对应领域（百科、代码、软件包、论文）。" },
  { id: "commercial", labelKey: "商业搜索 API", descriptionKey: "需要自备 API Key 的主流商业搜索服务。测试按钮会发起一次真实搜索，按其计费规则可能收费。" },
  { id: "custom", labelKey: "自定义搜索 API", descriptionKey: "对接任意 JSON REST 搜索接口或自建 SearXNG，支持 GET/POST、自定义认证 Header 与 JSON Pointer 映射。" },
];

const GROUP_BY_ID: Record<string, ProviderGroup> = {
  bing: "general",
  brave: "general",
  yahoo: "general",
  mojeek: "general",
  baidu: "general",
  duckduckgo_lite: "general",
  wikipedia: "structured",
  github: "structured",
  stackoverflow: "structured",
  crates_io: "structured",
  npm: "structured",
  pypi: "structured",
  arxiv: "structured",
  deepseek: "commercial",
  tavily: "commercial",
  brave_api: "commercial",
  exa: "commercial",
  serper: "commercial",
  bocha: "commercial",
  zhipu: "commercial",
  firecrawl: "commercial",
};

export function providerGroup(provider: Pick<WebSearchProvider, "id" | "kind" | "custom">): ProviderGroup {
  if (provider.custom || provider.id.startsWith("custom:")) return "custom";
  return GROUP_BY_ID[provider.id] ?? (provider.kind === "api" ? "commercial" : "structured");
}

/** 面板里的显示名。未登记的新 id 直接显示 id，不猜名字。 */
const DISPLAY_NAMES: Record<string, string> = {
  bing: "Bing",
  brave: "Brave Search",
  yahoo: "Yahoo",
  mojeek: "Mojeek",
  baidu: "百度",
  duckduckgo_lite: "DuckDuckGo Lite",
  wikipedia: "Wikipedia",
  github: "GitHub",
  stackoverflow: "Stack Overflow",
  crates_io: "crates.io",
  npm: "npm",
  pypi: "PyPI",
  arxiv: "arXiv",
  deepseek: "DeepSeek Search",
  tavily: "Tavily",
  brave_api: "Brave Search API",
  exa: "Exa",
  serper: "Serper",
  bocha: "Bocha",
  zhipu: "Zhipu BigModel",
  firecrawl: "Firecrawl",
};

export function providerDisplayName(provider: Pick<WebSearchProvider, "id" | "name">): string {
  return DISPLAY_NAMES[provider.id] ?? (provider.name?.trim() || provider.id);
}

/** 一行右侧的状态徽标：需要 Key / 已保存 Key / 可匿名。返回 i18n 源文案（t() 的字面量）。 */
export function keyBadgeKey(provider: WebSearchProvider): { text: "无需 Key" | "Key 已保存" | "需要 API Key" | "可匿名使用"; tone: "ok" | "warn" | "muted" } {
  if (!provider.accepts_key) return { text: "无需 Key", tone: "muted" };
  if (provider.key_configured) return { text: "Key 已保存", tone: "ok" };
  if (provider.requires_key) return { text: "需要 API Key", tone: "warn" };
  return { text: "可匿名使用", tone: "muted" };
}

export type CustomSearchPresetId = "standard_post" | "searxng";

const MAX_CUSTOM_ID_SUFFIX = 48;

/** 从名称派生一个满足后端校验规则且不冲突的 `custom:<slug>` 标识。 */
export function slugifyCustomId(name: string, existingIds: Iterable<string>): string {
  const existing = new Set(existingIds);
  const slug = name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/-+/g, "-")
    .replace(/^-+|-+$/g, "")
    .replace(/^_+|_+$/g, "")
    .slice(0, MAX_CUSTOM_ID_SUFFIX);
  const base = `custom:${slug || "api"}`;
  if (!existing.has(base)) return base;
  for (let index = 2; index < 10000; index += 1) {
    const suffix = `-${index}`;
    const trimmed = `custom:${(slug || "api").slice(0, MAX_CUSTOM_ID_SUFFIX - suffix.length)}${suffix}`;
    if (!existing.has(trimmed)) return trimmed;
  }
  return `custom:api-${Date.now()}`;
}

/** 一键创建标准 POST 或自建 SearXNG 的预设模板草稿。 */
export function createCustomProviderPreset(preset: CustomSearchPresetId, existingIds: Iterable<string>): CustomSearchProvider {
  if (preset === "searxng") {
    return {
      id: slugifyCustomId("SearXNG", existingIds),
      name: "SearXNG",
      method: "GET",
      url: "http://127.0.0.1:8080/search?q={query}&format=json",
      auth_header: "",
      auth_prefix: "",
      body_template: "",
      items_path: "/results",
      title_path: "/title",
      link_path: "/url",
      snippet_path: "/content",
    };
  }
  return {
    id: slugifyCustomId("Custom Search API", existingIds),
    name: "Custom Search API",
    method: "POST",
    url: "https://api.example.com/v1/search",
    auth_header: "authorization",
    auth_prefix: "Bearer ",
    body_template: '{\n  "query": "{{query}}",\n  "count": 10\n}',
    items_path: "/results",
    title_path: "/title",
    link_path: "/url",
    snippet_path: "/snippet",
  };
}

/** 与后端 `CustomSearchProvider::normalized` 保持一致的规范化（保留 auth_prefix 尾部空格）。 */
export function normalizeCustomProvider(provider: CustomSearchProvider): CustomSearchProvider {
  const authHeader = provider.auth_header.trim().toLowerCase();
  return {
    id: provider.id.trim().toLowerCase(),
    name: provider.name.trim(),
    method: provider.method,
    url: provider.url.trim(),
    auth_header: authHeader,
    auth_prefix: authHeader ? provider.auth_prefix.trimStart() : "",
    body_template: provider.method === "POST" ? provider.body_template.trim() : "",
    items_path: provider.items_path.trim(),
    title_path: provider.title_path.trim(),
    link_path: provider.link_path.trim(),
    snippet_path: provider.snippet_path.trim(),
  };
}

export type CustomProviderValidationError =
  | { code: "id_prefix" }
  | { code: "id_suffix" }
  | { code: "id_duplicate" }
  | { code: "name" }
  | { code: "url" }
  | { code: "get_missing_query" }
  | { code: "header_invalid" }
  | { code: "header_reserved"; header: string }
  | { code: "prefix_invalid" }
  | { code: "post_body_empty" }
  | { code: "post_body_oversized" }
  | { code: "post_body_json" }
  | { code: "post_body_object" }
  | { code: "post_body_missing_query" }
  | { code: "items_path" }
  | { code: "link_path" }
  | { code: "title_path" }
  | { code: "snippet_path" };

const RESERVED_HEADERS = new Set([
  "host",
  "content-length",
  "content-type",
  "transfer-encoding",
  "connection",
  "accept-encoding",
  "user-agent",
]);

const HEADER_NAME_RE = /^[a-z0-9!#$%&'*+.^_`|~-]+$/;
const printableAsciiRe = /^[\x20-\x7e]*$/;

function jsonContainsQueryPlaceholder(value: unknown): boolean {
  if (typeof value === "string") return value.includes("{{query}}");
  if (Array.isArray(value)) return value.some(jsonContainsQueryPlaceholder);
  if (value && typeof value === "object") return Object.values(value as Record<string, unknown>).some(jsonContainsQueryPlaceholder);
  return false;
}

function utf8ByteLength(value: string): number {
  return new TextEncoder().encode(value).length;
}

/** 与后端 `CustomSearchProvider::validate` 对齐的即时表单校验。 */
export function validateCustomProviderDraft(
  provider: CustomSearchProvider,
  existingIds: string[],
  editingId: string | null,
): CustomProviderValidationError | null {
  const p = normalizeCustomProvider(provider);
  if (!p.id.startsWith("custom:")) return { code: "id_prefix" };
  const suffix = p.id.slice("custom:".length);
  if (!suffix || suffix.length > MAX_CUSTOM_ID_SUFFIX || !/^[a-z0-9_-]+$/.test(suffix)) {
    return { code: "id_suffix" };
  }
  if (p.id !== editingId && existingIds.includes(p.id)) return { code: "id_duplicate" };
  const nameLength = [...p.name].length;
  if (nameLength < 1 || nameLength > 64) return { code: "name" };
  let parsedUrl: URL;
  try {
    parsedUrl = new URL(p.url);
  } catch {
    return { code: "url" };
  }
  if (!["http:", "https:"].includes(parsedUrl.protocol) || !parsedUrl.hostname) {
    return { code: "url" };
  }
  if (p.method === "GET" && !p.url.includes("{query}")) {
    return { code: "get_missing_query" };
  }
  if (p.auth_header) {
    if (!HEADER_NAME_RE.test(p.auth_header)) return { code: "header_invalid" };
    if (RESERVED_HEADERS.has(p.auth_header)) return { code: "header_reserved", header: p.auth_header };
  }
  if (p.auth_prefix.length > 32 || p.auth_prefix.includes("\r") || p.auth_prefix.includes("\n") || !printableAsciiRe.test(p.auth_prefix)) {
    return { code: "prefix_invalid" };
  }
  if (p.method === "POST") {
    if (!p.body_template) return { code: "post_body_empty" };
    if (utf8ByteLength(p.body_template) > 16 * 1024) return { code: "post_body_oversized" };
    let parsedBody: unknown;
    try {
      parsedBody = JSON.parse(p.body_template);
    } catch {
      return { code: "post_body_json" };
    }
    if (!parsedBody || typeof parsedBody !== "object" || Array.isArray(parsedBody)) {
      return { code: "post_body_object" };
    }
    if (!jsonContainsQueryPlaceholder(parsedBody)) {
      return { code: "post_body_missing_query" };
    }
  }
  if (!p.items_path || !p.items_path.startsWith("/")) return { code: "items_path" };
  if (!p.link_path || !p.link_path.startsWith("/")) return { code: "link_path" };
  if (p.title_path && !p.title_path.startsWith("/")) return { code: "title_path" };
  if (p.snippet_path && !p.snippet_path.startsWith("/")) return { code: "snippet_path" };
  return null;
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
  custom_providers?: CustomSearchProvider[];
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
  const input: {
    strategy: "multiple" | "single";
    enabled: string[];
    single_provider: string | null;
    keys?: Record<string, string>;
    clear_keys?: string[];
    custom_providers?: CustomSearchProvider[];
  } = {
    strategy: draft.strategy,
    enabled: [...draft.enabled],
    single_provider: draft.single_provider,
  };
  if (Object.keys(keys).length) input.keys = keys;
  if (draft.clear_keys.length) input.clear_keys = [...draft.clear_keys];
  if (draft.custom_providers !== undefined) input.custom_providers = [...draft.custom_providers];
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
