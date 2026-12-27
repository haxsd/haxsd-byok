import assert from "node:assert/strict";
import test from "node:test";
import { installBrowserDoubles, startModuleLoader } from "./harness.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());
const view = () => loader.load("/src/features/settings/webSearchView.ts");

const provider = (id, extra = {}) => ({
  id,
  name: id,
  kind: "api",
  requires_key: false,
  keyless_allowed: true,
  accepts_key: false,
  key_configured: false,
  enabled: false,
  docs_url: "https://example.com",
  default_enabled: false,
  ...extra,
});

test("saved state maps to an empty draft and is not dirty", async () => {
  const { draftFromSaved, isDraftDirty, buildSettingsInput } = await view();
  const saved = { strategy: "multiple", enabled: ["bing", "wikipedia"], single_provider: null };
  const draft = draftFromSaved(saved);
  assert.deepEqual(draft, { strategy: "multiple", enabled: ["bing", "wikipedia"], single_provider: null, keys: {}, clear_keys: [] });
  assert.equal(isDraftDirty(saved, draft), false);
  assert.deepEqual(buildSettingsInput(draft), { strategy: "multiple", enabled: ["bing", "wikipedia"], single_provider: null });
});

test("toggle / strategy / preferred engine changes show as dirty; order-insensitive enabled compare", async () => {
  const { draftFromSaved, isDraftDirty } = await view();
  const saved = { strategy: "multiple", enabled: ["bing", "wikipedia"], single_provider: null };
  const draft = draftFromSaved(saved);
  assert.equal(isDraftDirty(saved, { ...draft, enabled: ["wikipedia", "bing"] }), false, "same set in other order is not dirty");
  assert.equal(isDraftDirty(saved, { ...draft, enabled: ["bing"] }), true);
  assert.equal(isDraftDirty(saved, { ...draft, enabled: [] }), true);
  assert.equal(isDraftDirty(saved, { ...draft, strategy: "single" }), true);
  assert.equal(isDraftDirty(saved, { ...draft, single_provider: "bing" }), true);
});

test("disabled-all draft serialises to an empty enabled list and no single provider", async () => {
  const { buildSettingsInput } = await view();
  const input = buildSettingsInput({ strategy: "multiple", enabled: [], single_provider: null, keys: {}, clear_keys: [] });
  assert.deepEqual(input.enabled, []);
  assert.equal("keys" in input, false);
  assert.equal("clear_keys" in input, false);
});

test("empty typed keys are not sent; non-empty trimmed keys are; clear_keys only when explicit", async () => {
  const { buildSettingsInput } = await view();
  const base = { strategy: "single", enabled: ["tinyfish"], single_provider: "tinyfish", clear_keys: [] };
  assert.equal("keys" in buildSettingsInput({ ...base, keys: { tinyfish: "   " } }), false);
  assert.equal("keys" in buildSettingsInput({ ...base, keys: { tinyfish: "" } }), false);
  const withKey = buildSettingsInput({ ...base, keys: { tinyfish: "  tf-key  ", firecrawl: "" }, clear_keys: [] });
  assert.deepEqual(withKey.keys, { tinyfish: "tf-key" });
  assert.equal("clear_keys" in withKey, false);
  const clearing = buildSettingsInput({ ...base, keys: {}, clear_keys: ["tinyfish"] });
  assert.deepEqual(clearing.clear_keys, ["tinyfish"]);
  assert.equal("keys" in clearing, false);
});

test("key badges reflect requires_key / key_configured / accepts_key", async () => {
  const { keyBadgeKey: keyBadge } = await view();
  assert.equal(keyBadge(provider("bing")).text, "无需 Key");
  assert.equal(keyBadge(provider("tinyfish", { requires_key: true, accepts_key: true, keyless_allowed: false })).text, "需要 API Key");
  assert.deepEqual(keyBadge(provider("tinyfish", { requires_key: true, accepts_key: true, keyless_allowed: false })).tone, "warn");
  assert.equal(keyBadge(provider("tinyfish", { requires_key: true, accepts_key: true, key_configured: true })).text, "Key 已保存");
  assert.equal(keyBadge(provider("anysearch", { accepts_key: true, keyless_allowed: true })).text, "可匿名使用");
  assert.equal(keyBadge(provider("anysearch", { accepts_key: true, keyless_allowed: true, key_configured: true })).text, "Key 已保存");
});

test("single-engine candidates are enabled AND (keyless or key saved)", async () => {
  const { singleCandidates } = await view();
  const providers = [
    provider("bing"),
    provider("wikipedia"),
    // 付费 API：未保存 Key 时不可用，即使已开启也不能成为优先引擎。
    provider("tinyfish", { requires_key: true, accepts_key: true, keyless_allowed: false }),
    // 可匿名 API：无 Key 也可用。
    provider("anysearch", { accepts_key: true, keyless_allowed: true }),
    // 已开启但不在草稿 enabled 里的引擎不出现。
    provider("duckduckgo", { enabled: true }),
  ];
  const draft = { strategy: "single", enabled: ["bing", "tinyfish", "anysearch"], single_provider: null, keys: {}, clear_keys: [] };
  assert.deepEqual(singleCandidates(providers, draft).map(p => p.id), ["bing", "anysearch"]);

  // 同一批里 tinyfish 换成"已保存 Key"：它现在可以出现在优先引擎候选里。
  const withKey = providers.map(p => p.id === "tinyfish" ? { ...p, key_configured: true } : p);
  assert.deepEqual(singleCandidates(withKey, draft).map(p => p.id), ["bing", "tinyfish", "anysearch"]);

  // 草稿里没开启的引擎即使有 Key 也不是候选。
  const disabled = { ...draft, enabled: ["wikipedia"] };
  assert.deepEqual(singleCandidates(withKey, disabled).map(p => p.id), ["wikipedia"]);
  // 全部关闭 -> 空候选，面板显示"请先启用"。
  assert.deepEqual(singleCandidates(withKey, { ...draft, enabled: [] }), []);
});

test("providers group into general / structured / commercial and names/tinyfish fall back to id", async () => {
  const { groupProviders, providerDisplayName, providerGroup, PROVIDER_GROUPS } = await view();
  const providers = [
    provider("bing", { kind: "html" }),
    provider("wikipedia", { kind: "json" }),
    provider("tinyfish", { kind: "api", requires_key: true }),
    provider("opencode", { kind: "api", requires_key: true }),
    provider("duckduckgo_lite", { kind: "html" }),
    provider("stackoverflow", { kind: "json" }),
    provider("unknown_new_engine", { kind: "api" }),
  ];
  const groups = groupProviders(providers);
  assert.deepEqual(groups.map(g => g.id), PROVIDER_GROUPS.map(g => g.id));
  assert.deepEqual(groups.find(g => g.id === "general").providers.map(p => p.id), ["bing", "duckduckgo_lite"]);
  assert.deepEqual(groups.find(g => g.id === "structured").providers.map(p => p.id), ["wikipedia", "stackoverflow"]);
  assert.deepEqual(groups.find(g => g.id === "commercial").providers.map(p => p.id), ["tinyfish", "opencode", "unknown_new_engine"]);
  assert.equal(providerGroup({ id: "google", kind: "html" }), "general");
  assert.equal(providerGroup({ id: "whatever", kind: "html" }), "structured");
  assert.equal(providerDisplayName({ id: "tinyfish", name: "tinyfish" }), "TinyFish Search");
  assert.equal(providerDisplayName({ id: "duckduckgo_lite", name: "x" }), "DuckDuckGo Lite");
  assert.equal(providerDisplayName({ id: "brand-new", name: "Brand New" }), "Brand New");
});
