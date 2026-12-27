import assert from "node:assert/strict";
import test from "node:test";
import { API_ROOT, FakeBackend, installBrowserDoubles, startModuleLoader } from "./harness.mjs";
import { installAppBackend } from "./appBackend.mjs";

const loader = await startModuleLoader();
await loader.load("/src/shared/ui/Controls.module.scss");
installBrowserDoubles();
test.after(() => loader.close());
const state = {
  enabled: true,
  listening: true,
  port: 43120,
  mode: "local",
  configured: false,
  config_conflict: false,
  restorable: false,
  conflicts: [],
  conflict_kind: "none",
  route_owned: false,
  managed_conflicts: [],
  managed_error: null,
  managed_scope: "local_system_only",
  chatgpt_signed_in: true,
  home: "test-home",
  calls: 0,
  last_error: null,
};

test("a listening Codex gateway is not presented as applied client configuration", async () => {
  const { codexConnectionView, codexClientStage } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.equal(codexConnectionView(state).state, "pending-apply");
  assert.equal(codexConnectionView({ ...state, configured: true }).state, "taken-over");
  assert.equal(codexConnectionView({ ...state, configured: true, listening: false }).state, "unavailable");
  assert.equal(codexConnectionView({ ...state, configured: true, config_conflict: true, conflict_kind: "foreign_provider" }).state, "conflict");

  const disabled = { ...state, enabled: false, listening: false, configured: false };
  assert.equal(codexConnectionView(disabled).state, "disabled");
  assert.equal(codexClientStage(disabled).state, "unknown", "未启用时客户端节点保持中性灰，不亮成警示色");
  assert.equal(codexClientStage(state).state, "down", "已启用但还没写入配置时提示待应用");
});

test("a managed field the client changed is not a routing conflict and keeps both actions usable", async () => {
  const { codexConnectionView, codexActionGate, codexConflictRows } = await loader.load("/src/features/codex/codexConnectionView.ts");
  // 真实场景：Codex 设置界面把 web_search 写成 "live"，路由本身还是本机网关的。
  const drifted = {
    ...state,
    configured: true,
    restorable: true,
    conflicts: [{ key: "web_search", applied: "\"disabled\"", current: "\"live\"" }],
  };

  assert.equal(codexConnectionView(drifted).state, "taken-over", "a field difference must not read as 配置冲突");
  assert.deepEqual(
    codexConflictRows(drifted.conflicts).map((row) => [row.field, row.applied, row.current]),
    [["联网搜索", "disabled", "live"]],
  );
  const gate = codexActionGate(drifted, { dirty: false, enabled: true });
  assert.equal(gate.restore, true, "with a receipt in place 撤销接管 must stay clickable");
  assert.equal(gate.apply, true, "a field difference does not block 应用到 Codex");
});

test("every managed field the server can report has its own Chinese label", async () => {
  const { codexConflictRows } = await loader.load("/src/features/codex/codexConnectionView.ts");
  const rows = codexConflictRows(
    ["model", "model_provider", "model_catalog_json", "model_context_window", "model_auto_compact_token_limit", "web_search", "model_providers.haxsd-byok"]
      .map((key) => ({ key, applied: "\"a\"", current: "\"b\"" })),
  );

  assert.deepEqual(
    rows.map((row) => row.field),
    ["模型", "模型供应商", "模型目录", "上下文窗口", "自动压缩阈值", "联网搜索", "网关配置"],
  );
});

test("conflict values lose their TOML quotes and an unset field reads as （未设置）", async () => {
  const { codexConflictRows } = await loader.load("/src/features/codex/codexConnectionView.ts");
  const rows = codexConflictRows([
    { key: "model_context_window", applied: "", current: "114000" },
    { key: "model_catalog_json", applied: "\"C:/Users/x/.codex/catalog.json\"", current: "" },
    { key: "some_future_key", applied: "\"live\"", current: "\"off\"" },
  ]);

  assert.deepEqual(rows[0], { key: "model_context_window", field: "上下文窗口", applied: "（未设置）", current: "114000" });
  assert.equal(rows[1].applied, "C:/Users/x/.codex/catalog.json", "the outer TOML quotes come off");
  assert.equal(rows[1].current, "（未设置）", "a field the snapshot never wrote shows as unset");
  assert.equal(rows[2].field, "some_future_key", "a key this build does not know keeps its raw name");
  assert.equal(rows[2].current, "off");
});

