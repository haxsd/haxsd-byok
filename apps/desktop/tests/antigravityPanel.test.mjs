// Antigravity 面板：接管 detail、选中口径、加载/空态/错误态、路径不外露、a11y。
//
// 视图组件单独导出（AntigravityPanelView），所以这里直接渲染真实组件在每种状态下的
// 标记；错误映射与集成 pill 走真实模块。断言中文文案时用 i18n 源语言（测试替身的
// t() 是恒等函数，见 tests/harness.mjs）。

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

const loader = await startModuleLoader();
// 先编译一个 SCSS 模块再安装假 DOM：sass 的 Dart 运行时在首次 require 时会探测
// `document`，假 DOM 会让它走进浏览器分支（同 settingsForms.test.mjs 的做法）。
await loader.load("/src/shared/ui/Controls.module.scss");
installBrowserDoubles();
test.after(() => loader.close());

const panel = () => loader.load("/src/features/plugins/AntigravityPanel.tsx");
const errorText = () => loader.load("/src/features/plugins/antigravityErrorText.ts");

const MODEL = {
  modelHash: "model-a",
  displayName: "Model A",
  enabled: true,
  orchestrator: true,
  executor: true,
  hasContextWindow: true,
};

const status = (overrides = {}) => ({
  enabled: true,
  port: 43_122,
  listening: true,
  error: null,
  hubExe: "/hub",
  hubConnected: false,
  hubRunning: false,
  models: [],
  ...overrides,
});

async function render(overrides = {}) {
  const { AntigravityPanelView } = await panel();
  return renderToStaticMarkup(createElement(AntigravityPanelView, {
    loading: false,
    loadCause: null,
    actionCause: null,
    status: status(),
    models: [],
    busy: null,
    onRetry() {},
    onToggle() {},
    onApply() {},
    onRevert() {},
    ...overrides,
  }));
}

function buttonWithText(html, text) {
  return html.match(new RegExp(`<button[^>]*>${text}</button>`))?.[0] ?? "";
}

test("the first load shows a loading status instead of an empty model library", async () => {
  const html = await render({ loading: true, status: null, models: [] });

  assert.match(html, /正在加载模型与接管状态/);
  assert.match(html, /role="status"/);
  assert.match(html, /aria-busy="true"/);
  assert.doesNotMatch(html, /模型库为空/, "加载中不能提前断言模型库为空");
  assert.equal(buttonWithText(html, "应用"), "", "加载中没有应用动作");
});

test("a failed status read shows only a localized error state", async () => {
  const html = await render({
    loadCause: new Error("configuration error: Antigravity Hub was not found; install it or launch it manually with CLOUD_CODE_URL"),
  });

  assert.match(html, /没有找到 Antigravity Hub/);
  assert.match(html, />重试</);
  assert.doesNotMatch(html, /模型库为空/, "读失败时不能和空态并存");
  assert.doesNotMatch(html, /CLOUD_CODE_URL/, "已知原因不把英文原句塞回主提示");
});

test("an empty library is only reported after a successful load", async () => {
  const html = await render({ models: [] });

  assert.match(html, /模型库为空/);
  assert.doesNotMatch(html, /正在加载模型/);
});

test("the Hub row is the primary client status", async () => {
  const html = await render({ models: [MODEL] });

  assert.match(html, /Antigravity Hub（当前客户端）/);
  assert.match(html, /awaiting-hub|待接入 Hub|本机网关已监听端口 43122/);
  assert.doesNotMatch(html, /Antigravity CLI/);
  assert.doesNotMatch(html, /Antigravity IDE/);

  const connected = await render({
    models: [MODEL],
    status: status({ hubConnected: true, hubRunning: true }),
  });
  assert.match(connected, />已连通</);
  assert.match(connected, /Hub 已连入本机网关/);

  const staleHub = await render({
    models: [MODEL],
    status: status({ hubConnected: false, hubRunning: true }),
  });
  assert.match(staleHub, />待重启 Hub</);
  assert.match(staleHub, /请彻底退出 Hub 后重启/);

  const awaitingHub = await render({
    models: [MODEL],
    status: status({ hubExe: "/hub", hubConnected: false, hubRunning: false }),
  });
  assert.match(awaitingHub, />待接入 Hub</);
  assert.doesNotMatch(awaitingHub, />已接入</, "listening without hubConnected must not report connected");
});

