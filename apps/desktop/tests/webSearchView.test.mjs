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
  assert.equal("custom_providers" in input, false);
});

test("empty typed keys are not sent; non-empty trimmed keys are; clear_keys only when explicit", async () => {
  const { buildSettingsInput } = await view();
  const base = { strategy: "single", enabled: ["tavily"], single_provider: "tavily", clear_keys: [] };
  assert.equal("keys" in buildSettingsInput({ ...base, keys: { tavily: "   " } }), false);
  assert.equal("keys" in buildSettingsInput({ ...base, keys: { tavily: "" } }), false);
  const withKey = buildSettingsInput({ ...base, keys: { tavily: "  tv-key  ", firecrawl: "" }, clear_keys: [] });
  assert.deepEqual(withKey.keys, { tavily: "tv-key" });
  assert.equal("clear_keys" in withKey, false);
  const clearing = buildSettingsInput({ ...base, keys: {}, clear_keys: ["tavily"] });
  assert.deepEqual(clearing.clear_keys, ["tavily"]);
  assert.equal("keys" in clearing, false);
});

test("custom_providers passes through buildSettingsInput when supplied", async () => {
  const { buildSettingsInput } = await view();
  const custom = { id: "custom:searxng", name: "SearXNG", method: "GET", url: "http://127.0.0.1:8080/search?q={query}", auth_header: "", auth_prefix: "", body_template: "", items_path: "/results", title_path: "/title", link_path: "/url", snippet_path: "/content" };
  const input = buildSettingsInput({ strategy: "multiple", enabled: ["custom:searxng"], single_provider: null, keys: {}, clear_keys: [], custom_providers: [custom] });
  assert.deepEqual(input.custom_providers, [custom]);
});

test("key badges reflect requires_key / key_configured / accepts_key", async () => {
  const { keyBadgeKey: keyBadge } = await view();
  assert.equal(keyBadge(provider("bing")).text, "无需 Key");
  assert.equal(keyBadge(provider("tavily", { requires_key: true, accepts_key: true, keyless_allowed: false })).text, "需要 API Key");
  assert.deepEqual(keyBadge(provider("tavily", { requires_key: true, accepts_key: true, keyless_allowed: false })).tone, "warn");
  assert.equal(keyBadge(provider("tavily", { requires_key: true, accepts_key: true, key_configured: true })).text, "Key 已保存");
  assert.equal(keyBadge(provider("custom:anon", { requires_key: false, accepts_key: true, keyless_allowed: true, custom: true })).text, "可匿名使用");
  assert.equal(keyBadge(provider("custom:anon", { requires_key: false, accepts_key: true, keyless_allowed: true, key_configured: true, custom: true })).text, "Key 已保存");
});

test("single-engine candidates are enabled AND (keyless or key saved)", async () => {
  const { singleCandidates } = await view();
  const providers = [
    provider("bing"),
    provider("wikipedia"),
    provider("tavily", { requires_key: true, accepts_key: true, keyless_allowed: false }),
    provider("custom:searxng", { requires_key: false, accepts_key: false, keyless_allowed: true, custom: true }),
    provider("baidu"),
  ];
  const draft = { strategy: "single", enabled: ["bing", "tavily", "custom:searxng"], single_provider: null, keys: {}, clear_keys: [] };
  assert.deepEqual(singleCandidates(providers, draft).map(p => p.id), ["bing", "custom:searxng"]);

  const withKey = providers.map(p => p.id === "tavily" ? { ...p, key_configured: true } : p);
  assert.deepEqual(singleCandidates(withKey, draft).map(p => p.id), ["bing", "tavily", "custom:searxng"]);

  const disabled = { ...draft, enabled: ["wikipedia"] };
  assert.deepEqual(singleCandidates(withKey, disabled).map(p => p.id), ["wikipedia"]);
  assert.deepEqual(singleCandidates(withKey, { ...draft, enabled: [] }), []);
});

