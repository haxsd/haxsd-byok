import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

function sampleModel(overrides = {}) {
  return {
    model_hash: "hash-ds",
    sort_order: 1,
    display_name: "DeepSeek Chat",
    group_name: "DeepSeek",
    type: "openai",
    base_url: "https://api.deepseek.com",
    use_full_url: false,
    api_key_configured: true,
    tooltip_data: "",
    model_id: "deepseek-chat",
    reasoning_effort: null,
    openai_endpoint: "/v1/chat/completions",
    openai_extra_params_enabled: false,
    openai_extra_params: {},
    custom_headers_enabled: false,
    custom_headers: {},
    anthropic_extra_params_enabled: false,
    anthropic_extra_params: {},
    context_window_tokens: 128_000,
    max_completion_tokens: 8_192,
    anthropic_max_tokens: null,
    anthropic_thinking_effort: null,
    thinking_budget_tokens: null,
    created_at_ms: 1_700_000_000_000,
    updated_at_ms: 1_700_000_000_000,
    ...overrides,
  };
}

function sampleStatus(overrides = {}) {
  return {
    enabled: false,
    listening: false,
    port: 43_122,
    endpoint: null,
    model_id: "",
    model_display_name: null,
    catalog_model_key: null,
    hub_installed: true,
    hub_path: "/Applications/Antigravity Hub.app",
    hub_running: false,
    has_residual_config: false,
    catalog_fetches: 0,
    experiments_fetches: 0,
    executor_requests: 0,
    last_error: null,
    ...overrides,
  };
}

test("integration status pill and summaries track gateway, Hub, model, and residual state", async () => {
  const pillMod = await loader.load("/src/features/plugins/integrationPill.ts");

  assert.equal(pillMod.antigravityExecutorHostState(null), null);
  assert.deepEqual(pillMod.integrationPill(null), { tone: "info", label: "状态待确认" });

  const disabled = pillMod.antigravityExecutorHostState(sampleStatus());
  assert.deepEqual(pillMod.integrationPill(disabled), { tone: "idle", label: "未启用" });
  assert.deepEqual(pillMod.integrationStatusSummary(disabled), {
    gateway: "网关未启用",
    clients: "已安装 · Hub 待启动",
  });
  assert.equal(pillMod.integrationModelSummary(disabled), null);

  const residual = pillMod.antigravityExecutorHostState(sampleStatus({ has_residual_config: true }));
  assert.deepEqual(pillMod.integrationPill(residual), { tone: "warn", label: "存在残留配置" });
  assert.match(pillMod.integrationModelSummary(residual) ?? "", /残留自定义配置/);

  const enabledResidual = pillMod.antigravityExecutorHostState(sampleStatus({
    enabled: true,
    listening: false,
    has_residual_config: true,
  }));
  assert.deepEqual(pillMod.integrationPill(enabledResidual), { tone: "warn", label: "已启用·未监听" });

  const listeningPendingHub = pillMod.antigravityExecutorHostState(sampleStatus({
    enabled: true,
    listening: true,
    model_id: "hash-ds",
    model_display_name: "DeepSeek Chat",
    has_residual_config: true,
    hub_running: false,
  }));
  assert.deepEqual(pillMod.integrationPill(listeningPendingHub), { tone: "warn", label: "待启动 Hub" });
  assert.deepEqual(pillMod.integrationStatusSummary(listeningPendingHub), {
    gateway: "网关 127.0.0.1:43122 运行中",
    clients: "已安装 · Hub 待启动",
  });
  assert.equal(pillMod.integrationModelSummary(listeningPendingHub), "执行模型：DeepSeek Chat");

  const running = pillMod.antigravityExecutorHostState(sampleStatus({
    enabled: true,
    listening: true,
    model_id: "hash-ds",
    model_display_name: "DeepSeek Chat",
    hub_running: true,
    executor_requests: 3,
  }));
  assert.deepEqual(pillMod.integrationPill(running), { tone: "ok", label: "运行中" });
  assert.deepEqual(pillMod.integrationStatusSummary(running), {
    gateway: "网关 127.0.0.1:43122 运行中",
    clients: "Hub 运行中",
  });

  const errored = pillMod.antigravityExecutorHostState(sampleStatus({
    enabled: true,
    listening: false,
    last_error: "address already in use",
  }));
  assert.deepEqual(pillMod.integrationPill(errored), { tone: "bad", label: "需要处理" });
  assert.equal(pillMod.integrationStatusSummary(errored)?.gateway, "网关状态需要处理");
});