test("selection counts only enabled models with a role and blocks apply otherwise", async () => {
  const { selectedModelCount } = await panel();
  const rows = [
    MODEL,
    { ...MODEL, modelHash: "model-b", orchestrator: false, executor: false },
    { ...MODEL, modelHash: "model-c", enabled: false },
  ];
  assert.equal(selectedModelCount(rows), 1, "只勾选不分配角色不算已选");

  const ready = await render({ models: rows });
  assert.doesNotMatch(buttonWithText(ready, "应用"), /disabled/);

  const roleMissing = await render({ models: [{ ...MODEL, orchestrator: false, executor: false }] });
  assert.match(buttonWithText(roleMissing, "应用"), /disabled/);
  assert.match(roleMissing, /都没有分配角色/);

  const nothingChecked = await render({ models: [{ ...MODEL, enabled: false }] });
  assert.match(buttonWithText(nothingChecked, "应用"), /disabled/);
  assert.match(nothingChecked, /还没有勾选模型/);

  const noWindow = await render({ models: [{ ...MODEL, hasContextWindow: false }] });
  assert.equal(selectedModelCount([{ ...MODEL, hasContextWindow: false }]), 0, "未填上下文窗口不能算已选");
  assert.match(buttonWithText(noWindow, "应用"), /disabled/);
  assert.match(noWindow, /未填上下文窗口/);
  assert.match(noWindow, /勾选的模型未配置上下文窗口/);
  assert.doesNotMatch(noWindow, /都没有分配角色/);

  const mixed = await render({
    models: [MODEL, { ...MODEL, modelHash: "model-no-win", displayName: "Model NoWin", hasContextWindow: false }],
  });
  assert.doesNotMatch(buttonWithText(mixed, "应用"), /disabled/);
  assert.match(mixed, /未填上下文窗口/);
  assert.match(mixed, /另有 1 个已勾选模型未配置上下文窗口，应用时会自动跳过/);
});

test("unknown failures keep a readable fallback with the raw sentence folded away", async () => {
  const html = await render({ actionCause: new Error("io error: unexpected EOF while reading gateway state") });

  assert.match(html, /Antigravity 操作失败/);
  assert.match(html, /<details/);
  assert.match(html, /unexpected EOF while reading gateway state/);
});

test("role toggles live in a labelled group and the panel reports busy state", async () => {
  const html = await render({ models: [MODEL], busy: "apply" });

  assert.match(html, /role="group" aria-label="模型角色"/);
  assert.match(html, /aria-busy="true"/);
  assert.match(buttonWithText(html, "应用中…"), /disabled/);
});

test("revert stays available when the gateway is enabled but not listening", async () => {
  // 端口被占用时 enabled 已落库、listening 为 false：只按 listening 判断会把用户锁死。
  const enabledOnly = await render({ status: status({ enabled: true, listening: false }), models: [MODEL] });
  assert.doesNotMatch(buttonWithText(enabledOnly, "撤销"), /disabled/);

  const off = await render({ status: status({ enabled: false, listening: false }), models: [MODEL] });
  assert.match(buttonWithText(off, "撤销"), /disabled/);
});

test("known Antigravity failures are localized and parse details are kept", async () => {
  const { antigravityErrorText } = await errorText();

  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity gateway cannot listen on 127.0.0.1:43122: bind failed")).message,
    /端口/,
  );
  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity models require a configured context window (4096..=10000000 tokens): gpt-6.2-astra")).message,
    /未配置上下文窗口/,
  );
  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity models require a configured context window (4096..=10000000 tokens): gpt-6.2-astra")).detail,
    /gpt-6.2-astra/,
  );
  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity gateway needs at least one model; add a model or select a binding")).message,
    /没有可用的模型/,
  );
  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity model binding references an unknown model: abc")).message,
    /不在模型库中/,
  );
  const exited = antigravityErrorText(new Error("configuration error: Antigravity Hub exited immediately after launch (exit status: 1)"));
  assert.match(exited.message, /启动后立即退出/);
  assert.match(exited.detail, /exit status: 1/, "退出码要留在详情里便于排查");
  const forced = antigravityErrorText(new Error("configuration error: Antigravity Hub did not exit after force close; quit it manually and retry"));
  assert.match(forced.message, /强制关闭后 Antigravity Hub 仍未退出/);
  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity Hub is already running; quit it completely before launching with the gateway")).message,
    /已在运行/,
  );
  assert.match(
    antigravityErrorText(new Error("configuration error: all Antigravity bindings reference deleted models; re-apply the plugin")).message,
    /全部指向已删除的模型/,
  );
  // 已废弃的 IDE/CLI 写回规则不能残留：现在只在读失败时给兜底 + 折叠原文。
  const legacy = antigravityErrorText(new Error("configuration error: cannot parse IDE settings.json: boom"));
  assert.match(legacy.message, /Antigravity 操作失败/);
});