test("a route held by another provider blocks apply but not the restore", async () => {
  const { codexActionGate } = await loader.load("/src/features/codex/codexConnectionView.ts");
  const foreignRoute = {
    ...state,
    restorable: true,
    config_conflict: true,
    conflict_kind: "foreign_provider",
    conflicts: [{ key: "model_provider", applied: "\"haxsd-byok\"", current: "\"openai\"" }],
  };

  const gate = codexActionGate(foreignRoute, { dirty: false, enabled: true });
  assert.equal(gate.apply, false, "writing into someone else's file must stay refused");
  assert.equal(gate.restore, true, "the receipt is still the user's way out");
});

const libraryModel = (hash, name) => ({
  model_hash: hash,
  sort_order: 1,
  display_name: name,
  group_name: null,
  type: "openai",
  base_url: "https://api.example.com/v1",
  use_full_url: false,
  api_key_configured: true,
  tooltip_data: name,
  model_id: `${hash}-id`,
  reasoning_effort: null,
  openai_endpoint: "/v1/responses",
  openai_extra_params_enabled: false,
  openai_extra_params: {},
  custom_headers_enabled: false,
  custom_headers: {},
  anthropic_extra_params_enabled: false,
  anthropic_extra_params: {},
  context_window_tokens: 128_000,
  max_completion_tokens: null,
  anthropic_max_tokens: null,
  anthropic_thinking_effort: null,
  thinking_budget_tokens: null,
  created_at_ms: 0,
  updated_at_ms: 0,
});

const pluginModel = (id, displayName) => ({
  id,
  pluginId: "dev.cursorbyok.examples.grok-auth",
  pluginName: "Grok",
  providerId: "grok",
  modelId: id,
  displayName,
  description: null,
  icon: "",
  providerType: "plugin",
  maxOutputTokens: null,
  images: false,
  enabled: true,
});

test("the Codex picker only offers models the gateway can publish", async () => {
  const { codexModelAvailability, codexModelSelectionBlocked } = await loader.load("/src/features/codex/codexModelOptions.ts");
  const grok = pluginModel("plugin:dev.cursorbyok.examples.grok-auth/grok/grok-4.6", "Grok 4.6");
  const availability = codexModelAvailability(
    // 插件模型不会出现在模型库列表里；这里仍然放一个同 id 的条目，锁住"即使出现在
    // 数据源里也不选它"这条规则。
    [libraryModel("aaaa1111", "GPT"), { ...libraryModel(grok.id, "Grok 4.6") }],
    [grok],
    ["aaaa1111", grok.id, "gone2222"],
  );

  // 可选的模型在前；已失效的历史选择排在后面，用户仍然能在列表里取消它们。
  assert.deepEqual(availability.options.map((option) => option.value), ["aaaa1111", "gone2222", grok.id]);
  assert.deepEqual(availability.missingSelections, ["gone2222"]);
  assert.deepEqual(availability.blockedPluginSelections, [grok.id]);
  assert.equal(codexModelSelectionBlocked(availability), true);
  assert.equal(availability.options.at(-2).group, "模型库里已不存在");
  assert.equal(availability.options.at(-1).group, "插件模型（Codex 不能用）");
  // 插件模型已被选进设置时，"为什么不能选它们"那句说明就多余了：真正要处理的是
  // 已选的那一条。
  assert.deepEqual(availability.blockedPluginModels, []);

  // 没有选中插件模型时，列表本身就该说明它们为什么不在可选范围内。
  const unselected = codexModelAvailability([libraryModel("aaaa1111", "GPT")], [grok], ["aaaa1111"]);
  assert.deepEqual(unselected.blockedPluginModels.map((model) => model.id), [grok.id]);
  assert.deepEqual(unselected.blockedPluginSelections, []);
  assert.deepEqual(unselected.missingSelections, []);
  assert.equal(codexModelSelectionBlocked(unselected), false);
});

