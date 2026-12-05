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
};

const IDE_PATH = "C:\\Users\\me\\AppData\\Roaming\\Antigravity IDE\\User\\settings.json";
const CLI_PATH = "C:\\Users\\me\\.gemini\\antigravity-cli\\settings.json";

const client = (overrides = {}) => ({
  path: IDE_PATH,
  exists: true,
  applied: false,
  detail: null,
  ...overrides,
});

const takeover = (overrides = {}) => ({
  ide: client(),
  cli: client({ path: CLI_PATH }),
  ...overrides,
});

const status = (overrides = {}) => ({
  enabled: true,
  port: 43_122,
  listening: true,
  error: null,
  hubExe: null,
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
    takeover: null,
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
  const html = await render({ loading: true, status: null, models: [], takeover: null });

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
  const html = await render({ models: [], takeover: takeover() });

  assert.match(html, /模型库为空/);
  assert.doesNotMatch(html, /正在加载模型/);
});

test("takeover details are summarized in the panel's language", async () => {
  const html = await render({
    models: [MODEL],
    takeover: takeover({
      ide: client({ applied: true, detail: "JSONC comments are not preserved on write" }),
      cli: client({ path: CLI_PATH, applied: true, detail: "1/1 configured model(s)" }),
    }),
  });

  assert.match(html, /写回会丢失 IDE 设置里的 JSONC 注释/);
  assert.match(html, /CLI 已写入 1\/1 个模型/);
  assert.doesNotMatch(html, /JSONC comments are not preserved/, "detail 不能直出英文");
});

test("the JSONC comment loss is called out before applying", async () => {
  const html = await render({ models: [MODEL], takeover: takeover() });

  assert.match(html, /JSONC 注释不会被保留/);
});

test("a parse failure in the IDE settings is shown as a warning, not a raw server sentence", async () => {
  const html = await render({
    models: [MODEL],
    takeover: takeover({
      ide: client({ detail: "settings.json cannot be parsed as JSONC: expected value at line 3 column 1" }),
    }),
  });

  assert.match(html, /IDE 设置无法按 JSONC 解析/);
  assert.doesNotMatch(html, /expected value at line 3/);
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
});

test("unknown failures keep a readable fallback with the raw sentence folded away", async () => {
  const html = await render({ actionCause: new Error("io error: unexpected EOF while reading gateway state") });

  assert.match(html, /Antigravity 操作失败/);
  assert.match(html, /<details/);
  assert.match(html, /unexpected EOF while reading gateway state/);
});

test("client settings paths never reach the markup", async () => {
  const html = await render({ models: [MODEL], takeover: takeover() });

  assert.doesNotMatch(html, /AppData/, "IDE 路径不能出现在 title 或正文里");
  assert.doesNotMatch(html, /\.gemini/, "CLI 路径不能出现在 title 或正文里");
  assert.doesNotMatch(html, /title="[^"]*settings\.json/);
});

test("role toggles live in a labelled group and the panel reports busy state", async () => {
  const html = await render({ models: [MODEL], busy: "apply" });

  assert.match(html, /role="group" aria-label="模型角色"/);
  assert.match(html, /aria-busy="true"/);
  assert.match(buttonWithText(html, "应用中…"), /disabled/);
});

test("known Antigravity failures are localized and parse details are kept", async () => {
  const { antigravityErrorText } = await errorText();

  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity gateway cannot listen on 127.0.0.1:43122: bind failed")).message,
    /端口/,
  );
  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity gateway needs at least one model; add a model or select a binding")).message,
    /没有可用的模型/,
  );
  assert.match(
    antigravityErrorText(new Error("configuration error: Antigravity model binding references an unknown model: abc")).message,
    /不在模型库中/,
  );

  const parsed = antigravityErrorText(new Error("configuration error: cannot parse IDE settings.json: expected value at line 3"));
  assert.match(parsed.message, /无法解析/);
  assert.match(String(parsed.detail), /expected value at line 3/);
});

test("every takeover detail the server can return has a localized summary", async () => {
  const { antigravityTakeoverDetail, antigravityPreApplyWarning } = await errorText();

  assert.equal(antigravityTakeoverDetail("settings.json cannot be parsed as JSONC: x")?.tone, "warn");
  assert.match(antigravityTakeoverDetail("Antigravity IDE still points at an earlier gateway endpoint").text, /上一个网关地址/);
  assert.match(antigravityTakeoverDetail("Antigravity CLI still contains models from an earlier gateway endpoint").text, /上一个网关地址/);
  assert.match(antigravityTakeoverDetail("3/5 configured model(s)").text, /3\/5/);
  assert.equal(antigravityTakeoverDetail("an unrecognized server sentence"), null);

  assert.equal(antigravityPreApplyWarning(null), null);
  assert.match(antigravityPreApplyWarning(takeover()), /JSONC 注释/);
  assert.equal(antigravityPreApplyWarning(takeover({ ide: client({ applied: true }) })), null, "已接管时由 detail 说明，不重复");
});

test("integration plugin pills are derived from host state, not from the plugin declaration", async () => {
  const { integrationPill, integrationStatusSummary, integrationModelSummary } = await loader.load("/src/features/plugins/integrationPill.ts");

  assert.deepEqual(integrationPill(null), { tone: "info", label: "状态待确认" });
  assert.deepEqual(integrationPill({ enabled: false, listening: false, clientApplied: false }), { tone: "idle", label: "未启用" });
  assert.deepEqual(integrationPill({ enabled: true, listening: true, clientApplied: false }), { tone: "warn", label: "运行中·未接管" });
  assert.deepEqual(integrationPill({ enabled: true, listening: true, clientApplied: true }), { tone: "ok", label: "运行中" });
  assert.deepEqual(integrationPill({ enabled: false, listening: false, clientApplied: true }), { tone: "warn", label: "已接管·网关未运行" });
  assert.deepEqual(integrationPill({ enabled: true, listening: false, clientApplied: false }), { tone: "warn", label: "已启用·未监听" });
  assert.deepEqual(integrationPill({ enabled: false, listening: false, clientApplied: false, error: "boom" }), { tone: "bad", label: "需要处理" });

  assert.equal(integrationStatusSummary(null), null);
  assert.deepEqual(
    integrationStatusSummary({ enabled: true, listening: true, clientApplied: true, port: 43122, ideApplied: true, cliApplied: true }),
    { gateway: "网关 127.0.0.1:43122 运行中", clients: "IDE 与 CLI 均已接管" },
  );
  assert.deepEqual(
    integrationStatusSummary({ enabled: true, listening: true, clientApplied: false, port: 43122, ideApplied: false, cliApplied: true }),
    { gateway: "网关 127.0.0.1:43122 运行中", clients: "IDE 未接管 · CLI 已接管" },
  );
  assert.equal(
    integrationStatusSummary({ enabled: false, listening: false, clientApplied: false })?.gateway,
    "网关未启用",
  );
  assert.equal(
    integrationStatusSummary({ enabled: true, listening: false, clientApplied: false, error: "boom" })?.gateway,
    "网关状态需要处理",
  );
  assert.equal(integrationModelSummary({ enabled: true, listening: true, clientApplied: true, models: 3 }), "3 个模型可用");
  assert.equal(integrationModelSummary({ enabled: true, listening: false, clientApplied: false, models: 3 }), null);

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
