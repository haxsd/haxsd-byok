// 接入模块导航的行为测试。
//
// 顶栏只留一个「接入」入口：客户端数量只影响接入页里的切换项，不再让顶栏变长。
// 这里锁定三件事——清单是唯一来源、聚合状态的算法、切换项真的按清单渲染。

import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

const idle = { cursorHarness: null, devinStatus: null, devinHostStatus: null, codexStatus: null, claudeStatus: null, claudeTakeover: null };
const state = (overrides) => ({ ...idle, ...overrides });
const connectedDevin = {
  devinStatus: {
    enabled: true, listening: true, ready: true,
    bound_ports: { api: 44110, inference: 44111, local_api: 44112 },
  },
  devinHostStatus: {
    configured: true,
    ports: { api_port: 44110, inference_port: 44111 },
    extension: { compatible: true, patched: true },
  },
};

test("Devin settings without the extension patch do not count as connected", async () => {
  const { harnessClients, harnessEntryStatus } = await loader.load("/src/features/harness/harnessClients.ts");
  const snapshot = state({
    devinStatus: {
      enabled: true, listening: true, ready: true,
      bound_ports: { api: 44110, inference: 44111, local_api: 44112 },
    },
    devinHostStatus: {
      configured: true,
      ports: { api_port: 44110, inference_port: 44111 },
      extension: { compatible: true, patched: false },
    },
    codexStatus: { enabled: true, listening: true, configured: true, config_conflict: false, restorable: true, conflicts: [], conflict_kind: "none", route_owned: true, managed_conflicts: [], managed_error: null, managed_scope: "local_system_only", chatgpt_signed_in: true, home: "x", calls: 0, last_error: null },
  });
  assert.equal(harnessClients.find((client) => client.id === "devin").entry(snapshot).active, false);
  assert.equal(harnessEntryStatus(snapshot).label, "1/4 已接入");
});

test("every client module is declared once, with its own path and status", async () => {
  const { harnessClients, harnessClientAt } = await loader.load("/src/features/harness/harnessClients.ts");

  assert.deepEqual(harnessClients.map((client) => client.id), ["cursor", "devin", "codex", "claude"]);
  assert.deepEqual(harnessClients.map((client) => client.path), ["/harness/cursor", "/harness/devin", "/harness/codex", "/harness/claude"]);
  for (const client of harnessClients) {
    assert.ok(client.label.length > 0, `${client.id} needs a label`);
    assert.ok(client.icon, `${client.id} needs an icon`);
    assert.equal(client.entry(idle).active, false, `${client.id} is not active before the first read`);
  }
  // 没读到状态就不算「在用本机网关」，也不能说成关着。
  assert.equal(harnessClients[0].entry(idle).status, null, "Cursor reports nothing before the first read");
  assert.equal(harnessClients[1].entry(idle).status, null, "Devin reports nothing before the first read");
  assert.equal(harnessClients[2].entry(idle).status.state, "checking", "Codex reports that it is still reading");
  assert.equal(harnessClients[3].entry(idle).status.state, "checking", "Claude reports that it is still reading");

  assert.equal(harnessClientAt("/harness/devin")?.id, "devin", "an exact client path resolves");
  assert.equal(harnessClientAt("/harness/codex/sessions")?.id, "codex", "a child path resolves to its client");
  assert.equal(harnessClientAt("/models"), null, "a page outside the module resolves to nothing");
});