test("integration plugin pills are derived from host state, not from the plugin declaration", async () => {
  const { integrationPill, integrationStatusSummary, integrationModelSummary } = await loader.load("/src/features/plugins/integrationPill.ts");

  assert.deepEqual(integrationPill(null), { tone: "info", label: "状态待确认" });
  assert.deepEqual(integrationPill({ enabled: false, listening: false, hubApplied: false }), { tone: "idle", label: "未启用" });
  assert.deepEqual(integrationPill({ enabled: true, listening: true, hubApplied: false }), { tone: "warn", label: "运行中·未接入" });
  assert.deepEqual(integrationPill({ enabled: true, listening: true, hubApplied: true }), { tone: "ok", label: "运行中" });
  assert.deepEqual(integrationPill({ enabled: false, listening: false, hubApplied: true }), { tone: "warn", label: "已接入·网关未运行" });
  assert.deepEqual(integrationPill({ enabled: true, listening: false, hubApplied: false }), { tone: "warn", label: "已启用·未监听" });
  assert.deepEqual(integrationPill({ enabled: false, listening: false, hubApplied: false, error: "boom" }), { tone: "bad", label: "需要处理" });

  assert.equal(integrationStatusSummary(null), null);
  assert.deepEqual(
    integrationStatusSummary({ enabled: true, listening: true, hubApplied: true, port: 43122 }),
    { gateway: "网关 127.0.0.1:43122 运行中", clients: "Hub 接入已启用" },
  );
  assert.deepEqual(
    integrationStatusSummary({ enabled: true, listening: true, hubApplied: false, port: 43122 }),
    { gateway: "网关 127.0.0.1:43122 运行中", clients: "Hub 接入未启用" },
  );
  assert.equal(
    integrationStatusSummary({ enabled: false, listening: false, hubApplied: false })?.gateway,
    "网关未启用",
  );
  assert.equal(
    integrationStatusSummary({ enabled: true, listening: false, hubApplied: false, error: "boom" })?.gateway,
    "网关状态需要处理",
  );
  assert.equal(integrationModelSummary({ enabled: true, listening: true, hubApplied: true, models: 3 }), "3 个模型可用");
  assert.equal(integrationModelSummary({ enabled: true, listening: false, hubApplied: false, models: 3 }), null);

  // 账号类插件的状态不能跟着改：卡片里仍按 configured 显示已配置/未配置。
  const providerCard = readFileSync(new URL("../src/features/plugins/providers/ProviderPluginCard.tsx", import.meta.url), "utf8");
  assert.ok(!providerCard.includes("hasIntegration"), "账号卡不再混入集成分支");
  assert.match(providerCard, /configured \? t\("已配置"\) : t\("未配置"\)/);
  // 集成卡不使用账号/模型统计，而是展示宿主事实摘要。
  const integrationCard = readFileSync(new URL("../src/features/plugins/integrations/IntegrationCard.tsx", import.meta.url), "utf8");
  assert.match(integrationCard, /integrationStatusSummary\(hostState\)/);
  assert.match(integrationCard, /integrationModelSummary\(hostState\)/);
});

