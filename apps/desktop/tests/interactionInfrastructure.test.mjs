// Keyboard and modal boundaries shared by every page.

import assert from "node:assert/strict";
import test from "node:test";
import { readFile } from "node:fs/promises";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

const loader = await startModuleLoader();
await loader.load("/src/shared/ui/Controls.module.scss");
installBrowserDoubles();
test.after(() => loader.close());

test("only the top modal layer may handle Escape or trap Tab", async () => {
  const { isTopModalLayer, pushModalLayer, removeModalLayer } = await loader.load("/src/shared/ui/modalLayer.ts");
  const parent = Symbol("parent");
  const child = Symbol("child");

  pushModalLayer(parent);
  pushModalLayer(child);
  assert.equal(isTopModalLayer(parent), false);
  assert.equal(isTopModalLayer(child), true);

  removeModalLayer(child);
  assert.equal(isTopModalLayer(parent), true);
  removeModalLayer(parent);
  assert.equal(isTopModalLayer(parent), false);
});

test("the calendar moves by week or weekday without creating 365 tab stops", async () => {
  const { calendarTargetIndex } = await loader.load("/src/features/home/charts/calendarNavigation.ts");
  const cells = Array.from({ length: 14 }, (_, index) => ({ row: index % 7 }));

  assert.equal(calendarTargetIndex(cells, 3, "ArrowRight"), 10);
  assert.equal(calendarTargetIndex(cells, 3, "ArrowLeft"), 0);
  assert.equal(calendarTargetIndex(cells, 3, "ArrowDown"), 4);
  assert.equal(calendarTargetIndex(cells, 3, "ArrowUp"), 2);
  assert.equal(calendarTargetIndex(cells, 3, "Home"), 0);
  assert.equal(calendarTargetIndex(cells, 3, "End"), 6);
  assert.equal(calendarTargetIndex(cells, 13, "ArrowDown"), 13, "Sunday does not wrap into the next week");
});

test("a disabled multi-select cannot be cleared through its shortcut button", async () => {
  const source = await readFile(new URL("../src/shared/ui/ModelSelect.tsx", import.meta.url), "utf8");
  const clearButton = source.slice(source.indexOf("className={styles.clear}"), source.indexOf("><Icon icon={windowCloseIcon}", source.indexOf("className={styles.clear}")));
  assert.match(clearButton, /disabled={disabled}/, "disabled select must disable the clear shortcut");
});

test("the model menu sits above its host popover, not underneath it", async () => {
  const read = (path) => readFile(new URL(path, import.meta.url), "utf8");
  const zIndex = (source, selector) => {
    const start = source.indexOf(`${selector} {`);
    assert.notEqual(start, -1, `${selector} must exist`);
    const end = source.indexOf("}", start);
    const value = source.slice(start, end).match(/z-index:\s*(\d+)/)?.[1];
    assert.ok(value, `${selector} must declare a z-index`);
    return Number(value);
  };

  const [modelSelect, select, timeRange] = await Promise.all([
    read("../src/shared/ui/ModelSelect.module.scss"),
    read("../src/shared/ui/Select.module.scss"),
    read("../src/features/home/overview/OverviewTimeRangeFilter.module.scss"),
  ]);

  assert.ok(zIndex(modelSelect, ".menu") > zIndex(timeRange, ".popover"));
  assert.ok(zIndex(modelSelect, ".menu") < 15_000, "global tooltips and notifications stay above the picker");
  // 普通下拉（例如自定义范围里的「客户端」）同样会开在弹窗里，层级低于它就会被弹窗盖住。
  assert.ok(zIndex(select, ".menu") > zIndex(timeRange, ".popover"), "a plain select opened inside a popover must paint above it");
  assert.ok(zIndex(select, ".menu") < zIndex(modelSelect, ".menu"), "the model picker keeps the top slot among dropdowns");
});

test("the pending update check compares the installed version with the requested target", async () => {
  const { pendingUpdateOutcome } = await loader.load("/src/features/settings/pendingUpdate.ts");

  assert.deepEqual(pendingUpdateOutcome("1.6.16", "1.6.17", "1.6.17"), {
    from: "1.6.16",
    to: "1.6.17",
    actual: "1.6.17",
    applied: true,
  });
  assert.equal(pendingUpdateOutcome("1.6.16", "1.6.17", "1.6.16").applied, false);
  assert.equal(pendingUpdateOutcome("1.6.16", "1.6.17", "1.6.18").applied, false, "another version is not silently claimed as the target");
});

test("modal initial focus skips close button, and floating menus stop pointerdown propagation", async () => {
  const read = (path) => readFile(new URL(path, import.meta.url), "utf8");
  const [modal, select, actionMenu] = await Promise.all([
    read("../src/shared/ui/Modal.tsx"),
    read("../src/shared/ui/Select.tsx"),
    read("../src/shared/ui/ActionMenu.tsx"),
  ]);
  assert.match(modal, /data-modal-close="true"/);
  assert.match(modal, /dataset\.modalClose !== "true"/);
  const selectOverlayMatches = select.match(/data-floating-overlay="true"[^>]*onPointerDown=\{\(event\) => event\.stopPropagation\(\)\}/g) ?? [];
  assert.ok(selectOverlayMatches.length >= 2, "both Select and Combobox menus must stop pointerdown propagation");
  assert.match(actionMenu, /onPointerDown=\{\(event\) => event\.stopPropagation\(\)\}/);
});

test("menu focus starts at the first usable item and never lands on disabled or label rows", async () => {
  const { firstMenuItemIndex, nextMenuItemIndex } = await loader.load("/src/shared/ui/ActionMenu.tsx");
  const items = [
    { id: "caption", label: "说明", type: "text" },
    { id: "disabled", label: "删除", disabled: true, onSelect: () => {} },
    { id: "edit", label: "编辑", onSelect: () => {} },
    { id: "copy", label: "复制", onSelect: () => {} },
  ];

  assert.equal(firstMenuItemIndex(items), 2, "the first focusable item skips the caption and the disabled row");
  assert.equal(nextMenuItemIndex(items, 2, 1), 3);
  assert.equal(nextMenuItemIndex(items, 3, 1), 2, "the last item wraps to the first");
  assert.equal(nextMenuItemIndex(items, 2, -1), 3, "the first item wraps backwards to the last");
  assert.equal(nextMenuItemIndex(items, -1, 1), 2, "arrow-down on a fresh menu enters at the first item");
  assert.equal(nextMenuItemIndex([{ id: "caption", label: "说明", type: "text" }], -1, 1), -1, "a menu of captions has nothing to focus");
});
