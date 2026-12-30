import { version as appVersion } from "../../package.json";
import type {
  AntigravityExecutorSettings,
  AntigravityExecutorSettingsUpdate,
  AntigravityExecutorStatus,
  CallDetail,
  ClaudeSettings,
  ClaudeStatus,
  ClaudeTakeover,
  CodexSettings,
  CodexStatus,
  CodexUiCacheStatus,
  CompactionSettings,
  CustomSearchProvider,
  CursorHarnessStatus,
  CursorMode,
  DesktopSettings,
  DevinExtensionReceipt,
  DevinHostReceipt,
  DevinHostStatus,
  DevinSettings,
  ExternalApiSettings,
  SearchStrategy,
  WebSearchProvider,
  WebSearchSettingsInput,
  WebSearchSettingsView,
  WebSearchTestResult,
  LlmCall,
  Model,
  ModelTokenPricing,
  PluginDescriptor,
  TokenPricingSettings,
  VisionSettings,
  Overview,
  OverviewTokenUsageBucket,
  ProxySettings,
  StatisticsStorage,
  TabSettings,
} from "../shared/api";
import { inferModelFamily } from "../shared/utils/modelFamily";

const API_ROOT = "/__byok-api__/api";
const DEMO_NOW = Date.now();

function demoUrlPreferences(): Pick<DesktopSettings, "theme" | "locale"> {
  const search = typeof window !== "undefined" ? window.location?.search ?? "" : "";
  const params = new URLSearchParams(search);
  const theme = params.get("theme");
  const locale = params.get("locale");
  return {
    theme: theme === "midnight" || theme === "default-dark" || theme === "default-light" ? theme : "default-dark",
    locale: locale === "zh-CN" || locale === "en-US" || locale === "ru-RU" ? locale : "zh-CN",
  };
}