test("orchestrator model options include built-in and configured enabled plugin models only", async () => {
  const { buildOrchestratorModelOptions } = await loader.load("/src/features/plugins/integrations/orchestratorModelOptions.ts");

  const models = [
    sampleModel(),
    sampleModel({
      model_hash: "hash-claude",
      display_name: "",
      group_name: "",
      type: "anthropic",
      base_url: "https://api.anthropic.com",
      model_id: "claude-sonnet-4",
    }),
  ];
  const plugins = [
    {
      id: "dev.cursorbyok.plugins.grok-auth",
      name: "Grok",
      version: "1.0.0",
      author: "haxsd",
      icon: "",
      resources: [],
      integrations: [],
      providers: [
        {
          id: "grok",
          pluginId: "dev.cursorbyok.plugins.grok-auth",
          displayName: { "zh-CN": "Grok 账号", "en-US": "Grok Account" },
          description: {},
          providerType: "openai",
          resourceType: "oauth",
          hasModels: true,
          configured: true,
          models: [
            {
              id: "plugin:grok/grok/grok-4",
              pluginId: "dev.cursorbyok.plugins.grok-auth",
              pluginName: "Grok",
              providerId: "grok",
              modelId: "grok-4",
              displayName: "Grok 4",
              enabled: true,
              icon: "",
            },
            {
              id: "plugin:grok/grok/grok-disabled",
              pluginId: "dev.cursorbyok.plugins.grok-auth",
              pluginName: "Grok",
              providerId: "grok",
              modelId: "grok-disabled",
              displayName: "Grok Disabled",
              enabled: false,
              icon: "",
            },
          ],
        },
        {
          id: "unconfigured",
          pluginId: "dev.cursorbyok.plugins.grok-auth",
          displayName: "未配置",
          description: {},
          providerType: "openai",
          resourceType: "oauth",
          hasModels: true,
          configured: false,
          models: [
            {
              id: "plugin:grok/unconfigured/model-x",
              pluginId: "dev.cursorbyok.plugins.grok-auth",
              pluginName: "Grok",
              providerId: "unconfigured",
              modelId: "model-x",
              displayName: "Should Not Appear",
              enabled: true,
              icon: "",
            },
          ],
        },
      ],
    },
  ];

  const options = buildOrchestratorModelOptions(models, plugins, "zh-CN", "missing-model-id");
  assert.deepEqual(options.map((o) => o.value), [
    "hash-ds",
    "hash-claude",
    "plugin:grok/grok/grok-4",
    "missing-model-id",
  ]);
  assert.equal(options[0].label, "DeepSeek Chat（deepseek-chat）");
  assert.equal(options[0].group, "DeepSeek");
  assert.equal(options[1].label, "claude-sonnet-4");
  assert.equal(options[1].group, "api.anthropic.com");
  assert.equal(options[2].group, "Grok 账号");
  assert.equal(options[3].group, "模型库里已不存在");
});

test("demo api exposes Orchestrator++ integration and all four antigravity-executor routes", async () => {
  const { installDemoApi } = await loader.load("/src/demo/api.ts");
  const { api } = await loader.load("/src/shared/api.ts");
  const { partitionPlugins } = await loader.load("/src/features/plugins/pluginSections.ts");

  const nativeFetch = globalThis.fetch;
  globalThis.window.fetch = nativeFetch;
  installDemoApi();
  globalThis.fetch = globalThis.window.fetch;

  const plugins = await api.plugins();
  const orchestrator = plugins.find((plugin) => plugin.id === "dev.cursorbyok.plugins.orchestrator-plus");
  assert.ok(orchestrator, "demo plugins must include Orchestrator++");
  assert.equal(orchestrator.name, "Orchestrator++");
  const sections = partitionPlugins(plugins);
  assert.ok(sections.integrations.some((plugin) => plugin.id === orchestrator.id));
  assert.ok(!sections.accounts.some((plugin) => plugin.id === orchestrator.id));

  const initialSettings = await api.antigravityExecutorSettings();
  assert.deepEqual(initialSettings, { enabled: false, port: 43_122, model_id: "" });

  const initialStatus = await api.antigravityExecutorStatus();
  assert.equal(initialStatus.enabled, false);
  assert.equal(initialStatus.listening, false);

  await assert.rejects(
    () => api.setAntigravityExecutorSettings({ enabled: true, port: 43_122, model_id: "" }),
    /select an executor model before enabling/,
  );
  await assert.rejects(
    () => api.setAntigravityExecutorSettings({ enabled: true, port: 80, model_id: "mock-deepseek-v3" }),
    /port must be between 1024 and 65535/,
  );

  const enabledStatus = await api.setAntigravityExecutorSettings({
    enabled: true,
    port: 43_255,
    model_id: "mock-deepseek-v3",
  });
  assert.equal(enabledStatus.enabled, true);
  assert.equal(enabledStatus.listening, true);
  assert.equal(enabledStatus.endpoint, "http://127.0.0.1:43255");
  assert.equal(enabledStatus.has_residual_config, false);

  const launched = await api.launchAntigravityExecutorHub({ restart: true, direct: false });
  assert.equal(launched.hub_running, true);

  const disabledStatus = await api.setAntigravityExecutorSettings({
    enabled: false,
    port: 43_255,
    model_id: "mock-deepseek-v3",
    restart_hub: true,
  });
  assert.equal(disabledStatus.enabled, false);
  assert.equal(disabledStatus.listening, false);
  assert.equal(disabledStatus.has_residual_config, false);

  const cleaned = await api.cleanupAntigravityExecutorResidual();
  assert.equal(cleaned.has_residual_config, false);
});
