// 概览时间范围弹窗里的「客户端」筛选：单选，落到 `/overview?client_source=…`。
//
// 区间概览和费用估算走的是两套请求（一个按范围分桶、一个按小时取数），任何一边漏带客户端
// 都会出现「指标按 Grok Build 算、费用按全部客户端算」的错口径。这一组用例把请求边界钉住。

import assert from "node:assert/strict";
import test from "node:test";
import { API_ROOT, installBrowserDoubles, startModuleLoader } from "./harness.mjs";
import { installAppBackend } from "./appBackend.mjs";

installBrowserDoubles();
const loader = await startModuleLoader();
test.after(() => loader.close());

function overviewFixture() {
  return {
    metrics: { llm_calls: 0, successful_calls: 0, failed_calls: 0, token_usage: 0, prompt_tokens: 0, input_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0, output_tokens: 0 },
    token_usage_granularity: "hour",
    token_usage_series: [],
  };
}

const query = (request) => Object.fromEntries(new URLSearchParams(request.search));

test("the range overview sends the chosen client as client_source", async () => {
  const { backend } = installAppBackend();
  backend.route("GET", `${API_ROOT}/overview`, () => ({ body: overviewFixture() }));
  const { requestRangeOverview } = await loader.load("/src/features/home/overview/rangeOverviewRequest.ts");

  const settled = new Promise((resolve) => requestRangeOverview(
    { range: { startMs: 1_000, endMs: 2_000 }, modelHashes: [], clientSource: "cursor" },
    { onLoaded: resolve, onFailed: resolve, onSettled: () => {} },
  ));
  await settled;

  const [sent] = backend.requestsFor("GET", `${API_ROOT}/overview`);
  assert.equal(query(sent).client_source, "cursor", "选了客户端就必须带上 client_source");
  assert.equal(query(sent).start_ms, "1000");
  assert.equal(query(sent).end_ms, "2000");
});

test("no client filter means the parameter is absent, not an empty string", async () => {
  const { backend } = installAppBackend();
  backend.route("GET", `${API_ROOT}/overview`, () => ({ body: overviewFixture() }));
  const { requestRangeOverview } = await loader.load("/src/features/home/overview/rangeOverviewRequest.ts");

  const settled = new Promise((resolve) => requestRangeOverview(
    { range: { startMs: 1_000, endMs: 2_000 }, modelHashes: [] },
    { onLoaded: resolve, onFailed: resolve, onSettled: () => {} },
  ));
  await settled;

  const sent = backend.requestsFor("GET", `${API_ROOT}/overview`)[0];
  assert.equal(query(sent).client_source, undefined, "「全部客户端」不能把空串发给服务端");
});

test("the hourly cost read uses the same client filter as the range overview", async () => {
  const { backend } = installAppBackend();
  backend.route("GET", `${API_ROOT}/overview`, () => ({ body: overviewFixture() }));
  const { fetchHourlyUsage } = await loader.load("/src/features/home/metrics/peakOffPeakPricing.ts");

  const start = Date.UTC(2026, 9, 12, 2);
  await fetchHourlyUsage({ startMs: start, endMs: start + 3_600_000 }, ["hash-1"], "claude");

  const sent = backend.requestsFor("GET", `${API_ROOT}/overview`);
  assert.equal(sent.length, 1);
  assert.equal(query(sent[0]).client_source, "claude", "费用估算漏掉客户端就会按全部客户端算钱");
  assert.equal(query(sent[0]).model_hashes, JSON.stringify(["hash-1"]));
});

test("the client filter sits in the custom range dialog and is applied with the range", async () => {
  const { readFile } = await import("node:fs/promises");
  const dialog = await readFile(new URL("../src/features/home/overview/OverviewTimeRangeFilter.tsx", import.meta.url), "utf8");
  assert.match(dialog, /<Select\s*\n?\s*ariaLabel=\{t\("客户端来源"\)\}/, "弹窗里要有客户端下拉");
  assert.match(dialog, /callClientSources\.map/, "选项顺序沿用调用页的客户端列表");

  const page = await readFile(new URL("../src/features/home/HomePage.tsx", import.meta.url), "utf8");
  const apply = page.slice(page.indexOf("const applyCustom"), page.indexOf("};", page.indexOf("const applyCustom")));
  assert.match(apply, /setAppliedClient\(selectedClient\)/, "「应用」必须把弹窗里的客户端选择同步成请求口径");
  assert.match(page, /clientSource: appliedClient \|\| undefined/, "区间请求要带上已应用的客户端");
  assert.match(page, /appliedClient \|\| undefined\)/, "按小时取费用时也要带上已应用的客户端");
});