test("providers group into general / structured / commercial / custom and removed providers are pruned", async () => {
  const { groupProviders, providerDisplayName, providerGroup, PROVIDER_GROUPS } = await view();
  const providers = [
    provider("bing", { kind: "html" }),
    provider("wikipedia", { kind: "json" }),
    provider("tavily", { kind: "api", requires_key: true }),
    provider("firecrawl", { kind: "api", requires_key: true }),
    provider("custom:searxng", { kind: "api", custom: true }),
    provider("duckduckgo_lite", { kind: "html" }),
    provider("stackoverflow", { kind: "json" }),
    provider("unknown_new_engine", { kind: "api" }),
  ];
  const groups = groupProviders(providers);
  assert.deepEqual(groups.map(g => g.id), ["general", "structured", "commercial", "custom"]);
  assert.deepEqual(groups.map(g => g.id), PROVIDER_GROUPS.map(g => g.id));
  assert.deepEqual(groups.find(g => g.id === "general").providers.map(p => p.id), ["bing", "duckduckgo_lite"]);
  assert.deepEqual(groups.find(g => g.id === "structured").providers.map(p => p.id), ["wikipedia", "stackoverflow"]);
  assert.deepEqual(groups.find(g => g.id === "commercial").providers.map(p => p.id), ["tavily", "firecrawl", "unknown_new_engine"]);
  assert.deepEqual(groups.find(g => g.id === "custom").providers.map(p => p.id), ["custom:searxng"]);
  assert.equal(providerGroup({ id: "bing", kind: "html" }), "general");
  assert.equal(providerGroup({ id: "brave", kind: "html" }), "general");
  assert.equal(providerGroup({ id: "baidu", kind: "html" }), "general");
  assert.equal(providerGroup({ id: "whatever", kind: "html" }), "structured");
  assert.equal(providerGroup({ id: "custom:my-api", kind: "api" }), "custom");
  assert.equal(providerDisplayName({ id: "tavily", name: "tavily" }), "Tavily");
  assert.equal(providerDisplayName({ id: "duckduckgo_lite", name: "x" }), "DuckDuckGo Lite");
  assert.equal(providerDisplayName({ id: "custom:foo", name: "My Foo" }), "My Foo");
  assert.equal(providerDisplayName({ id: "brand-new", name: "Brand New" }), "Brand New");
});

test("custom provider presets and slugifyCustomId generate valid non-colliding drafts", async () => {
  const { createCustomProviderPreset, slugifyCustomId, validateCustomProviderDraft } = await view();
  assert.equal(slugifyCustomId("My Search API", []), "custom:my-search-api");
  assert.equal(slugifyCustomId("", []), "custom:api");
  assert.equal(slugifyCustomId("SearXNG", ["custom:searxng"]), "custom:searxng-2");
  assert.equal(slugifyCustomId("SearXNG", ["custom:searxng", "custom:searxng-2"]), "custom:searxng-3");

  const postPreset = createCustomProviderPreset("standard_post", ["custom:custom-search-api"]);
  assert.equal(postPreset.method, "POST");
  assert.equal(postPreset.id, "custom:custom-search-api-2");
  assert.equal(postPreset.auth_prefix, "Bearer ");
  assert.equal(validateCustomProviderDraft(postPreset, ["custom:custom-search-api"], null), null);

  const searxPreset = createCustomProviderPreset("searxng", []);
  assert.equal(searxPreset.method, "GET");
  assert.equal(searxPreset.url, "http://127.0.0.1:8080/search?q={query}&format=json");
  assert.equal(searxPreset.auth_header, "");
  assert.equal(searxPreset.snippet_path, "/content");
  assert.equal(validateCustomProviderDraft(searxPreset, [], null), null);
});

test("validateCustomProviderDraft catches invalid fields matching backend constraints", async () => {
  const { createCustomProviderPreset, validateCustomProviderDraft } = await view();
  const base = createCustomProviderPreset("standard_post", []);
  const check = (patch, editingId = null) => validateCustomProviderDraft({ ...base, ...patch }, ["custom:existing"], editingId)?.code;

  assert.equal(check({ id: "bad_id" }), "id_prefix");
  assert.equal(check({ id: "custom:Bad ID" }), "id_suffix");
  assert.equal(check({ id: "custom:existing" }), "id_duplicate");
  assert.equal(check({ id: "custom:existing" }, "custom:existing"), undefined, "editing same id is allowed");
  assert.equal(check({ name: "   " }), "name");
  assert.equal(check({ url: "ftp://example.com" }), "url");
  assert.equal(check({ method: "GET", url: "https://api.example.com/v1", body_template: "" }), "get_missing_query");
  assert.equal(check({ auth_header: "host" }), "header_reserved");
  assert.equal(check({ auth_header: "content-type" }), "header_reserved");
  assert.equal(check({ auth_header: "bad header" }), "header_invalid");
  assert.equal(check({ auth_prefix: "Bearer\r\n" }), "prefix_invalid");
  assert.equal(check({ body_template: "{bad json" }), "post_body_json");
  assert.equal(check({ body_template: '["{{query}}"]' }), "post_body_object");
  assert.equal(check({ body_template: '{"query": "plain"}' }), "post_body_missing_query");
  assert.equal(check({ body_template: JSON.stringify({ query: "{{query}}", pad: "a".repeat(17 * 1024) }) }), "post_body_oversized");
  assert.equal(check({ items_path: "results" }), "items_path");
  assert.equal(check({ link_path: "url" }), "link_path");
  assert.equal(check({ title_path: "title" }), "title_path");
  assert.equal(check({ snippet_path: "snippet" }), "snippet_path");
});