const models: Model[] = [
  createModel({ hash: "mock-claude-sonnet", order: 1, name: "Claude Sonnet 4", type: "anthropic", url: "https://api.anthropic.com", modelId: "claude-sonnet-4-20250514" }),
  createModel({ hash: "mock-claude-opus", order: 2, name: "Claude Opus 4", type: "anthropic", url: "https://api.anthropic.com", modelId: "claude-opus-4-20250514" }),
  createModel({ hash: "mock-gpt", order: 3, name: "GPT-5.2", type: "openai", url: "https://api.openai.com", modelId: "gpt-5.2" }),
  createModel({ hash: "mock-o3", order: 4, name: "o3", type: "openai", url: "https://api.openai.com", modelId: "o3" }),
  createModel({ hash: "mock-deepseek-v3", order: 5, name: "DeepSeek V3.2", type: "openai", url: "https://api.deepseek.com", modelId: "deepseek-chat", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-deepseek-r1", order: 6, name: "DeepSeek R1", type: "openai", url: "https://api.deepseek.com", modelId: "deepseek-reasoner", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-gemini-pro", order: 7, name: "Gemini 2.5 Pro", type: "openai", url: "https://generativelanguage.googleapis.com", modelId: "gemini-2.5-pro", endpoint: "/v1beta/openai/chat/completions" }),
  createModel({ hash: "mock-gemini-flash", order: 8, name: "Gemini 2.5 Flash", type: "openai", url: "https://generativelanguage.googleapis.com", modelId: "gemini-2.5-flash", endpoint: "/v1beta/openai/chat/completions" }),
  createModel({ hash: "mock-qwen-max", order: 9, name: "Qwen3 Max", type: "openai", url: "https://dashscope.aliyuncs.com/compatible-mode", modelId: "qwen3-max", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-qwen-plus", order: 10, name: "Qwen Plus", type: "openai", url: "https://dashscope.aliyuncs.com/compatible-mode", modelId: "qwen-plus", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-kimi-k2", order: 11, name: "Kimi K2", type: "openai", url: "https://api.moonshot.cn", modelId: "kimi-k2-0711-preview", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-kimi-128k", order: 12, name: "Moonshot V1 128K", type: "openai", url: "https://api.moonshot.cn", modelId: "moonshot-v1-128k", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-glm-45", order: 13, name: "GLM-4.5", type: "openai", url: "https://open.bigmodel.cn", modelId: "glm-4.5", endpoint: "/api/paas/v4/chat/completions" }),
  createModel({ hash: "mock-glm-air", order: 14, name: "GLM-4.5-Air", type: "openai", url: "https://open.bigmodel.cn", modelId: "glm-4.5-air", endpoint: "/api/paas/v4/chat/completions" }),
  createModel({ hash: "mock-mistral-large", order: 15, name: "Mistral Large", type: "openai", url: "https://api.mistral.ai", modelId: "mistral-large-latest", endpoint: "/v1/chat/completions" }),
  createModel({ hash: "mock-mistral-small", order: 16, name: "Mistral Small", type: "openai", url: "https://api.mistral.ai", modelId: "mistral-small-latest", endpoint: "/v1/chat/completions" }),
];

let calls: LlmCall[] = Array.from({ length: 24 }, (_, index) => {
  const model = models[index % models.length];
  const failed = index === 7 || index === 19;
  return {
    call_kind: "provider_llm",
    client_source: "internal",
    route: "local_byok",
    call_id: `mock-call-${String(index + 1).padStart(3, "0")}`,
    run_id: `mock-run-${Math.floor(index / 3) + 1}`,
    conversation_id: `mock-conversation-${Math.floor(index / 4) + 1}`,
    provider_call_index: index + 1,
    model_hash: model.model_hash,
    provider_type: model.type,
    provider_url: model.base_url,
    request_type: model.type === "anthropic" ? "messages" : "responses",
    request_url: model.type === "anthropic" ? `${model.base_url}/v1/messages` : `${model.base_url}${model.openai_endpoint}`,
    model_id: model.model_id,
    display_name: model.display_name,
    reasoning_effort: index % 2 === 0 ? "high" : null,
    fast: index % 3 === 0,
    status: failed ? "failed" : "completed",
    finish_reason: failed ? null : "stop",
    created_at_ms: DEMO_NOW - index * 3 * 60_000,
    ttfb_ms: 210 + index * 13,
    ttfr_ms: 290 + index * 15,
    ttft_ms: 370 + index * 17,
    duration_ms: failed ? 812 : 1_420 + index * 71,
    input_tokens: 4_800 + index * 337,
    output_tokens: failed ? 0 : 820 + index * 43,
    total_tokens: failed ? 4_800 + index * 337 : 5_620 + index * 380,
    cache_read_tokens: 3_100 + index * 251,
    cache_write_tokens: 320 + index * 19,
    reasoning_tokens: index % 2 === 0 ? 420 + index * 11 : null,
    message_count: 14 + (index % 8),
    tool_count: 3 + (index % 5),
    http_status: failed ? 429 : 200,
    error_kind: failed ? "provider_rate_limit" : null,
    error_message: failed ? "Mock provider rate limit" : null,
    detailed: true,
    purpose: "chat",
    thinking_chars: index === 0 || index === 4 ? 640 : 0,
    effort_fallback_retries: index === 1 ? 1 : 0,
    thinking_degraded: index === 1 ? "adaptive_thinking_fallback,effort_fallback" : null,
    max_tokens_fallback: index === 4,
  };
});

let harnessStatus: CursorHarnessStatus = {
  platform: "macos",
  ca: "ready",
  mode: "mixed",
  configured_models: models.length,
  enabled_models: models.length,
  integration: "enabled",
  settings_applied: true,
  foreign_configuration: false,
  proxy_url: "http://127.0.0.1:54321",
  ca_install_command: null,
  account: { state: "official", email: "developer@example.com" },
  catalog: { last_success_ms: 1_700_000_000_000, last_failure_ms: null, last_failure: null },
};

let codexSettings: CodexSettings = { enabled: false, port: 43120, home: "", model_hashes: [], default_model_hash: null, mode: "local" };
let codexConfigured = false;
function codexStatus(): CodexStatus {
  return { enabled: codexSettings.enabled, listening: codexSettings.enabled, port: codexSettings.port,
    mode: codexSettings.mode,
    configured: codexConfigured, config_conflict: false, restorable: codexConfigured, conflicts: [],
    conflict_kind: "none", route_owned: codexConfigured, managed_conflicts: [], restore_preserved: [], managed_error: null,
    managed_scope: "local_system_only",
    chatgpt_signed_in: true,
    home: codexSettings.home || "~/.codex", calls: 0, last_error: null };
}

function codexUiCacheStatus(): CodexUiCacheStatus {
  return { state: "ready", cache_present: true, backup_present: true, codex_running: false };
}

let antigravityExecutorSettings: AntigravityExecutorSettings = {
  enabled: false,
  port: 43_122,
  model_id: "",
};
let antigravityExecutorHubRunning = false;
let antigravityExecutorResidual = false;
let antigravityExecutorRequests = 0;

function antigravityExecutorStatus(): AntigravityExecutorStatus {
  const listening = antigravityExecutorSettings.enabled
    && antigravityExecutorSettings.port >= 1024
    && Boolean(antigravityExecutorSettings.model_id);
  const model = models.find((item) => item.model_hash === antigravityExecutorSettings.model_id);
  return {
    enabled: antigravityExecutorSettings.enabled,
    listening,
    port: antigravityExecutorSettings.port,
    endpoint: listening ? `http://127.0.0.1:${antigravityExecutorSettings.port}` : null,
    model_id: antigravityExecutorSettings.model_id,
    model_display_name: model ? (model.display_name || model.model_id) : null,
    catalog_model_key: antigravityExecutorSettings.model_id ? "haxsd-exec/demo-executor" : null,
    hub_installed: true,
    hub_path: "Antigravity Hub (demo)",
    hub_running: antigravityExecutorHubRunning,
    has_residual_config: !antigravityExecutorSettings.enabled && antigravityExecutorResidual,
    catalog_fetches: listening ? 1 : 0,
    experiments_fetches: listening ? 1 : 0,
    executor_requests: antigravityExecutorRequests,
    last_error: null,
  };
}

let claudeSettings: ClaudeSettings = {
  enabled: true,
  port: 43_121,
  default_model_hash: models[0].model_hash,
  sonnet_model_hash: models[0].model_hash,
  opus_model_hash: models[1].model_hash,
  haiku_model_hash: models[3].model_hash,
};
let claudeTakeover: ClaudeTakeover = {
  desktop: {
    state: "ready",
    config_source: "local",
    profile_path: "~/Library/Application Support/Claude",
    backup_path: "",
    restorable: false,
    running: false,
    conflicts: [],
    guided: false,
  },
};
function claudeStatus(): ClaudeStatus {
  return {
    enabled: claudeSettings.enabled,
    listening: claudeSettings.enabled,
    port: claudeSettings.port,
    base_url: `http://127.0.0.1:${claudeSettings.port}`,
    token: "haxsd-demo-claude-token",
    models: new Set([claudeSettings.default_model_hash, claudeSettings.sonnet_model_hash, claudeSettings.opus_model_hash, claudeSettings.haiku_model_hash].filter(Boolean)).size,
    default_model_hash: claudeSettings.default_model_hash,
    calls: 0,
    last_error: null,
  };
}

let devinSettings: DevinSettings = {
  enabled: false,
  api_port: 43_110,
  inference_port: 43_111,
  local_api_port: 43_112,
  upstream_api_url: "https://server.codeium.com",
  bindings: [{
    model_uid: "demo-model",
    model_hash: models[0].model_hash,
    display_name: models[0].display_name,
    context_window_tokens: models[0].context_window_tokens,
    enabled: true,
  }],
  default_model_uid: "demo-model",
};

let devinHostStatus: DevinHostStatus | null = null;
let devinHostReceipt: DevinHostReceipt | null = null;
let devinExtensionReceipt: DevinExtensionReceipt | null = null;

const demoTokenPrice = {
  input_per_million: 3,
  output_per_million: 15,
  cache_read_per_million: 0.3,
};
const demoCurrency = { fixed: demoTokenPrice, peak: demoTokenPrice, off_peak: demoTokenPrice };
let pricingSettings: TokenPricingSettings = {
  models: Object.fromEntries(
    models.map((model) => [model.model_hash, { mode: "fixed", cny: demoCurrency, usd: demoCurrency }]),
  ),
};
let detailed = true;
let portSettings = { proxy_port: 0, service_port: 0 };
let desktopSettings: DesktopSettings = { silent_start: false, show_dock_icon: true, developer_mode: false, visible_harness_clients: null, ...demoUrlPreferences() };
let proxySettings: ProxySettings = {
  mode: "default",
  address: "",
  auth_enabled: false,
  username: "",
  has_password: false,
};
let tabSettings: TabSettings = { mode: "direct", address: "" };
let compactionSettings: CompactionSettings = {
  auto: true,
  summary_model_hash: "",
  summary_output_tokens: null,
  reserve_percent: null,
  retention_percent: null,
  max_retained_tokens: null,
};
let visionSettings: VisionSettings = { mode: "disabled" };
let externalApiSettings: ExternalApiSettings = { enabled: false, api_key: "" };

// 与 server/src/search/catalog.rs 的默认值保持一致（演示模式不连服务端，状态只在本页内存里）。
function demoWebSearchProviders(): WebSearchProvider[] {
  const row = (id: string, kind: string, requires_key: boolean, keyless_allowed: boolean, accepts_key: boolean, default_enabled: boolean): WebSearchProvider => ({
    id, name: id, kind, requires_key, keyless_allowed, accepts_key, key_configured: false, enabled: default_enabled, docs_url: "https://example.com", default_enabled, custom: false,
  });
  return [
    row("bing", "html", false, true, false, true),
    row("brave", "html", false, true, false, false),
    row("yahoo", "html", false, true, false, true),
    row("mojeek", "html", false, true, false, true),
    row("baidu", "html", false, true, false, false),
    row("duckduckgo_lite", "html", false, true, false, false),
    row("wikipedia", "json", false, true, false, true),
    row("github", "html", false, true, false, true),
    row("stackoverflow", "json", false, true, false, true),
    row("crates_io", "json", false, true, false, true),
    row("npm", "json", false, true, false, true),
    row("pypi", "html", false, true, false, true),
    row("arxiv", "html", false, true, false, true),
    row("deepseek", "api", true, false, true, false),
    row("tavily", "api", true, false, true, false),
    row("brave_api", "api", true, false, true, false),
    row("exa", "api", true, false, true, false),
    row("serper", "api", true, false, true, false),
    row("bocha", "api", true, false, true, false),
    row("zhipu", "api", true, false, true, false),
    row("firecrawl", "api", true, false, true, false),
  ];
}
let demoWebSearchKeys = new Set<string>();
const demoWebSearchBase = demoWebSearchProviders();
let webSearchSettings: WebSearchSettingsView = {
  strategy: "multiple",
  enabled: demoWebSearchBase.filter(p => p.default_enabled).map(p => p.id),
  single_provider: null,
  providers: demoWebSearchBase,
  custom_providers: [],
};
function demoWebSearchView(): WebSearchSettingsView {
  const customRows: WebSearchProvider[] = webSearchSettings.custom_providers.map(provider => {
    const acceptsKey = provider.auth_header.trim().length > 0;
    return {
      id: provider.id,
      name: provider.name,
      kind: "api",
      requires_key: acceptsKey,
      keyless_allowed: !acceptsKey,
      accepts_key: acceptsKey,
      key_configured: acceptsKey && demoWebSearchKeys.has(provider.id),
      enabled: webSearchSettings.enabled.includes(provider.id),
      docs_url: provider.url,
      default_enabled: false,
      custom: true,
    };
  });
  return {
    ...webSearchSettings,
    providers: [
      ...demoWebSearchBase.map(p => ({ ...p, key_configured: demoWebSearchKeys.has(p.id), enabled: webSearchSettings.enabled.includes(p.id) })),
      ...customRows,
    ],
    custom_providers: webSearchSettings.custom_providers.map(provider => ({ ...provider })),
  };
}
// 演示数据：数据库文件大，但大头是已删除数据留下的空闲页；有效数据、调用明细、对话内容、
// 抓取缓存与大工具结果各自单列，正好演示每项该用哪个动作。
// `conversation_retention_days` 与真实服务端的回收常量一致（见 server/src/store/retention.rs）。
let storage: StatisticsStorage = {
  database_bytes: 1_212_334_080,
  database_used_bytes: 139_580_416,
  database_free_bytes: 1_072_753_664,
  wal_bytes: 4_235_392,
  call_record_bytes: 39_014_400,
  call_detail_bytes: 2_004_480,
  observability_bytes: 41_018_880,
  call_detail_retention_days: 3,
  conversation_bytes: 44_040_192,
  message_count: 922,
  blob_count: 183,
  // 落盘的大工具结果与压缩历史：与库内观测数据分开报，按服务端的 7 天保留期惰性清理。
  artifact_bytes: 41_943_040,
  artifact_retention_days: 7,
  call_count: calls.length,
  trace_count: calls.length,
  conversation_retention_days: 1,
  web_cache_bytes: 8_912_896,
  web_cache_files: 412,
  log_bytes: 154_397_136,
  log_files: 43,
  plugin_bytes: 99_792_345,
  plugin_files: 81,
  incremental_vacuum_enabled: false,
  compaction_requested: false,
  compacting: false,
  compaction_failed: false,
};

const demoPlugins: PluginDescriptor[] = [{
  id: "dev.cursorbyok.plugins.orchestrator-plus",
  name: "Orchestrator++",
  version: "0.3.0",
  author: "haxsd-byok",
  icon: `data:image/svg+xml;utf8,${encodeURIComponent('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="8" fill="#171717"/><path d="M16 6l8 4.6v9.2L16 24.4l-8-4.6v-9.2L16 6z" fill="none" stroke="#60a5fa" stroke-width="2"/><path d="M16 11v10M12.5 13l7 6M19.5 13l-7 6" stroke="#60a5fa" stroke-width="1.8" stroke-linecap="round"/></svg>')}`,
  providers: [],
  resources: [],
  integrations: [{
    id: "antigravity",
    displayName: {
      "en-US": "Antigravity Executor Model",
      "zh-CN": "Antigravity 自定义执行模型",
      "ru-RU": "Пользовательская модель исполнителя Antigravity",
    },
    description: {
      "en-US": "Replace only the Executor Model in Antigravity Orchestrator mode with one model from your haxsd byok library, without changing the main model list or orchestrators.",
      "zh-CN": "在 Antigravity Orchestrator 模式下仅替换执行模型（Executor Model），复用 haxsd byok 已配置模型，不改动主模型列表与 Orchestrator 规划模型。",
      "ru-RU": "Заменяет только модель исполнителя в режиме Orchestrator Antigravity одной моделью из библиотеки haxsd byok без изменения основного списка моделей и оркестраторов.",
    },
    actions: [{
      id: "status",
      displayName: {
        "en-US": "Read status",
        "zh-CN": "读取状态",
        "ru-RU": "Прочитать состояние",
      },
      description: null,
      destructive: false,
    }],
  }],
}];

export function installDemoApi() {
  desktopSettings = { ...desktopSettings, ...demoUrlPreferences() };
  const nativeFetch = window.fetch.bind(window);

  window.fetch = async (input, init) => {
    const requestUrl = input instanceof Request ? input.url : input instanceof URL ? input.href : input;
    const url = new URL(requestUrl, window.location.href);
    if (!url.pathname.startsWith(API_ROOT)) return nativeFetch(input, init);

    const path = url.pathname.slice(API_ROOT.length) || "/";
    const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
    const body = await readBody(input, init);

    if (path === "/app-info") return json({ version: appVersion, executable_path: "D:\\haxsd-byok\\haxsd-byok-desktop.exe", data_dir: "C:\\Users\\demo\\.haxsd-byok", portable: false });
    if (path === "/models" && method === "GET") return json(models);
    if (path === "/models" && method === "POST") return json(models);
    if (path === "/models/order") return json(models);
    if (path === "/models/discover") return json({ models: models.map((model) => model.model_id) });
    // 复制模型由服务端连凭据一起做；mock 里返回一份模型即可，与 update 的处理一致。
    if (/^\/models\/[^/]+\/duplicate$/.test(path)) return json(models[0]);
    if (path === "/models/import-v0049" && method === "GET") {
      return json({ source: "demo", total: 0, new_models: 0, existing_models: 0, models: [] });
    }
    if (path === "/models/import-v0049") return json({ imported: 0, skipped: 0, total: 0 });
    if (/^\/models\/[^/]+\/test\/[^/]+$/.test(path) && method === "POST") {
      return json({ duration_ms: 1_284, first_valid_response_ms: 418, output_tokens: 42, tokens_per_second: 38.6, tokens_estimated: false, output: "Mock connectivity test passed." });
    }
    if (/^\/models\/[^/]+\/probe\/[^/]+$/.test(path) && method === "POST") {
      const modelHash = decodeURIComponent(path.split("/")[2] ?? "");
      const model = models.find((item) => item.model_hash === modelHash) ?? models[0];
      const isAnthropic = model.type === "anthropic";
      const effectiveMaxOutput = isAnthropic
        ? (model.anthropic_max_tokens ?? 64_000)
        : (model.max_completion_tokens ?? 64_000);
      return json({
        model_hash: model.model_hash,
        model_id: model.model_id,
        provider_type: isAnthropic ? "anthropic" : (model.openai_endpoint === "/v1/responses" ? "openai-responses" : "openai-chat"),
        duration_ms: 2_140,
        effective_max_output_tokens: effectiveMaxOutput,
        max_output_fallback: false,
        checks: [
          {
            id: "output_limit",
            status: "pass",
            summary: `生效输出上限 ${effectiveMaxOutput}`,
            code: isAnthropic ? "anthropic_output_limit_pass" : "output_limit_configured",
            meta: { tokens: effectiveMaxOutput },
            detail: null,
            duration_ms: 0,
          },
          {
            id: "thinking",
            status: "pass",
            summary: "已观测到思考输出",
            code: "thinking_observed",
            meta: { thinking_chars: 186, reasoning_tokens: 0 },
            detail: "观测到 thinking_chars=186",
            duration_ms: 820,
          },
          {
            id: "tools",
            status: "pass",
            summary: "成功并行生成两个合法工具调用",
            code: "tools_parallel_pass",
            meta: { tools: ["get_weather", "get_time"] },
            detail: "tools=get_weather,get_time",
            duration_ms: 910,
          },
          {
            id: "cache",
            status: "pass",
            summary: "第 2 轮命中提示缓存（cache_read_tokens=2048）",
            code: "cache_hit",
            meta: { cache_read_tokens: 2048, cache_write_tokens: 0 },
            detail: "cache_read_tokens=2048; cache_write_tokens=0",
            duration_ms: 410,
          },
        ],
      });
    }
    if (/^\/models\/[^/]+\/test\/[^/]+$/.test(path) || /^\/models\/[^/]+$/.test(path)) {
      return method === "DELETE" ? empty() : json(models[0]);
    }
    if (path === "/overview") return json(createOverview(url.searchParams));
    if (path === "/llm-calls") return json(calls);
    if (path === "/llm-calls/page") return json(createCallPage(url.searchParams));
    if (path.startsWith("/llm-calls/")) return json(createCallDetail(path.slice("/llm-calls/".length)));
    if (path === "/harness/cursor/status") return json(harnessStatus);
    if (path === "/harness/cursor/ca/initialize") return json(harnessStatus);
    if (path === "/harness/cursor/mode") {
      const mode = ((body as { mode?: unknown } | null)?.mode ?? "official") as CursorMode;
      const takesOver = mode !== "official";
      harnessStatus = {
        ...harnessStatus,
        mode,
        integration: takesOver ? "enabled" : "disabled",
        settings_applied: takesOver,
        proxy_url: takesOver ? "http://127.0.0.1:54321" : null,
        account: mode === "local"
          ? { state: "local", email: "cursor@ai.com" }
          : { state: "official", email: "developer@example.com" },
      };
      return json(harnessStatus);
    }
    if (path === "/codex/status") return json(codexStatus());
    if (path === "/codex/ui-cache") return json(codexUiCacheStatus());
    if (path === "/codex/ui-cache/repair" && method === "POST") return json(codexUiCacheStatus());
    if (path === "/codex/settings" && method === "GET") return json(codexSettings);
    if (path === "/codex/settings" && method === "PUT") {
      // 原句、前缀与状态码都照抄服务端（server/src/error.rs:12 的 `configuration error: {0}` +
      // gateway.rs:201；`Error::Config` → 400 `invalid_argument`），这样演示里的失败提示也能命中
      // harnessErrorText 的映射。
      const next = body as CodexSettings;
      const onlyModelsChanged = next.enabled === codexSettings.enabled
        && next.port === codexSettings.port
        && next.home === codexSettings.home
        && next.default_model_hash === codexSettings.default_model_hash;
      if (codexConfigured && !onlyModelsChanged) {
        return json(errorBody(400, "configuration error: restore the applied Codex configuration before changing gateway settings"), 400);
      }
      codexSettings = next;
      return json(codexSettings);
    }
    if (path === "/codex/apply" && method === "POST") {
      // 服务端 apply 的两个前置条件各有一句原话（gateway.rs:258-262 / :277-281），不能合并成
      // 一句自造的"Enable Codex and select a model first"：既不像产品文案，也认不出是哪一条。
      if (!codexSettings.enabled) return json(errorBody(400, "configuration error: enable the Codex gateway before applying configuration"), 400);
      if (!codexSettings.default_model_hash) return json(errorBody(400, "configuration error: select a default Codex model"), 400);
      codexConfigured = true;
      return json(codexStatus());
    }
    if (path === "/codex/restore" && method === "POST") { codexConfigured = false; return json(codexStatus()); }
    if (path === "/claude/settings" && method === "GET") return json(claudeSettings);
    if (path === "/claude/settings" && method === "PUT") {
      claudeSettings = body as ClaudeSettings;
      return json(claudeSettings);
    }
    if (path === "/claude/status") return json(claudeStatus());
    if (path === "/claude/token/rotate" && method === "POST") {
      return json({ token: claudeStatus().token });
    }
    if (path === "/claude/takeover") return json(claudeTakeover);
    if (path === "/claude/takeover/desktop" && method === "PUT") {
      const action = (body as { action?: string } | null)?.action ?? "apply";
      claudeTakeover = {
        ...claudeTakeover,
        desktop: {
          ...claudeTakeover.desktop,
          state: action === "apply" ? "applied" : "ready",
          backup_path: action === "apply" ? "~/Library/Application Support/Claude/config.json.haxsd-byok.bak" : "",
          restorable: action === "apply",
          conflicts: [],
        },
      };
      return json(claudeTakeover.desktop);
    }
    if (path === "/devin/settings" && method === "GET") return json(devinSettings);
    if (path === "/devin/settings") {
      devinSettings = body as DevinSettings;
      return json(devinSettings);
    }
    // 演示里也要有这几条：缺了它们，演示页面会在顶栏弹一条红色「部分数据刷新失败」，
    // 并在 Devin / 插件页显示"未处理的端点"，看起来像产品坏了。
    if (path === "/devin/status") return json({
      enabled: devinSettings.enabled,
      listening: devinSettings.enabled,
      ready: devinSettings.enabled,
      bound_ports: devinSettings.enabled ? {
        api: devinSettings.api_port,
        inference: devinSettings.inference_port,
        local_api: devinSettings.local_api_port,
      } : null,
      calls: 0,
      last_call_success: null,
      last_call_at_ms: null,
    });
    if (path === "/harness/devin/model-uids") {
      return json({
        path: "/demo/resources/app/extensions/windsurf/extension.js",
        choices: [
          { name: "SWE-1.6 Slow", uid: "swe-1-6-slow" },
          { name: "SWE-1.5", uid: "swe-1-5" },
          { name: "Claude Sonnet 4", uid: "claude-sonnet-4" },
          { name: "GPT-5.1", uid: "gpt-5-1" },
        ],
      });
    }
    if (path === "/antigravity-executor/settings" && method === "GET") return json(antigravityExecutorSettings);
    if (path === "/antigravity-executor/settings" && method === "PUT") {
      const next = body as Partial<AntigravityExecutorSettingsUpdate> | null;
      const enabled = Boolean(next?.enabled);
      const port = typeof next?.port === "number" ? next.port : antigravityExecutorSettings.port;
      const modelId = typeof next?.model_id === "string" ? next.model_id.trim() : "";
      if (!Number.isInteger(port) || port < 1024 || port > 65535) {
        return json(errorBody(400, "configuration error: local gateway port must be between 1024 and 65535"), 400);
      }
      if (enabled && !modelId) {
        return json(errorBody(400, "configuration error: select an executor model before enabling Orchestrator++"), 400);
      }
      antigravityExecutorSettings = { enabled, port, model_id: modelId };
      if (enabled) {
        if (next?.restart_hub) antigravityExecutorHubRunning = true;
        antigravityExecutorResidual = true;
        antigravityExecutorRequests = 0;
      } else {
        antigravityExecutorResidual = false;
        if (next?.restart_hub) antigravityExecutorHubRunning = true;
      }
      return json(antigravityExecutorStatus());
    }
    if (path === "/antigravity-executor/status" && method === "GET") return json(antigravityExecutorStatus());
    if (path === "/antigravity-executor/launch" && method === "POST") {
      antigravityExecutorHubRunning = true;
      return json(antigravityExecutorStatus());
    }
    if (path === "/antigravity-executor/cleanup" && method === "POST") {
      antigravityExecutorResidual = false;
      return json(antigravityExecutorStatus());
    }
    if (path === "/plugins/runtime") {
      return json({ state: "ready", version: "0.1.0-demo", target: null, phase: null, downloaded_bytes: 0, total_bytes: null, error: null });
    }
    if (path === "/plugins") return json(demoPlugins);
    if (path === "/settings/commit" && method === "GET") {
      return json({ model_id: "", prompt: "", default_prompt: "Write a commit message for the staged changes." });
    }
    if (path === "/settings/commit") {
      const next = body as { model_id?: string; prompt?: string } | null;
      return json({
        model_id: next?.model_id ?? "",
        prompt: next?.prompt ?? "",
        default_prompt: "Write a commit message for the staged changes.",
      });
    }
    if (path === "/settings/compaction" && method === "GET") return json(compactionSettings);
    if (path === "/settings/compaction" && method === "PUT") {
      compactionSettings = body as CompactionSettings;
      return json(compactionSettings);
    }
    if (path === "/settings/vision" && method === "GET") return json(visionSettings);
    if (path === "/settings/vision" && method === "PUT") {
      visionSettings = body as VisionSettings;
      return json(visionSettings);
    }
    if (path === "/settings/web-search" && method === "GET") return json(demoWebSearchView());
    if (path === "/settings/web-search" && method === "PUT") {
      const next = (body ?? {}) as WebSearchSettingsInput;
      for (const id of next.clear_keys ?? []) demoWebSearchKeys.delete(id);
      for (const [id, key] of Object.entries(next.keys ?? {})) {
        if (key.trim()) demoWebSearchKeys.add(id);
      }
      const current = demoWebSearchView();
      const nextCustom: CustomSearchProvider[] = next.custom_providers !== undefined
        ? next.custom_providers.map(provider => ({ ...provider }))
        : current.custom_providers;
      const customIds = new Set(nextCustom.map(provider => provider.id));
      for (const id of [...demoWebSearchKeys]) {
        if (id.startsWith("custom:") && !customIds.has(id)) demoWebSearchKeys.delete(id);
      }
      const enabled = new Set(next.enabled ?? []);
      const allowedIds = new Set([
        ...demoWebSearchBase.map(p => p.id),
        ...nextCustom.map(p => p.id),
      ]);
      webSearchSettings = {
        strategy: (next.strategy ?? "multiple") as SearchStrategy,
        enabled: [...allowedIds].filter(id => enabled.has(id)),
        single_provider: next.single_provider ?? null,
        providers: current.providers,
        custom_providers: nextCustom,
      };
      return json(demoWebSearchView());
    }
    if (path === "/settings/web-search/test" && method === "POST") {
      const next = (body ?? {}) as { id?: string; key?: string; custom_provider?: CustomSearchProvider };
      if (next.custom_provider) {
        const needsKey = next.custom_provider.auth_header.trim().length > 0;
        const hasKey = Boolean(next.key?.trim()) || demoWebSearchKeys.has(next.custom_provider.id ?? next.id ?? "");
        const result: WebSearchTestResult = needsKey && !hasKey
          ? { ok: false, hits: 0, duration_ms: 12, first_title: null, error: "demo: 缺少 API Key" }
          : { ok: true, hits: 3, duration_ms: 128, first_title: "Demo custom search result", error: null };
        return json(result);
      }
      const provider = demoWebSearchView().providers.find(p => p.id === next.id);
      const result: WebSearchTestResult = !provider || provider.requires_key && !provider.key_configured && !next.key
        ? { ok: false, hits: 0, duration_ms: 12, first_title: null, error: "demo: 缺少 API Key" }
        : { ok: true, hits: 3, duration_ms: 128, first_title: "Demo search result", error: null };
      return json(result);
    }
    if (path === "/settings/external-api" && method === "GET") return json(externalApiSettings);
    if (path === "/settings/external-api" && method === "PUT") {
      externalApiSettings = body as ExternalApiSettings;
      return json(externalApiSettings);
    }
    if (path === "/harness/devin/host/status" && method === "GET") {
      const hostPath = url.searchParams.get("path") || "C:\\Users\\demo\\AppData\\Roaming\\Devin\\User\\settings.json";
      const configured = Boolean(devinHostReceipt);
      const extensionPath = "D:\\devin\\Devin\\resources\\app\\extensions\\windsurf\\dist\\extension.js";
      const extensionPatched = Boolean(devinExtensionReceipt);
      devinHostStatus ??= {
        path: hostPath,
        compatible: true,
        unconfigured: !configured,
        configured,
        parts: { api: configured, inference: configured },
        ports: devinHostReceipt?.ports ?? null,
        backup_path: `${hostPath}.devin-router.backup`,
        backup_available: configured,
        current_sha256: devinHostReceipt?.patched_sha256 ?? "demo-clean",
        backup_sha256: devinHostReceipt?.original_sha256 ?? null,
        restore_receipt: devinHostReceipt,
        extension: {
          path: extensionPath,
          version: "3.11.216",
          compatible: true,
          clean: !extensionPatched,
          patched: extensionPatched,
          backup_path: `${extensionPath}.devin-router-gate.backup`,
          backup_available: extensionPatched,
          current_sha256: devinExtensionReceipt?.patched_sha256 ?? "demo-extension-clean",
          backup_sha256: devinExtensionReceipt?.original_sha256 ?? null,
          restore_receipt: devinExtensionReceipt,
          message: "",
        },
        message: "",
      };
      return json({
        ...devinHostStatus,
        path: hostPath,
        unconfigured: !configured,
        configured,
        ports: devinHostReceipt?.ports ?? null,
        restore_receipt: devinHostReceipt,
        extension: {
          ...devinHostStatus.extension,
          clean: !extensionPatched,
          patched: extensionPatched,
          backup_available: extensionPatched,
          current_sha256: devinExtensionReceipt?.patched_sha256 ?? "demo-extension-clean",
          backup_sha256: devinExtensionReceipt?.original_sha256 ?? null,
          restore_receipt: devinExtensionReceipt,
        },
      });
    }
    if (path === "/harness/devin/host/apply" && method === "POST") {
      const hostPath = (body as { path?: string } | null)?.path || "C:\\Users\\demo\\AppData\\Roaming\\Devin\\User\\settings.json";
      devinHostReceipt = { path: hostPath, backup_path: `${hostPath}.devin-router.backup`, original_sha256: "demo-original", patched_sha256: "demo-patched", ports: { api_port: devinSettings.api_port, inference_port: devinSettings.inference_port } };
      const extensionPath = "D:\\devin\\Devin\\resources\\app\\extensions\\windsurf\\dist\\extension.js";
      devinExtensionReceipt = {
        path: extensionPath,
        backup_path: `${extensionPath}.devin-router-gate.backup`,
        version: "3.11.216",
        original_sha256: "demo-extension-original",
        patched_sha256: "demo-extension-patched",
      };
      devinHostStatus = null;
      return json({ settings: devinHostReceipt, extension: devinExtensionReceipt });
    }
    if (path === "/harness/devin/host/repair" && method === "POST") {
      if (!devinHostReceipt) return json(errorBody(400, "Devin settings are not configured"), 400);
      const extensionPath = "D:\\devin\\Devin\\resources\\app\\extensions\\windsurf\\dist\\extension.js";
      devinExtensionReceipt = {
        path: extensionPath,
        backup_path: `${extensionPath}.devin-router-gate.backup`,
        version: "3.11.216",
        original_sha256: "demo-extension-clean",
        patched_sha256: "demo-extension-patched",
      };
      devinHostStatus = null;
      return json({
        path: devinHostReceipt.path,
        compatible: true,
        unconfigured: false,
        configured: true,
        parts: { api: true, inference: true },
        ports: devinHostReceipt.ports,
        backup_path: devinHostReceipt.backup_path,
        backup_available: true,
        current_sha256: devinHostReceipt.patched_sha256,
        backup_sha256: devinHostReceipt.original_sha256,
        restore_receipt: devinHostReceipt,
        extension: {
          path: extensionPath,
          version: "3.11.216",
          compatible: true,
          clean: false,
          patched: true,
          backup_path: `${extensionPath}.devin-router-gate.backup`,
          backup_available: true,
          current_sha256: "demo-extension-patched",
          backup_sha256: "demo-extension-clean",
          restore_receipt: devinExtensionReceipt,
          message: "",
        },
        message: "",
      });
    }
    if (path === "/harness/devin/host/restore" && method === "POST") {
      if (!devinHostReceipt || (body as { path?: string } | null)?.path !== devinHostReceipt.path) {
        return json(errorBody(400, "no usable Devin host restore receipt"), 400);
      }
      devinHostReceipt = null;
      devinExtensionReceipt = null;
      devinHostStatus = null;
      return json({ restored: true });
    }
    if (path === "/settings/pricing" && method === "GET") return json(pricingSettings);
    if (path.startsWith("/settings/pricing/")) {
      const modelHash = decodeURIComponent(path.slice("/settings/pricing/".length));
      if (method === "PUT") pricingSettings.models[modelHash] = body as ModelTokenPricing;
      else if (method === "DELETE") delete pricingSettings.models[modelHash];
      else return json(errorBody(405, "Unsupported pricing method"), 405);
      return json(pricingSettings);
    }
    if (path === "/settings/observability" && method === "GET") return json({ detailed });
    if (path === "/settings/observability") {
      detailed = Boolean((body as { detailed?: unknown } | null)?.detailed);
      return json({ detailed });
    }
    if (path === "/settings/ports" && method === "GET") return json(portSettings);
    if (path === "/settings/ports") {
      portSettings = body as typeof portSettings;
      return json(portSettings);
    }
    if (path === "/settings/storage/statistics" && method === "GET") return json(storage);
    if (path === "/settings/storage/statistics") {
      const scope = (body as { scope?: string } | null)?.scope ?? "details";
      // 清理不会缩小数据库文件（SQLite 复用释放页），演示里也照这个事实来。抓取缓存是文件系统
      // 里的东西，只有 web_cache 作用域清它——两者分开，与真实服务端一致。
      if (scope === "web_cache") {
        storage = { ...storage, web_cache_bytes: 0, web_cache_files: 0 };
      } else if (scope === "calls") {
        calls = [];
        storage = {
          ...storage,
          call_record_bytes: 0,
          call_detail_bytes: 0,
          observability_bytes: 0,
          call_count: 0,
          trace_count: 0,
          database_used_bytes: Math.max(0, storage.database_used_bytes - storage.observability_bytes),
          database_free_bytes: storage.database_free_bytes + storage.observability_bytes,
        };
      } else {
        const released = storage.call_detail_bytes;
        storage = {
          ...storage,
          call_detail_bytes: 0,
          observability_bytes: storage.call_record_bytes,
          database_used_bytes: Math.max(0, storage.database_used_bytes - released),
          database_free_bytes: storage.database_free_bytes + released,
        };
      }
      return json(storage);
    }
    if (path === "/settings/storage/compact" && method === "POST") {
      storage = {
        ...storage,
        database_bytes: storage.database_used_bytes,
        database_free_bytes: 0,
        incremental_vacuum_enabled: true,
        compaction_failed: false,
      };
      return json(storage);
    }
    if (path === "/settings/proxy" && method === "GET") return json(proxySettings);
    if (path === "/settings/proxy") {
      const next = body as Partial<ProxySettings>;
      proxySettings = { ...proxySettings, ...next, has_password: Boolean(next.has_password) };
      return json(proxySettings);
    }
    if (path === "/settings/outbound") return json({ system_proxy_bypassed: false });
    if (path === "/settings/tab" && method === "GET") return json(tabSettings);
    if (path === "/settings/tab") {
      tabSettings = body as TabSettings;
      return json(tabSettings);
    }
    if (path === "/settings/desktop" && method === "GET") return json(desktopSettings);
    // 与真实服务端一致：请求只带改动的字段，合并后回整份设置。
    if (path === "/settings/desktop") {
      desktopSettings = { ...desktopSettings, ...(body as Partial<DesktopSettings>) };
      return json(desktopSettings);
    }
    if (path === "/desktop/open-external-url") {
      const target = (body as { url?: string } | null)?.url;
      if (target) {
        const next = new URL(target, window.location.href);
        if (next.origin === window.location.origin && next.hash) window.location.hash = next.hash;
      }
      return empty();
    }
    if (path === "/app/prepare-update-exit" && method === "POST") return empty();
    if (path.endsWith("/dismissals")) return empty();

    return json(errorBody(404, `Unhandled demo endpoint: ${method} ${path}`), 404);
  };
}

function createModel({ hash, order, name, type, url, modelId, endpoint = "/v1/responses" }: {
  hash: string;
  order: number;
  name: string;
  type: Model["type"];
  url: string;
  modelId: string;
  endpoint?: string;
}): Model {
  return {
    model_hash: hash,
    sort_order: order,
    display_name: name,
    group_name: null,
    type,
    model_family: inferModelFamily(modelId, url),
    base_url: url,
    use_full_url: false,
    api_key_configured: true,
    tooltip_data: `${name} Mock 通道`,
    model_id: modelId,
    reasoning_effort: type === "openai" ? "high" : null,
    openai_endpoint: type === "openai" ? endpoint : "",
    openai_extra_params_enabled: false,
    openai_extra_params: {},
    custom_headers_enabled: false,
    custom_headers: {},
    anthropic_extra_params_enabled: false,
    anthropic_extra_params: {},
    context_window_tokens: 200_000,
    max_completion_tokens: type === "openai" ? 32_000 : null,
    anthropic_max_tokens: type === "anthropic" ? 32_000 : null,
    anthropic_thinking_effort: type === "anthropic" ? "high" : null,
    thinking_budget_tokens: null,
    supports_images: true,
    created_at_ms: DEMO_NOW - order * 86_400_000,
    updated_at_ms: DEMO_NOW,
  };
}

function createOverview(params: URLSearchParams): Overview {
  const start = Number(params.get("start_ms"));
  const end = Number(params.get("end_ms"));
  const duration = Number.isFinite(start) && Number.isFinite(end) && end > start ? end - start : 365 * 86_400_000;
  const granularity = duration <= 2 * 60 * 60_000 ? "minute" : duration <= 2 * 86_400_000 ? "hour" : "day";
  const step = granularity === "minute" ? 60_000 : granularity === "hour" ? 3_600_000 : 86_400_000;
  const count = granularity === "minute" ? Math.min(60, Math.max(10, Math.ceil(duration / step))) : granularity === "hour" ? Math.min(24, Math.max(8, Math.ceil(duration / step))) : Math.min(365, Math.max(7, Math.ceil(duration / step)));
  const series = createSeries(count, step, Number.isFinite(end) && end > 0 ? end : Date.now());
  const totals = series.reduce((sum, bucket) => ({
    input: sum.input + bucket.input_tokens,
    cacheRead: sum.cacheRead + bucket.cache_read_tokens,
    cacheWrite: sum.cacheWrite + bucket.cache_write_tokens,
    output: sum.output + bucket.output_tokens,
  }), { input: 0, cacheRead: 0, cacheWrite: 0, output: 0 });
  const llmCalls = Math.max(12, Math.round(count * 5.4));

  return {
    metrics: {
      llm_calls: llmCalls,
      successful_calls: llmCalls - Math.max(1, Math.floor(llmCalls * 0.008)),
      failed_calls: Math.max(1, Math.floor(llmCalls * 0.008)),
      token_usage: totals.input + totals.cacheRead + totals.cacheWrite + totals.output,
      prompt_tokens: totals.input + totals.cacheRead + totals.cacheWrite,
      input_tokens: totals.input,
      cache_read_tokens: totals.cacheRead,
      cache_write_tokens: totals.cacheWrite,
      output_tokens: totals.output,
    },
    token_usage_granularity: granularity,
    token_usage_series: series,
  };
}

function createSeries(count: number, step: number, end: number): OverviewTokenUsageBucket[] {
  return Array.from({ length: count }, (_, index) => {
    const wave = 0.72 + ((index * 17) % 31) / 50;
    const input = Math.round(800 * wave);
    const read = Math.round(79_200 * wave);
    const write = Math.round(7_500 * wave);
    const output = Math.round(12_500 * wave);
    const usedModels = [models[4], models[2]];
    const first = { input: Math.round(input * 0.7), read: Math.round(read * 0.7), write: Math.round(write * 0.7), output: Math.round(output * 0.7) };
    return {
      bucket_start_ms: end - (count - index) * step,
      input_tokens: input,
      cache_read_tokens: read,
      cache_write_tokens: write,
      output_tokens: output,
      models: usedModels.map((model, part) => ({
        model_hash: model.model_hash,
        model_id: model.model_id,
        display_name: model.display_name,
        llm_calls: 3,
        input_tokens: part === 0 ? first.input : input - first.input,
        cache_read_tokens: part === 0 ? first.read : read - first.read,
        cache_write_tokens: part === 0 ? first.write : write - first.write,
        output_tokens: part === 0 ? first.output : output - first.output,
      })),
    };
  });
}

function createCallDetail(id: string): CallDetail {
  const call = calls.find((item) => item.call_id === decodeURIComponent(id)) ?? calls[0];
  return {
    call,
    request: {
      headers: { authorization: "Bearer sk-demo-••••", "content-type": "application/json" },
      body: { model: call.model_id, stream: true, messages: [{ role: "user", content: "Mock Agent request" }] },
      byte_count: 8_426,
    },
    response_chunks: [
      { seq: 1, received_offset_ms: 418, data: "event: response.created", byte_count: 128 },
      { seq: 2, received_offset_ms: 512, data: "event: response.output_text.delta", byte_count: 256 },
    ],
    cursor_trace: null,
    compaction: null,
  };
}

/** 演示里的服务端分页：筛选口径与后端一致，统计覆盖全匹配集而不是当页。 */
function createCallPage(params: URLSearchParams) {
  const limit = clampInt(params.get("limit"), 50, 1, 200);
  const offset = clampInt(params.get("offset"), 0, 0, Number.MAX_SAFE_INTEGER);
  const client = params.get("client");
  const status = params.get("status");
  const route = params.get("route");
  const model = params.get("model");
  const from = params.get("from_ms");
  const to = params.get("to_ms");
  const term = params.get("q")?.trim().toLowerCase() || "";
  const degradedOnly = params.get("degraded_only") === "true";

  const matchesStatus = (call: LlmCall) => status === "completed" ? call.status === "completed"
    : status === "failed" ? call.status === "failed" || call.status === "error"
    : status === "other" ? call.status !== "completed" && call.status !== "failed" && call.status !== "error"
    : true;

  const isDegraded = (call: LlmCall) => call.route === "local_byok" && (
    Boolean(call.thinking_degraded?.trim())
    || (call.effort_fallback_retries ?? 0) > 0
    || Boolean(call.max_tokens_fallback)
  );

  const base = calls.filter((call) => {
    if (client && call.client_source !== client) return false;
    if (!matchesStatus(call)) return false;
    if (route === "byok" && call.route !== "local_byok") return false;
    if (route === "official" && call.route !== "cursor_official") return false;
    if (degradedOnly && !isDegraded(call)) return false;
    if (from && call.created_at_ms < Number(from)) return false;
    if (to && call.created_at_ms > Number(to)) return false;
    if (term && ![call.display_name, call.model_id, call.call_id, call.conversation_id, call.status]
      .some((field) => String(field ?? "").toLowerCase().includes(term))) return false;
    return true;
  });
  // 模型下拉完全不受筛选影响（与后端一致）：下拉跟着筛选走时，选中值一旦不在其中就会被前端静默改回「全部」。
  const modelOptions = [...new Map(calls.map((call) => [call.model_hash ?? call.model_id, call.display_name || call.model_id])).entries()]
    .map(([value, label]) => ({ value, label }));
  const matched = model ? base.filter((call) => (call.model_hash ?? call.model_id) === model) : base;
  const durations = matched.map((call) => call.duration_ms).filter((value): value is number => value !== null);
  const ttfb = matched.map((call) => call.ttfb_ms).filter((value): value is number => value !== null);
  const average = (values: number[]) => values.length > 0 ? values.reduce((sum, value) => sum + value, 0) / values.length : null;

  return {
    items: matched.slice(offset, offset + limit),
    total: matched.length,
    limit,
    offset,
    summary: {
      calls: matched.length,
      completed: matched.filter((call) => call.status === "completed").length,
      average_duration_ms: average(durations),
      average_ttfb_ms: average(ttfb),
      total_tokens: matched.reduce((sum, call) => sum + (call.total_tokens ?? 0), 0),
    },
    models: modelOptions,
  };
}

function clampInt(raw: string | null, fallback: number, min: number, max: number) {
  if (raw === null || raw.trim() === "") return fallback;
  const value = Number(raw);
  if (!Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, Math.trunc(value)));
}

async function readBody(input: RequestInfo | URL, init?: RequestInit): Promise<unknown> {
  const raw = init?.body ?? (input instanceof Request ? await input.clone().text() : null);
  if (typeof raw !== "string" || raw.length === 0) return null;
  try { return JSON.parse(raw) as unknown; }
  catch { return raw; }
}

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function empty() {
  return new Response(null, { status: 204 });
}

/**
 * 演示里的错误响应：与真实服务端**同形**（server/src/error.rs 的 IntoResponse）。
 *
 * 这里以前写的是 `{error:{message}}`，而 `shared/api.ts` 读的是 `parsed.message`——读不到
 * 就把整段正文当成提示条内容，于是演示里的错误提示是一串原始 JSON。真实服务端的形状是
 * `{code,message}`，code 由状态码映射（与 error.rs 同一张表），演示要能替身就得一模一样。
 */
export function errorCode(status: number): string {
  if (status === 400) return "invalid_argument";
  if (status === 404) return "not_found";
  if (status === 409) return "aborted";
  if (status === 502) return "unavailable";
  return "internal";
}

/** 错误正文：`{code,message}`，与 error.rs 一致。 */
export function errorBody(status: number, message: string) {
  return { code: errorCode(status), message };
}