test("plugin sections separate account plugins from host extensions", async () => {
  const {
    partitionPlugins,
    matchesPluginQuery,
    pluginAccountCount,
    pluginModelCounts,
    isAccountConfigured,
    accountConfiguredCount,
    accountModelTotal,
  } = await loader.load("/src/features/plugins/pluginSections.ts");

  const provider = (configured, models) => ({
    id: "provider",
    displayName: { "zh-CN": "Codex 账号" },
    configured,
    models,
  });
  const account = {
    id: "dev.test.codex",
    name: "Codex",
    author: "me",
    providers: [provider(true, [{ enabled: true }, { enabled: false }])],
    resources: [{ displayName: { "zh-CN": "主账号" }, resources: [{}, {}] }],
    integrations: [],
  };
  const extension = {
    id: "dev.test.orchestrator",
    name: "Orchestrator++",
    author: "haxsd",
    providers: [],
    resources: [],
    integrations: [{ id: "antigravity", displayName: { "zh-CN": "Antigravity 接入" }, actions: [] }],
  };
  const mixed = {
    ...account,
    id: "dev.test.mixed",
    name: "Mixed",
    integrations: extension.integrations,
  };

  const sections = partitionPlugins([account, extension, mixed]);
  assert.deepEqual(sections.accounts.map((plugin) => plugin.id), [account.id, mixed.id]);
  assert.deepEqual(sections.integrations.map((plugin) => plugin.id), [extension.id, mixed.id]);

  assert.equal(matchesPluginQuery(account, "codex", "zh-CN"), true);
  assert.equal(matchesPluginQuery(account, "主账号", "zh-CN"), true, "账号显示名也应可搜索");
  assert.equal(matchesPluginQuery(extension, "antigravity", "zh-CN"), true, "扩展显示名也应可搜索");
  assert.equal(matchesPluginQuery(extension, "missing", "zh-CN"), false);

  assert.equal(pluginAccountCount(account), 2);
  assert.deepEqual(pluginModelCounts(account), { total: 2, enabled: 1 });
  assert.equal(isAccountConfigured(account), true);
  assert.equal(accountConfiguredCount([account, extension, mixed]), 2);
  assert.equal(accountModelTotal([account, extension, mixed]), 2);
  assert.equal(accountModelTotal([{ ...account, providers: [provider(false, [{ enabled: true }])] }]), 0);
});

test("confirmForceRestart renders the force-close and restart confirmation dialog", async () => {
  const { AntigravityPanelView } = await panel();
  const tree = AntigravityPanelView({
    loading: false,
    loadCause: null,
    actionCause: null,
    status: status({ hubRunning: true, hubConnected: false }),
    models: [MODEL],
    busy: null,
    confirmForceRestart: true,
    onRetry() {},
    onToggle() {},
    onApply() {},
    onRevert() {},
    onCancelForceRestart() {},
    onConfirmForceRestart() {},
  });
  const serialized = JSON.stringify(tree);

  assert.match(serialized, /强制关闭并重启 Antigravity Hub？/);
  assert.match(serialized, /强制关闭并应用/);
  assert.match(serialized, /"open":true/);
  assert.match(serialized, /"destructive":true/);
});

test("Antigravity connection view matrix stays consistent across all status branches", async () => {
  const { antigravityConnectionView } = await loader.load("/src/features/plugins/antigravityConnectionView.ts");

  const checking = antigravityConnectionView(null, null);
  assert.equal(checking.state, "checking");
  assert.equal(checking.active, false);

  const readFailed = antigravityConnectionView(null, new Error("boom"));
  assert.equal(readFailed.state, "error");
  assert.equal(readFailed.tone, "bad");
  assert.equal(readFailed.active, false);

  const errored = antigravityConnectionView(status({ error: "bind failed" }), null);
  assert.equal(errored.state, "error");
  assert.equal(errored.tone, "bad");
  assert.equal(errored.active, false);

  const disabled = antigravityConnectionView(status({ enabled: false, listening: false, hubConnected: false, hubRunning: false }), null);
  assert.equal(disabled.state, "disabled");
  assert.equal(disabled.tone, "idle");
  assert.equal(disabled.active, false);

  const pending = antigravityConnectionView(status({ enabled: true, listening: false, hubConnected: false, hubRunning: false }), null);
  assert.equal(pending.state, "pending-start");
  assert.equal(pending.tone, "warn");
  assert.equal(pending.active, false);

  const missingHub = antigravityConnectionView(status({ enabled: true, listening: true, hubExe: null, hubConnected: false, hubRunning: false }), null);
  assert.equal(missingHub.state, "hub-missing");
  assert.equal(missingHub.tone, "warn");
  assert.equal(missingHub.hubStageState, "down");
  assert.equal(missingHub.active, false);

  const connected = antigravityConnectionView(status({ enabled: true, listening: true, hubExe: "/hub", hubConnected: true, hubRunning: true }), null);
  assert.equal(connected.state, "connected");
  assert.equal(connected.tone, "ok");
  assert.equal(connected.active, true);

  const restart = antigravityConnectionView(status({ enabled: true, listening: true, hubExe: "/hub", hubConnected: false, hubRunning: true }), null);
  assert.equal(restart.state, "restart-hub");
  assert.equal(restart.tone, "warn");
  assert.equal(restart.active, false);

  const awaiting = antigravityConnectionView(status({ enabled: true, listening: true, hubExe: "/hub", hubConnected: false, hubRunning: false }), null);
  assert.equal(awaiting.state, "awaiting-hub");
  assert.equal(awaiting.tone, "warn");
  assert.equal(awaiting.active, false);
});