test("a model without a valid context window is not offered and blocks saving", async () => {
  const { codexModelAvailability, codexModelSelectionBlocked } = await loader.load("/src/features/codex/codexModelOptions.ts");
  const valid = libraryModel("valid111", "GPT");
  const missing = { ...libraryModel("luna2222", "gpt-6-luna"), context_window_tokens: null };
  const tooSmall = { ...libraryModel("small333", "Tiny"), context_window_tokens: 4_095 };

  const available = codexModelAvailability([valid, missing, tooSmall], [], ["valid111"]);
  assert.deepEqual(available.options.map((option) => option.value), ["valid111"]);
  assert.deepEqual(available.blockedContextModels.map((model) => model.model_hash), ["luna2222", "small333"]);
  assert.deepEqual(available.blockedContextSelections, []);
  assert.equal(codexModelSelectionBlocked(available), false);

  // 已选的历史坏项仍然出现在列表里，否则用户没法从选择器中取消它。
  const blocked = codexModelAvailability([valid, missing, tooSmall], [], ["valid111", "luna2222"]);
  assert.deepEqual(blocked.options.map((option) => option.value), ["valid111", "luna2222"]);
  assert.equal(blocked.options.at(-1).group, "缺少上下文窗口（Codex 不能用）");
  assert.deepEqual(blocked.blockedContextSelections, ["luna2222"]);
  assert.equal(codexModelSelectionBlocked(blocked), true);
});

test("Codex settings and explicit apply/restore stay on the shared management HTTP boundary", async () => {
  const settings = { enabled: true, port: 43120, home: "", model_hashes: ["hash"], default_model_hash: "hash", mode: "local" };
  const backend = new FakeBackend()
    .route("GET", `${API_ROOT}/codex/settings`, () => ({ body: settings }))
    .route("PUT", `${API_ROOT}/codex/settings`, ({ body }) => ({ body }))
    .route("GET", `${API_ROOT}/codex/status`, () => ({ body: state }))
    .route("POST", `${API_ROOT}/codex/apply`, () => ({ body: { ...state, configured: true } }))
    .route("POST", `${API_ROOT}/codex/restore`, () => ({ body: state }));
  backend.install();
  const { api } = await loader.load("/src/shared/api.ts");
  assert.deepEqual(await api.codexSettings(), settings);
  assert.deepEqual(await api.setCodexSettings(settings), settings);
  assert.equal((await api.codexStatus()).configured, false);
  assert.equal((await api.applyCodex()).configured, true);
  assert.equal((await api.restoreCodex()).configured, false);
  assert.equal(backend.requestsFor("PUT", `${API_ROOT}/codex/settings`).length, 1);
  assert.equal(backend.requestsFor("POST", `${API_ROOT}/codex/apply`).length, 1);
  assert.equal(backend.requestsFor("POST", `${API_ROOT}/codex/restore`).length, 1);
});

test("ChatGPT login is a hint that never changes the routing state", async () => {
  const { codexLoginState, codexApplyNeedsSignInConfirm, codexConnectionView } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.equal(codexLoginState(null), "checking");
  assert.equal(codexLoginState({ ...state, chatgpt_signed_in: true }), "signed-in");
  assert.equal(codexLoginState({ ...state, chatgpt_signed_in: false }), "signed-out");
  assert.equal(codexApplyNeedsSignInConfirm({ ...state, chatgpt_signed_in: false }), true);
  assert.equal(codexApplyNeedsSignInConfirm({ ...state, chatgpt_signed_in: true }), false);
  // 未登录只影响客户端账号能力，接管状态本身仍是"已接管"。
  assert.equal(codexConnectionView({ ...state, configured: true, chatgpt_signed_in: false }).state, "taken-over");
});

test("login is a compact pill, not a paragraph", async () => {
  const { codexLoginView } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.equal(codexLoginView(null).label, "登录检测中…");
  assert.equal(codexLoginView({ ...state, chatgpt_signed_in: true }).label, "ChatGPT 已登录");
  assert.equal(codexLoginView({ ...state, chatgpt_signed_in: false }).label, "ChatGPT 未登录");
});

