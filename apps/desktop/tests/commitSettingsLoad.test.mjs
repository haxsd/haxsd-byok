// 提交信息设置的读取路径必须**只读**，并随界面语言发送 accept-language 请求头。

import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

const view = (overrides = {}) => ({
  model_id: "",
  prompt: "",
  default_prompt: "Write a commit message.",
  ...overrides,
});

/** 装一个只认 /settings/commit 的假服务端，并把它收到的读写和 accept-language 记下来。 */
function installCommitBackend(initial) {
  const requests = [];
  let stored = { ...initial };
  globalThis.fetch = async (input, init = {}) => {
    const url = new URL(String(input), "http://127.0.0.1");
    const method = (init.method ?? "GET").toUpperCase();
    const headers = new Headers(init.headers ?? {});
    requests.push({
      method,
      path: url.pathname,
      acceptLanguage: headers.get("accept-language"),
      body: typeof init.body === "string" ? JSON.parse(init.body) : null,
    });
    if (method === "PUT") stored = { ...stored, ...JSON.parse(init.body) };
    return new Response(JSON.stringify({ ...stored, default_prompt: initial.default_prompt }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  };
  return { requests, writes: () => requests.filter((request) => request.method === "PUT") };
}

async function loadHelpers() {
  loader.invalidateAll();
  return loader.load("/src/features/cursor/commitSettings.ts");
}

test("reading commit settings is read-only and forwards accept-language", async () => {
  const backend = installCommitBackend(view({ model_id: "", prompt: "" }));
  const { loadCommitSettings } = await loadHelpers();

  const loaded = await loadCommitSettings("ru-RU");

  assert.equal(loaded.model_id, "");
  assert.equal(loaded.prompt, "");
  assert.equal(backend.writes().length, 0, "读取路径不得产生任何写入");
  assert.equal(backend.requests.length, 1);
  assert.equal(backend.requests[0].method, "GET");
  assert.equal(backend.requests[0].acceptLanguage, "ru-RU");
});

test("setting commit settings sends only model_id and prompt with accept-language", async () => {
  const backend = installCommitBackend(
    view({ model_id: "m1", prompt: "custom", default_prompt: "Write a commit message." }),
  );
  const { api } = await loader.load("/src/shared/api.ts");

  const saved = await api.setCommitSettings(
    { model_id: "m2", prompt: "custom prompt" },
    "zh-CN",
  );

  assert.equal(saved.model_id, "m2");
  assert.equal(saved.prompt, "custom prompt");
  assert.equal(backend.writes().length, 1);
  assert.deepEqual(backend.writes()[0].body, { model_id: "m2", prompt: "custom prompt" });
  assert.equal(backend.writes()[0].acceptLanguage, "zh-CN");
});