test("the top entry keeps a neutral tone while only some clients are in use", async () => {
  const { harnessEntryStatus } = await loader.load("/src/features/harness/harnessClients.ts");

  const none = harnessEntryStatus(idle);
  assert.equal(none.state, "none-active");
  assert.equal(none.tone, "idle");

  const cursorOnly = harnessEntryStatus(state({
    cursorHarness: { mode: "local", settings_applied: true },
  }));
  assert.equal(cursorOnly.state, "1-active");
  assert.equal(cursorOnly.tone, "idle");
  assert.match(cursorOnly.label, /1\/4/);

  // Devin 保存了但端口还没起来：客户端自己可以提醒，但"没全接"不该把总入口染黄。
  const pending = harnessEntryStatus(state({
    cursorHarness: { mode: "local", settings_applied: true },
    devinStatus: { enabled: true, listening: false, ready: false },
  }));
  assert.equal(pending.tone, "idle");

  // 3/4 在用，第 4 个只是没启用/待重启，整体保持中性。
  const partial = harnessEntryStatus(state({
    cursorHarness: { mode: "local", settings_applied: true },
    ...connectedDevin,
    codexStatus: { enabled: true, listening: true, port: 43120, configured: true, config_conflict: false, restorable: true, conflicts: [], conflict_kind: "none", route_owned: true, managed_conflicts: [], managed_error: null, managed_scope: "local_system_only", chatgpt_signed_in: true, home: "x", calls: 0, last_error: null },
  }));
  assert.equal(partial.label, "3/4 已接入");
  assert.equal(partial.tone, "idle");
  // 4 端全接通时显示 4/4 且 ok。
  const allActive = harnessEntryStatus(state({
    cursorHarness: { mode: "local", settings_applied: true },
    ...connectedDevin,
    codexStatus: { enabled: true, listening: true, port: 43120, configured: true, config_conflict: false, restorable: true, conflicts: [], conflict_kind: "none", route_owned: true, managed_conflicts: [], managed_error: null, managed_scope: "local_system_only", chatgpt_signed_in: true, home: "x", calls: 0, last_error: null },
    claudeStatus: { enabled: true, listening: true, port: 43121, base_url: "http://127.0.0.1:43121", token: "x", models: 1, default_model_hash: "m", calls: 0, last_error: null },
    claudeTakeover: { desktop: { state: "applied", config_source: "local", profile_path: "/x", backup_path: "/b", restorable: true, running: false, conflicts: [], guided: false } },
  }));
  assert.equal(allActive.label, "4/4 已接入");
  assert.equal(allActive.tone, "ok");

  // 真正的配置冲突仍然要红：这不是"还没全接"，而是需要处理的问题。
  const conflict = harnessEntryStatus(state({
    devinStatus: { enabled: true, listening: false, ready: false },
    codexStatus: { enabled: true, listening: true, port: 43120, configured: false, config_conflict: true, restorable: false, conflicts: [], conflict_kind: "foreign_provider", route_owned: false, managed_conflicts: [], managed_error: null, managed_scope: "local_system_only", chatgpt_signed_in: true, home: "x", calls: 0, last_error: null },
  }));
  assert.equal(conflict.tone, "bad");
  assert.equal(conflict.label, "未接入", "a conflict is not counted as an active client");
});

test("server errors are shown as readable text, never as the raw service sentence", async () => {
  const { clientErrorText } = await loader.load("/src/features/harness/harnessErrorText.ts");

  // 界面上出现过的真实原句：Devin 探测不到安装、路径不是设置文件、设置文件不可解析，
  // 以及 Codex 的应用前校验。
  assert.match(clientErrorText(new Error("configuration error: Devin installation not found; 42 locations were searched. Enter the installation directory in the installation path field")), /没有找到 Devin 安装/);
  assert.match(clientErrorText(new Error("configuration error: D:\\x is not a Devin settings file or data directory")), /不是 Devin 的设置文件或数据目录/);
  assert.match(clientErrorText(new Error("configuration error: Devin settings file is not valid JSONC: expected value")), /不是有效的 JSONC/);
  assert.match(clientErrorText(new Error("configuration error: restore the applied Codex configuration before changing gateway settings")), /先撤销接管/);
  assert.match(clientErrorText(new Error("configuration error: Codex configuration restored, but the pending receipt could not be removed: Access is denied")), /待提交收据.*清理/);
  assert.match(clientErrorText(new Error("configuration error: Codex configuration restored, but the restore receipt could not be removed: Access is denied")), /最终收据.*清理/);
  assert.match(clientErrorText(new Error("configuration error: configure the actual context window for GPT")), /上下文窗口/);
  assert.match(clientErrorText(new Error("configuration error: configure a context window between 4096 and 10000000 tokens for gpt-6-luna")), /上下文窗口/);
  assert.match(clientErrorText(new Error("configuration error: Devin default model must be selected before enabling the gateway")), /默认模型/);
  assert.match(clientErrorText(new Error("configuration error: Devin default model UID not found: gone")), /默认模型映射/);
  // 写入 Devin 设置前的监听检查（server/src/devin/gateway.rs 的原句）：网关没在听、
  // 和网关在听但不是设置里那几个端口，是两件要分别照着做的事。
  assert.match(
    clientErrorText(new Error("configuration error: the Devin gateway is not listening yet; enable it and restart haxsd byok so it binds the configured ports before writing Devin settings")),
    /还没有开始监听/,
  );
  assert.match(
    clientErrorText(new Error("configuration error: the Devin gateway is listening on 41000 / 41001, not on the configured 42000 / 42001; restart haxsd byok so it binds the saved ports before writing Devin settings")),
    /端口与当前设置不一致/,
  );

  // 认不出的原因保留原句（去掉前缀），否则排查时什么都看不到。
  assert.equal(clientErrorText(new Error("configuration error: something new happened")), "something new happened");
  assert.equal(clientErrorText(new Error("io error: 拒绝访问")), "拒绝访问");
  // 非 Error 的值同样处理：设置状态里的 message 是纯字符串。
  assert.match(clientErrorText("Devin settings already define non-local or invalid API endpoints; restore the previous values before applying this configuration"), /其它地址/);
  assert.equal(clientErrorText(null), "操作失败");
  // 任何已知原因都不该再带出服务端前缀。
  for (const raw of [
    "configuration error: Devin installation not found",
    "configuration error: enable the Devin gateway before configuring Devin",
    "configuration error: Codex has active requests; wait before changing its configuration",
  ]) {
    assert.doesNotMatch(clientErrorText(new Error(raw)), /error: /);
  }
});

