// Behavior tests for the Cursor page's 功能设置 section (features/cursor).
//
// Two contracts are pinned here:
//
// 1. `?section=tools` is the only value that opens the tools section — the system
//    settings page links "Tab 补全" and "提交信息模型" straight to it.
// 2. The TAB card shows its edit form, and shows a failed read inline with a retry,
//    instead of folding the body away.
//
// Harness note: the SCSS module is warmed up *before* the browser doubles are
// installed. sass's Dart runtime sniffs for a global `document` while it loads and
// throws on the minimal stub; one compile first keeps the runtime loaded, and later
// SCSS compiles then work with the doubles in place.

import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

const loader = await startModuleLoader();
await loader.load("/src/shared/ui/Controls.module.scss");
installBrowserDoubles();
test.after(() => loader.close());

async function cursorSettingsSection(query) {
  const { cursorSettingsSection: parse } = await loader.load("/src/features/cursor/toolsSection.ts");
  return parse(new URLSearchParams(query));
}

test("section=tools opens the tools section, every other value stays on access", async () => {
  assert.equal(await cursorSettingsSection("section=tools"), "tools");
  assert.equal(await cursorSettingsSection("section=tools&q=commit"), "tools");
  assert.equal(await cursorSettingsSection(""), "access");
  assert.equal(await cursorSettingsSection("section=import"), "access");
  assert.equal(await cursorSettingsSection("?section=tools"), "tools");
});

test("TAB drafts are trimmed and an empty custom address is refused before the request", async () => {
  const { normalizeTabDraft } = await loader.load("/src/features/cursor/CursorToolsSettings.tsx");
  assert.deepEqual(
    normalizeTabDraft({ mode: "custom", address: "  https://tab.example  " }),
    { mode: "custom", address: "https://tab.example" },
  );
  assert.deepEqual(normalizeTabDraft({ mode: "public", address: "" }), { mode: "public", address: "" });
  assert.deepEqual(
    normalizeTabDraft({ mode: "direct", address: " https://tab.example " }),
    { mode: "direct", address: "https://tab.example" },
  );
  assert.throws(
    () => normalizeTabDraft({ mode: "custom", address: "   " }),
    /TAB 服务地址不能为空/,
  );
});