test("the status card lists at most two next actions and shorter descriptions", async () => {
  const { codexOutstandingSteps, codexVerdictDescription } = await loader.load("/src/features/codex/codexConnectionView.ts");
  const pending = { ...state, configured: false, listening: false, enabled: false, chatgpt_signed_in: false };
  const steps = codexOutstandingSteps(pending, 0, 0);
  assert.equal(steps.length, 2);
  assert.deepEqual(steps.map((step) => step.label), ["添加模型", "启用网关"]);
  assert.deepEqual(
    codexOutstandingSteps(pending, 0, 16).map((step) => step.label),
    ["选择模型", "启用网关"],
    "模型库已有模型时只缺选择，不说成添加",
  );
  assert.equal(codexOutstandingSteps({ ...pending, configured: true }, 0, 0).length, 0, "已接管后不再列步骤");

  for (const stateName of ["checking", "disabled", "pending-apply", "taken-over", "unavailable", "conflict", "managed", "local-drift", "policy-unavailable", "incomplete-update", "unreadable"]) {
    assert.ok(codexVerdictDescription(stateName).length <= 60, `${stateName} 的状态说明要短`);
  }
});

const managedStatus = {
  ...state,
  configured: false,
  config_conflict: true,
  restorable: true,
  conflict_kind: "managed",
  route_owned: true,
  managed_conflicts: [{ field: "model_provider", required: "openai", published: "haxsd-byok" }],
};

const localDriftStatus = {
  ...state,
  configured: false,
  config_conflict: true,
  restorable: true,
  conflict_kind: "local_drift",
  route_owned: true,
  conflicts: [{ key: "model_catalog_json", applied: "\"a.json\"", current: "\"b.json\"" }],
};

const policyUnavailableStatus = {
  ...state,
  configured: false,
  config_conflict: true,
  restorable: true,
  conflict_kind: "policy_unavailable",
  route_owned: true,
  managed_error: "invalid Codex requirements TOML",
};

const incompleteUpdateStatus = {
  ...state,
  configured: false,
  config_conflict: true,
  restorable: true,
  conflict_kind: "incomplete_update",
  route_owned: true,
};

test("managed requirements read as administrator policy, never as another program", async () => {
  const { codexConnectionView, codexActionGate, codexVerdictDescription } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.equal(codexConnectionView(managedStatus).state, "managed");
  assert.match(codexVerdictDescription("managed"), /管理员策略/);

  const gate = codexActionGate(managedStatus, { dirty: false, enabled: true });
  assert.equal(gate.apply, false, "受管策略不能被本机应用覆盖");
  assert.equal(gate.restore, true, "有有效收据仍允许撤销");
});

test("local drift is distinguished from a foreign provider", async () => {
  const { codexConnectionView, codexActionGate, codexClientStage, codexVerdictDescription } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.equal(codexConnectionView(localDriftStatus).state, "local-drift");
  assert.match(codexVerdictDescription("local-drift"), /本机网关/);
  assert.equal(codexClientStage(localDriftStatus).detail, "已写入但模型/目录已变");

  const gate = codexActionGate(localDriftStatus, { dirty: false, enabled: true });
  assert.equal(gate.apply, false);
  assert.equal(gate.restore, true);
});

test("unreadable policy keeps restore available", async () => {
  const { codexConnectionView, codexActionGate } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.equal(codexConnectionView(policyUnavailableStatus).state, "policy-unavailable");

  const gate = codexActionGate(policyUnavailableStatus, { dirty: false, enabled: true });
  assert.equal(gate.apply, false);
  assert.equal(gate.restore, true, "策略不可读不能锁死安全撤销");
});

test("an interrupted apply asks for restore before another apply", async () => {
  const { codexConnectionView, codexActionGate, codexOutstandingSteps, codexClientStage } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.equal(codexConnectionView(incompleteUpdateStatus).state, "incomplete-update");
  assert.equal(codexClientStage(incompleteUpdateStatus).detail, "上次应用未完成");
  assert.deepEqual(
    codexOutstandingSteps(incompleteUpdateStatus, 1, 1).map((step) => step.label),
    ["先撤销上次未完成的应用"],
  );

  const gate = codexActionGate(incompleteUpdateStatus, { dirty: false, enabled: true });
  assert.equal(gate.apply, false);
  assert.equal(gate.restore, true);
});

