// 调用页清空历史边界、模型上下文窗口引导与中宽屏断点的源码契约测试。

import assert from "node:assert/strict";
import test from "node:test";
import { readFile } from "node:fs/promises";

test("CallsPage handles active database compaction without silently claiming success", async () => {
  const source = await readFile(new URL("../src/features/calls/CallsPage.tsx", import.meta.url), "utf8");

  assert.match(
    source,
    /!storage\.clearing && \(storage\.compacting \|\| storage\.compaction_requested\)/,
    "压缩期间跳过清理时必须拦截并提示，不能关闭弹窗假装清空",
  );
  assert.match(source, /数据库正在压缩/);
});

test("CallsPage resets every active filter back to page 1 after clearing call history", async () => {
  const source = await readFile(new URL("../src/features/calls/CallsPage.tsx", import.meta.url), "utf8");

  assert.match(source, /const finishClear = \(\) => \{/);
  for (const reset of [
    /setSearch\(""\)/,
    /setDebouncedSearch\(""\)/,
    /setStatus\("all"\)/,
    /setRoute\("all"\)/,
    /setModel\("all"\)/,
    /setClient\("all"\)/,
    /setPage\(1\)/,
    /appStore\.refresh\(\)/,
  ]) {
    assert.match(source, reset);
  }
});

test("CursorModelEditor documents that Orchestrator++ also requires context_window_tokens", async () => {
  const source = await readFile(new URL("../src/features/models/CursorModelEditor.tsx", import.meta.url), "utf8");

  assert.match(source, /Codex 网关与 Orchestrator\+\+（Antigravity）必须填写/);
});

test("CallTable adapts column widths up to 1060px to eliminate the mid-width horizontal scrollbar", async () => {
  const scss = await readFile(new URL("../src/features/calls/CallTable.module.scss", import.meta.url), "utf8");

  assert.match(scss, /@media \(max-width: 1060px\)/);
});