test("visible harness client selection filters entry status and falls back to default", async () => {
  const {
    DEFAULT_VISIBLE_HARNESS_CLIENTS,
    harnessEntryStatus,
    normalizeVisibleHarnessClientIds,
    visibleHarnessClients,
  } = await loader.load("/src/features/harness/harnessClients.ts");

  assert.deepEqual(DEFAULT_VISIBLE_HARNESS_CLIENTS, ["cursor", "codex"]);
  assert.deepEqual(normalizeVisibleHarnessClientIds(["claude", "unknown", "antigravity", "cursor", "claude"]), ["cursor", "claude"]);
  assert.equal(normalizeVisibleHarnessClientIds([]), null);
  assert.equal(normalizeVisibleHarnessClientIds("cursor"), null);

  const defaultClients = visibleHarnessClients(null);
  assert.deepEqual(defaultClients.map((client) => client.id), ["cursor", "codex"]);

  // 即使隐藏的 Devin 已接管，按默认可见子集聚合时也不计入分母/分子；而 Cursor 接管时显示 1/2。
  const subsetStatus = harnessEntryStatus(
    state({ cursorHarness: { mode: "local", settings_applied: true }, ...connectedDevin }),
    defaultClients,
  );
  assert.equal(subsetStatus.label, "1/2 已接入");
  assert.equal(subsetStatus.tone, "idle");
});

test("disabled non-active clients do not show pending status badges or global Devin banners", async () => {
  const {
    harnessClientSettingsStatus,
    harnessClients,
    isHarnessClientVisible,
  } = await loader.load("/src/features/harness/harnessClients.ts");
  const { shouldShowDevinTakeoverBanner } = await loader.load("/src/features/devin/devinConnectionView.ts");

  assert.equal(isHarnessClientVisible("cursor", null), true);
  assert.equal(isHarnessClientVisible("codex", null), true);
  assert.equal(isHarnessClientVisible("devin", null), false);
  assert.equal(isHarnessClientVisible("claude", null), false);
  assert.equal(isHarnessClientVisible("devin", ["cursor", "codex", "devin"]), true);

  const devinEntry = harnessClients.find((client) => client.id === "devin").entry(state({
    devinStatus: { enabled: true, listening: true, ready: true },
    devinHostStatus: { configured: false, extension: { compatible: true, patched: true } },
  }));
  assert.equal(devinEntry.active, false);
  assert.equal(harnessClientSettingsStatus(false, devinEntry), null, "disabled non-active client hides pending badge");
  assert.notEqual(harnessClientSettingsStatus(true, devinEntry), null, "enabled client keeps its status badge");

  const activeDevinEntry = harnessClients.find((client) => client.id === "devin").entry(state(connectedDevin));
  assert.equal(activeDevinEntry.active, true);
  assert.equal(harnessClientSettingsStatus(false, activeDevinEntry)?.label, "已接管", "disabled but still active client keeps taken-over badge");

  const staleDevinStatus = {
    enabled: true,
    listening: true,
    ready: true,
    bound_ports: { api: 44110, inference: 44111, local_api: 44112 },
  };
  const staleHost = {
    configured: true,
    ports: { api_port: 44110, inference_port: 44111 },
    extension: { compatible: true, patched: false },
  };
  assert.equal(shouldShowDevinTakeoverBanner({
    offline: false,
    devinVisible: false,
    pathname: "/",
    devinStatus: staleDevinStatus,
    host: staleHost,
  }), false, "hidden Devin module never shows global repair banner");
  assert.equal(shouldShowDevinTakeoverBanner({
    offline: false,
    devinVisible: true,
    pathname: "/",
    devinStatus: staleDevinStatus,
    host: staleHost,
  }), true, "visible Devin module still shows repair banner when patch is lost");
  assert.equal(shouldShowDevinTakeoverBanner({
    offline: false,
    devinVisible: true,
    pathname: "/harness/devin",
    devinStatus: staleDevinStatus,
    host: staleHost,
  }), false, "Devin page shows conflict inline without global banner");
});