const unreadableStatus = {
  ...state,
  configured: false,
  config_conflict: true,
  restorable: false,
  conflict_kind: "unreadable",
  route_owned: false,
  chatgpt_signed_in: false,
  last_error: "Codex config could not be read",
};

test("unreadable config says login is unknown and disables both apply and restore", async () => {
  const { codexConnectionView, codexActionGate, codexClientStage, codexLoginState, codexLoginView } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.equal(codexConnectionView(unreadableStatus).state, "unreadable");
  assert.equal(codexClientStage(unreadableStatus).detail, "配置无法解析");
  assert.equal(codexLoginState(unreadableStatus), "unknown");
  assert.match(codexLoginView(unreadableStatus).label, /登录状态未知/);
  assert.doesNotMatch(codexLoginView(unreadableStatus).label, /未登录/);

  const gate = codexActionGate(unreadableStatus, { dirty: false, enabled: true });
  assert.equal(gate.apply, false);
  assert.equal(gate.restore, false, "unreadable 没有收据时撤销不可用");
});

test("an interrupted apply does not claim the config was definitely written", async () => {
  const { codexVerdictDescription } = await loader.load("/src/features/codex/codexConnectionView.ts");
  assert.match(codexVerdictDescription("incomplete-update"), /可能已写入/);
  assert.doesNotMatch(codexVerdictDescription("incomplete-update"), /写入了配置/);
});

test("an apply failure refreshes the real local-drift state and keeps the accurate error", async () => {
  const { backend, state: backendState } = installAppBackend();
  const applied = {
    ...backendState.codexStatus,
    enabled: true,
    listening: true,
    configured: true,
    restorable: true,
    route_owned: true,
    conflict_kind: "none",
    conflicts: [],
  };
  const drift = {
    ...applied,
    configured: false,
    config_conflict: true,
    conflict_kind: "local_drift",
    conflicts: [{ key: "model_catalog_json", applied: "\"a.json\"", current: "\"b.json\"" }],
  };
  backendState.codexStatus = applied;
  backend.route("POST", `${API_ROOT}/codex/apply`, () => {
    backendState.codexStatus = drift;
    return {
      status: 409,
      body: { message: "Codex configuration still points at this gateway but its catalog or model changed" },
    };
  });

  const { appStore } = await loader.load("/src/shared/store/appStore.ts");
  await appStore.refresh();
  const { api } = await loader.load("/src/shared/api.ts");
  const { runCodexAction } = await loader.load("/src/features/codex/CodexSettingsPage.tsx");
  let captured;
  await runCodexAction(
    async () => { await api.applyCodex(); },
    (cause) => { captured = cause; },
  );

  assert.ok(captured, "失败必须保留服务端真实错误");
  assert.match(captured.message, /still points at this gateway/);
  assert.equal(appStore.getSnapshot().codexStatus.conflict_kind, "local_drift", "失败后必须刷新真实状态");
});

test("a refresh failure after apply does not replace the real error with success", async () => {
  const { backend, state: backendState } = installAppBackend();
  backendState.codexStatus = { ...state, enabled: true, listening: true, configured: true, restorable: true, route_owned: true };
  backend.route("GET", `${API_ROOT}/codex/status`, () => ({ status: 500, body: { message: "refresh unavailable" } }));

  const { appStore } = await loader.load("/src/shared/store/appStore.ts");
  const { runCodexAction } = await loader.load("/src/features/codex/CodexSettingsPage.tsx");
  let captured;
  await runCodexAction(
    async () => { throw new Error("Codex configuration still points at this gateway but its catalog or model changed"); },
    (cause) => { captured = cause; },
  );

  assert.match(captured.message, /still points at this gateway/);
  assert.match(appStore.getSnapshot().error ?? "", /部分数据刷新失败/);
});

test("only a foreign provider says another program owns the route", async () => {
  const { codexConnectionView, codexClientStage } = await loader.load("/src/features/codex/codexConnectionView.ts");
  const foreign = { ...state, config_conflict: true, conflict_kind: "foreign_provider" };
  assert.equal(codexConnectionView(foreign).state, "conflict");
  assert.equal(codexClientStage(foreign).detail, "由其他程序占用");
});
