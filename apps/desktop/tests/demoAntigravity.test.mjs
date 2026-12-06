// Demo 的 Antigravity 端点行为：GET/PUT 按端口与 bindings 更新模型状态，错误语义
// 与真实服务端一致；插件描述符与内建插件定义一致。
//
// 这些断言看响应语义，而不只是“路由存在”（后者由 demo-contract.test.mjs 覆盖）。

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { API_ROOT, installBrowserDoubles, startModuleLoader } from "./harness.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

const nativeFetch = globalThis.fetch;
const repoRoot = path.resolve(import.meta.dirname, "../../..");

const both = (modelHash) => ({ modelHash, enabled: true, orchestrator: true, executor: true });

/** 每个用例重新加载 demo 模块：Antigravity 状态是模块级变量，不能跨用例串。 */
async function freshDemo() {
  loader.invalidateAll();
  const module = await loader.load("/src/demo/api.ts");
  globalThis.window.fetch = nativeFetch;
  module.installDemoApi();
  globalThis.fetch = globalThis.window.fetch;
  return module;
}

async function get(route) {
  const response = await fetch(`${API_ROOT}${route}`);
  return response.json();
}

function send(method, route, body) {
  return fetch(`${API_ROOT}${route}`, {
    method,
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
}

async function models() {
  return get("/models");
}

test("GET /antigravity mirrors the server's default binding semantics", async () => {
  await freshDemo();

  const status = await get("/antigravity");

  assert.equal(status.enabled, false);
  assert.equal(status.listening, false);
  assert.equal(status.error, null);
  assert.equal(status.hubExe, null);
  assert.equal(status.port, 43_122);
  assert.ok(status.models.length > 0);
  // 空 bindings = 暴露全部模型，并同时允许两个角色。
  assert.ok(status.models.every((model) => model.enabled && model.orchestrator && model.executor));
});

test("PUT /antigravity persists the port and reflects per-model bindings", async () => {
  await freshDemo();
  const rows = await models();

  const response = await send("PUT", "/antigravity", {
    enabled: true,
    port: 43_200,
    bindings: [
      { modelHash: rows[0].model_hash, enabled: true, orchestrator: true, executor: false },
      { modelHash: rows[1].model_hash, enabled: false, orchestrator: false, executor: false },
    ],
  });
  assert.equal(response.status, 200);
  const status = await response.json();
  assert.equal(status.enabled, true);
  assert.equal(status.listening, true);
  assert.equal(status.error, null);
  assert.equal(status.port, 43_200);
  assert.ok(status.hubExe, "网关监听后宿主可启动 Antigravity");

  const byHash = new Map(status.models.map((model) => [model.modelHash, model]));
  assert.equal(byHash.get(rows[0].model_hash).orchestrator, true);
  assert.equal(byHash.get(rows[0].model_hash).executor, false);
  assert.equal(byHash.get(rows[1].model_hash).enabled, false);
  // 未出现在 bindings 里的模型按服务端 build_status 的默认值展示（显式绑定列表之外默认关闭）。
  assert.equal(byHash.get(rows[2].model_hash).enabled, false);
  assert.equal(byHash.get(rows[2].model_hash).orchestrator, false);
  assert.equal(byHash.get(rows[2].model_hash).executor, false);

  assert.equal((await get("/antigravity")).port, 43_200, "PUT 之后 GET 仍能读到设置");
});

test("an unusable binding set answers the server's sentence and leaves a status error", async () => {
  await freshDemo();
  const rows = await models();

  const response = await send("PUT", "/antigravity", {
    enabled: true,
    port: 43_200,
    bindings: [{ modelHash: rows[0].model_hash, enabled: true, orchestrator: false, executor: false }],
  });
  assert.equal(response.status, 400);
  const body = await response.json();
  assert.equal(body.code, "invalid_argument");
  assert.match(body.message, /configuration error: Antigravity gateway needs at least one model/);

  const after = await get("/antigravity");
  assert.match(after.error, /Antigravity gateway needs at least one model/);
  assert.equal(after.listening, false);
  assert.equal(after.enabled, false, "启动失败时不保存 enabled");
});

test("all bindings pointing at deleted models answer the server's sentence", async () => {
  await freshDemo();

  const response = await send("PUT", "/antigravity", {
    enabled: true,
    port: 43_200,
    bindings: [both("deleted-model-hash")],
  });
  // 指向已删模型的绑定在服务端会先被过滤；过滤后一个都不剩时报这条，而不是"未知模型"。
  assert.equal(response.status, 400);
  const body = await response.json();
  assert.match(body.message, /all Antigravity bindings reference deleted models/);
});

test("a busy port is reported with the server's listen sentence", async () => {
  await freshDemo();
  const rows = await models();

  const response = await send("PUT", "/antigravity", {
    enabled: true,
    port: 43_120,
    bindings: [both(rows[0].model_hash)],
  });
  assert.equal(response.status, 400);
  assert.match((await response.json()).message, /cannot listen on 127\.0\.0\.1:43120/);

  const after = await get("/antigravity");
  assert.match(after.error, /cannot listen on 127\.0\.0\.1:43120/);
  assert.equal(after.listening, false);
});

test("the demo Orchestrator++ descriptor matches the real built-in plugin", async () => {
  await freshDemo();
  const plugins = await get("/plugins");
  const plugin = plugins.find((entry) => entry.id === "dev.cursorbyok.plugins.orchestrator-plus");
  assert.ok(plugin, "demo must include the integration plugin");

  const pluginRoot = path.join(repoRoot, "server/plugins/build-in/orchestrator-plus");
  const manifest = JSON.parse(readFileSync(path.join(pluginRoot, "plugin.json"), "utf8"));
  const main = readFileSync(path.join(pluginRoot, "main.ts"), "utf8");

  assert.equal(plugin.version, manifest.version, "版本必须跟真实 plugin.json 对齐");

  const actionsStart = main.indexOf("actions: [");
  const actionsBlock = main.slice(actionsStart, main.indexOf("}],", actionsStart));
  const declaredActions = [...actionsBlock.matchAll(/id: "([a-z-]+)"/g)].map((match) => match[1]);
  assert.ok(declaredActions.length > 0, "main.ts 里应能解析出 action 列表");
  assert.deepEqual(plugin.integrations[0].actions.map((action) => action.id), declaredActions);
  // 写操作在宿主控制面，插件只声明只读入口：demo 里也不能出现 destructive action。
  assert.deepEqual(
    plugin.integrations[0].actions.filter((action) => action.destructive).map((action) => action.id),
    [],
  );
  assert.equal(plugin.integrations[0].id, "antigravity");
  assert.match(main, /"zh-CN": "Antigravity 接入"/);
  assert.equal(plugin.integrations[0].displayName["zh-CN"], "Antigravity 接入");
  assert.equal(
    plugin.integrations[0].description["zh-CN"],
    /"zh-CN": "([^"]+)"/.exec(main.slice(main.indexOf("description:")))?.[1],
  );
});
