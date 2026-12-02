import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

const loadFamily = () => loader.load("/src/shared/utils/modelFamily.ts");

test("MODEL_FAMILIES contains the exact 10 canonical options", async () => {
  const { MODEL_FAMILIES } = await loadFamily();
  assert.deepEqual(MODEL_FAMILIES, [
    "default",
    "openai",
    "claude",
    "deepseek",
    "gemini",
    "grok",
    "kimi",
    "glm",
    "qwen",
    "minimax",
  ]);
});

test("inferModelFamily prioritizes model_id over relay path and falls back to official hosts", async () => {
  const { inferModelFamily } = await loadFamily();
  assert.equal(inferModelFamily("deepseek-v4-pro", "https://relay.example.com/anthropic"), "deepseek");
  assert.equal(inferModelFamily("glm-5.3", "https://open.bigmodel.cn/api/anthropic"), "glm");
  assert.equal(inferModelFamily("k3", "https://api.kimi.com/coding"), "kimi");
  assert.equal(inferModelFamily("kimi-k2.7-code", "https://relay.example.com/openai"), "kimi");
  assert.equal(inferModelFamily("gpt-5.3-codex", "https://relay.example.com/v1"), "openai");
  assert.equal(inferModelFamily("o3-mini", "https://relay.example.com/v1"), "openai");
  assert.equal(inferModelFamily("qwen3.8-max", "https://relay.example.com/v1"), "qwen");
  assert.equal(inferModelFamily("MiniMax-M3", "https://api.minimaxi.com/anthropic"), "minimax");
  assert.equal(inferModelFamily("claude-sonnet-4-5", "https://relay.example.com/v1"), "claude");
  assert.equal(inferModelFamily("gemini-3-flash", "https://relay.example.com/v1"), "gemini");
  assert.equal(inferModelFamily("grok-4.7", "https://relay.example.com/v1"), "grok");
  // Official host fallback when model_id is custom alias
  assert.equal(inferModelFamily("custom-alias", "https://api.deepseek.com/v1"), "deepseek");
  assert.equal(inferModelFamily("custom-alias", "https://api.anthropic.com"), "claude");
  // Non-official relay with unknown model_id stays default
  assert.equal(inferModelFamily("custom-alias", "https://relay.example.com/anthropic"), "default");
  assert.equal(inferModelFamily("foo3-model", "https://relay.example.com/v1"), "default");
});
