// 命令面板的默认列表与调用行文字（17/P3-5、17/P3-6）。
//
// P3-5：空查询默认列表要列全除调用记录外的所有命令，包括全部模型和全部系统设置子项，
// 不能再被固定条数或按组名额截断。
// P3-6：调用行的 hint 直接印数据库状态（completed），绕开全仓统一的 callStatusLabel。

import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

const palette = async () => {
  const { commandPaletteCommands } = await loader.load("/src/shell/commandPaletteCommands.ts");
  const matches = await loader.load("/src/shell/commandPaletteMatches.ts");
  const calls = [
    { call_id: "call-1", display_name: "第一次调用", model_id: "mock-gpt", conversation_id: "conv-1", created_at_ms: Date.UTC(2026, 7, 27, 8, 0, 0), status: "completed" },
    { call_id: "call-2", display_name: "第二次调用", model_id: "mock-gpt", conversation_id: "conv-2", created_at_ms: Date.UTC(2026, 7, 27, 8, 1, 0), status: "failed" },
  ];
  const models = [{ model_hash: "mock-gpt", model_id: "gpt-5.2", display_name: "GPT-5.2", base_url: "https://api.openai.com" }];
  const commands = commandPaletteCommands({
    calls,
    models,
    locale: "zh-CN",
    theme: "midnight",
    navigate: () => {},
    close: () => {},
  });
  return { commands, ...matches, calls, commandPaletteCommands };
};

test("the empty-query list shows every non-call command including all models and settings", async () => {
  const { commands, calls, emptyQueryMatches, commandPaletteCommands } = await palette();

  const rows = emptyQueryMatches(commands);
  const groups = new Set(rows.map((command) => command.group));
  const expected = commands.filter((command) => !command.id.startsWith("call-"));

  assert.deepEqual(
    rows.map((command) => command.id),
    expected.map((command) => command.id),
    "默认列表列全非调用命令，不截断",
  );
  assert.ok(groups.has("模型"));
  assert.ok(groups.has("系统设置"));
  assert.ok(groups.has("页面"));
  assert.ok(groups.has("动作"));
  assert.equal(
    rows.filter((command) => command.id.startsWith("settings-")).length,
    6,
    "全部系统设置子项都要出现在默认列表里",
  );
  assert.equal(
    rows.some((command) => command.id.startsWith("call-")),
    false,
    "调用记录可能有几百条，默认列表不列",
  );

  // 模型库有很多模型时也要全部列出。
  const manyModels = Array.from({ length: 16 }, (_, index) => ({
    model_hash: `model-${index}`,
    model_id: `model-id-${index}`,
    display_name: `Model ${index}`,
    base_url: "https://api.example.com",
  }));
  const rich = emptyQueryMatches(commandPaletteCommands({
    calls,
    models: manyModels,
    locale: "zh-CN",
    theme: "midnight",
    navigate: () => {},
    close: () => {},
  }));
  assert.equal(
    rich.filter((command) => command.id.startsWith("model-")).length,
    16,
    "16 个模型命令全部出现在默认列表",
  );

  // 渲染按相邻项合并分组标题：同一个组必须连着出现。
  const seen = [];
  for (const command of rows) {
    if (seen.at(-1) !== command.group) seen.push(command.group);
  }
  assert.equal(new Set(seen).size, seen.length, "同一组的命令不能被别的组隔开");
});

test("a query still ranks by score and keeps the fuzzy behaviour", async () => {
  const { commands, paletteMatches } = await palette();

  const hit = paletteMatches(commands, "call-1");
  assert.equal(hit[0]?.id, "call-call-1", "按 ID 搜索要命中那一条调用");

  const fuzzy = paletteMatches(commands, "gpt5");
  assert.ok(fuzzy.length > 0, "连续字符命中仍然有效");
});

test("the call row shows the shared status label, not the database value", async () => {
  const { commands, calls } = await palette();
  const { callStatusLabel } = await loader.load("/src/shared/utils/callStatus.ts");

  const completed = commands.find((command) => command.id === `call-${calls[0].call_id}`);
  const failed = commands.find((command) => command.id === `call-${calls[1].call_id}`);

  assert.match(completed.hint, new RegExp(callStatusLabel("completed")));
  assert.doesNotMatch(completed.hint, /completed/, "中文界面上不该出现数据库里的英文状态");
  assert.match(failed.hint, new RegExp(callStatusLabel("failed")));
  assert.doesNotMatch(failed.hint, /· failed$/);
});

test("visual grouping flattens cross-group matches in display order with contiguous indices", async () => {
  const { commands, paletteMatches, groupPaletteMatches } = await palette();

  assert.ok(commands.length >= 4, "need commands to construct a cross-group list");
  // 构造含多个分组的混合列表，确认同组连续且 ordered 与 DOM 视觉顺序一致。
  const mixed = [
    { ...commands[0], id: "a1", group: "页面", label: "页面 A" },
    { ...commands[0], id: "b1", group: "模型", label: "模型 B" },
    { ...commands[0], id: "a2", group: "页面", label: "页面 A2" },
    { ...commands[0], id: "c1", group: "系统设置", label: "设置 C" },
  ];
  const { groups, ordered } = groupPaletteMatches(mixed);
  assert.deepEqual(groups.map((section) => section.group), ["页面", "模型", "系统设置"]);
  assert.deepEqual(ordered.map((command) => command.id), ["a1", "a2", "b1", "c1"]);
  const flattenedFromGroups = groups.flatMap((section) => section.items.map(({ command, index }) => ({ id: command.id, index })));
  assert.deepEqual(
    flattenedFromGroups,
    ordered.map((command, index) => ({ id: command.id, index })),
    "ordered index matches visual DOM order",
  );
});
