import type {
  JsonValue,
  NetworkEventStream,
  NetworkResponse,
  PluginContext,
} from "cursor-byok:plugin";
import type { LlmRequest, ModelEvent } from "cursor-byok:provider";
import type { ResourceSnapshot } from "cursor-byok:resource";
import { antigravityProvider, isQuotaError, outputTokenLimit } from "./provider.ts";
import { RESOURCE_TYPE, resetRefreshStateForTests } from "./resources.ts";

function assert(condition: unknown, message = "assertion failed"): asserts condition {
  if (!condition) throw new Error(message);
}

function assertEquals(actual: unknown, expected: unknown): void {
  const left = JSON.stringify(actual);
  const right = JSON.stringify(expected);
  if (left !== right) throw new Error(`expected ${right}, received ${left}`);
}

type RequestInit = { body?: string; headers?: Record<string, string> };
type FetchHandler = (url: string, init?: RequestInit) => NetworkResponse | Promise<NetworkResponse>;
type StreamHandler = (url: string, init?: RequestInit) => NetworkEventStream;

function context(handlers: { fetch?: FetchHandler; stream?: StreamHandler }): PluginContext {
  return {
    network: {
      fetch: (url, init) => {
        if (!handlers.fetch) throw new Error("fetch was not expected");
        return Promise.resolve(handlers.fetch(url, init));
      },
      stream: (url, init) => {
        if (!handlers.stream) throw new Error("stream was not expected");
        return Promise.resolve(handlers.stream(url, init));
      },
    },
    integrations: { call: () => Promise.reject(new Error("integrations are not expected in this test")) },
    signal: new AbortController().signal,
  };
}

function snapshot(privateData: JsonValue): ResourceSnapshot {
  return {
    id: "resource-1",
    type: RESOURCE_TYPE,
    key: "antigravity:user-1",
    privateData,
    state: { status: "ready" },
  };
}

async function* sse(lines: string[]): AsyncGenerator<string> {
  for (const line of lines) yield line;
}

function completedStream(): NetworkEventStream {
  return {
    status: 200,
    headers: {},
    lines: sse(['data: {"response":{"candidates":[{"finishReason":"STOP"}]}}']),
  };
}

function request(): LlmRequest {
  return {
    instructions: "You are an AI coding assistant.",
    messages: [{ role: "user", content: [{ type: "text", text: "Hello" }] }],
    tools: [],
    reasoning: { enabled: true, effort: "medium" },
    latency: "standard",
    maxOutputTokens: 65536,
    cacheKey: "conv-1",
  };
}

Deno.test("provider parses usage metadata including cachedContentTokenCount as cacheReadTokens", async () => {
  let requestBody = "";
  let requestHeaders: Record<string, string> = {};
  const events: ModelEvent[] = [];

  const result = await antigravityProvider.invoke(
    {
      model: {
        id: "gemini-3.7-flash-medium",
        displayName: "Gemini 3.7 Flash Medium",
        privateData: {},
      },
      resource: snapshot({
        accessToken: "mock-access-token",
        refreshToken: "mock-refresh-token",
        expiresAt: Date.now() + 3600_000,
        projectId: "test-project-123",
      }),
      request: request(),
    },
    { emit: (event) => events.push(event) },
    context({
      stream: (url, init) => {
        assert(url.includes("/v1internal:streamGenerateContent?alt=sse"));
        requestBody = init?.body ?? "";
        requestHeaders = init?.headers ?? {};
        return {
          status: 200,
          headers: {},
          lines: sse([
            'data: {"response":{"candidates":[{"content":{"parts":[{"thought":true,"text":"Thinking..."}]}}]}}',
            'data: {"response":{"candidates":[{"content":{"parts":[{"text":"Hello world"}]}}]}}',
            'data: {"response":{"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":120,"candidatesTokenCount":15,"totalTokenCount":135,"cachedContentTokenCount":80}}}',
          ]),
        };
      },
    }),
  );

  assertEquals(result, { status: "completed" });
  assertEquals(requestHeaders["authorization"], "Bearer mock-access-token");
  assertEquals(requestHeaders.accept, "text/event-stream");
  assert(!("session-id" in requestHeaders), "Codex-only session-id header was sent");
  assert(!("thread-id" in requestHeaders), "Codex-only thread-id header was sent");
  assert(!("x-client-request-id" in requestHeaders), "request-id header was reused as cache key");
  const body = JSON.parse(requestBody) as Record<string, unknown>;
  assertEquals(body.project, "test-project-123");
  assertEquals(body.model, "gemini-3.7-flash-medium");
  assert(!("sessionId" in body), "unsupported sessionId field was sent");
  assert(!("conversationId" in body), "unsupported conversationId field was sent");

  assertEquals(events, [
    { type: "thinking-start" },
    { type: "thinking-delta", text: "Thinking..." },
    { type: "thinking-end" },
    { type: "text-start" },
    { type: "text-delta", text: "Hello world" },
    { type: "text-end" },
    {
      type: "usage",
      usage: {
        inputTokens: 120,
        outputTokens: 15,
        totalTokens: 135,
        cacheReadTokens: 80,
        cacheWriteTokens: null,
        reasoningTokens: null,
      },
    },
    { type: "done", reason: "stop" },
  ]);
});

Deno.test("isQuotaError identifies rate limits and quota exhaustion", () => {
  assert(isQuotaError("RESOURCE_EXHAUSTED: quota exceeded"));
  assert(isQuotaError("Rate limit exceeded for model"));
  assert(isQuotaError("HTTP 429 Too Many Requests"));
  assert(!isQuotaError("Invalid authorization header"));
});

Deno.test("output tokens come from the request and are clamped to the catalog limit", () => {
  assertEquals(outputTokenLimit(65536, 64000), 64000);
  assertEquals(outputTokenLimit(2048, 64000), 2048);
  assertEquals(outputTokenLimit(65536, null), 65536);
  assertEquals(outputTokenLimit(null, 64000), 64000);
  assertEquals(outputTokenLimit(null, null), 65536);
});

Deno.test("the request body carries the clamped output limit", async () => {
  let requestBody = "";
  const result = await antigravityProvider.invoke(
    {
      model: {
        id: "gemini-3.7-flash-medium",
        displayName: "Gemini 3.7 Flash Medium",
        maxOutputTokens: 64000,
        privateData: {},
      },
      resource: snapshot({
        accessToken: "mock-access-token",
        refreshToken: null,
        expiresAtMs: Date.now() + 3600_000,
        projectId: "test-project-123",
        displayName: "Fixture",
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    context({
      stream: (_url, init) => {
        requestBody = init?.body ?? "";
        return {
          status: 200,
          headers: {},
          lines: sse(['data: {"response":{"candidates":[{"finishReason":"STOP"}]}}']),
        };
      },
    }),
  );
  assertEquals(result.status, "completed");
  const body = JSON.parse(requestBody) as {
    request: { generationConfig: { maxOutputTokens: number } };
  };
  assertEquals(body.request.generationConfig.maxOutputTokens, 64000);
});

Deno.test("a revoked refresh token marks the resource invalid instead of staying ready", async () => {
  let streams = 0;
  const events: ModelEvent[] = [];
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "mock-access-token",
        refreshToken: "revoked-refresh",
        displayName: "Fixture",
        projectId: "test-project-123",
        quota: null,
      }),
      request: request(),
    },
    { emit: (event) => events.push(event) },
    context({
      fetch: () => ({
        status: 400,
        headers: {},
        body: JSON.stringify({
          error: "invalid_grant",
          error_description: "Token has been revoked.",
        }),
      }),
      stream: () => {
        streams += 1;
        return { status: 401, headers: {}, lines: sse(['{"error":"unauthorized"}']) };
      },
    }),
  );
  assertEquals(streams, 1);
  assertEquals(events, []);
  assert(result.status === "resource-error", `expected resource-error, received ${result.status}`);
  assertEquals(result.patch.state?.status, "invalid");
  assertEquals(result.patch.privateData, undefined);
});

Deno.test("a rejected access token is refreshed once and the request retried once", async () => {
  const refreshedToken = "refreshed-access-token";
  let streams = 0;
  let tokenRefreshes = 0;
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "stale-access-token",
        refreshToken: "refresh-secret",
        displayName: "Fixture",
        projectId: "test-project-123",
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    context({
      fetch: (url) => {
        if (url === "https://oauth2.googleapis.com/token") {
          tokenRefreshes += 1;
          return {
            status: 200,
            headers: {},
            body: JSON.stringify({ access_token: refreshedToken, expires_in: 3600 }),
          };
        }
        // 额度查询的失败被 refreshAccount 自己吞掉,不影响刷新结果。
        return { status: 500, headers: {}, body: "unavailable" };
      },
      stream: (_url, init) => {
        streams += 1;
        if (streams === 1) {
          return { status: 401, headers: {}, lines: sse(['{"error":"unauthorized"}']) };
        }
        assertEquals(init?.headers?.authorization, `Bearer ${refreshedToken}`);
        return {
          status: 200,
          headers: {},
          lines: sse(['data: {"response":{"candidates":[{"finishReason":"STOP"}]}}']),
        };
      },
    }),
  );
  assertEquals(streams, 2);
  assertEquals(tokenRefreshes, 1);
  assert(result.status === "completed", `expected completed, received ${result.status}`);
  assertEquals(
    (result.patch?.privateData as Record<string, unknown>).accessToken,
    refreshedToken,
  );
});

Deno.test("a transient refresh failure aborts instead of reusing the stale token", async () => {
  let streams = 0;
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "stale-access-token",
        refreshToken: "refresh-secret",
        displayName: "Fixture",
        projectId: "test-project-123",
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    context({
      fetch: () => ({ status: 503, headers: {}, body: "token service unavailable" }),
      stream: () => {
        streams += 1;
        return { status: 401, headers: {}, lines: sse(['{"error":"unauthorized"}']) };
      },
    }),
  );
  assertEquals(streams, 1);
  assert(result.status === "request-error", `expected request-error, received ${result.status}`);
});

Deno.test("an expired credential refreshes before the first request", async () => {
  resetRefreshStateForTests();
  const refreshedToken = "preflight-access-token";
  let streams = 0;
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "stale-access-token",
        refreshToken: "refresh-secret",
        displayName: "Fixture",
        projectId: "test-project-123",
        expiresAtMs: Date.now() - 1000,
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    context({
      fetch: (url) => {
        if (url === "https://oauth2.googleapis.com/token") {
          return {
            status: 200,
            headers: {},
            body: JSON.stringify({ access_token: refreshedToken, expires_in: 3600 }),
          };
        }
        return { status: 500, headers: {}, body: "unavailable" };
      },
      stream: (_url, init) => {
        streams += 1;
        assertEquals(init?.headers?.authorization, `Bearer ${refreshedToken}`);
        return {
          status: 200,
          headers: {},
          lines: sse(['data: {"response":{"candidates":[{"finishReason":"STOP"}]}}']),
        };
      },
    }),
  );
  assertEquals(streams, 1);
  assert(result.status === "completed", `expected completed, received ${result.status}`);
  assertEquals(
    (result.patch?.privateData as Record<string, unknown>).accessToken,
    refreshedToken,
  );
});

Deno.test("an expired credential with a failing refresh is never called", async () => {
  resetRefreshStateForTests();
  let streams = 0;
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "stale-access-token",
        refreshToken: "refresh-secret",
        displayName: "Fixture",
        projectId: "test-project-123",
        expiresAtMs: Date.now() - 1000,
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    context({
      fetch: () => ({ status: 503, headers: {}, body: "token service unavailable" }),
      stream: () => {
        streams += 1;
        return { status: 200, headers: {}, lines: sse([]) };
      },
    }),
  );
  assertEquals(streams, 0);
  assert(result.status === "request-error", `expected request-error, received ${result.status}`);
});

Deno.test("MAX_TOKENS is reported as length instead of a normal stop", async () => {
  const events: ModelEvent[] = [];
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "access-token",
        refreshToken: null,
        projectId: "test-project-123",
        expiresAtMs: Date.now() + 3600_000,
        quota: null,
      }),
      request: request(),
    },
    { emit: (event) => events.push(event) },
    context({
      stream: () => ({
        status: 200,
        headers: {},
        lines: sse([
          'data: {"response":{"candidates":[{"content":{"parts":[{"text":"Half an answer"}]}}]}}',
          'data: {"response":{"candidates":[{"finishReason":"MAX_TOKENS"}]}}',
        ]),
      }),
    }),
  );

  assert(result.status === "completed", `expected completed, received ${result.status}`);
  const done = events.filter((event) => event.type === "done");
  assertEquals(done, [{ type: "done", reason: "length" }]);
});

Deno.test("a safety finish reason fails the turn instead of pretending the model stopped", async () => {
  resetRefreshStateForTests();
  const events: ModelEvent[] = [];
  const endpoints: string[] = [];
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "access-token",
        refreshToken: null,
        projectId: "test-project-123",
        expiresAtMs: Date.now() + 3600_000,
        quota: null,
      }),
      request: request(),
    },
    { emit: (event) => events.push(event) },
    context({
      stream: (url) => {
        endpoints.push(url);
        return {
          status: 200,
          headers: {},
          lines: sse(['data: {"response":{"candidates":[{"finishReason":"SAFETY"}]}}']),
        };
      },
    }),
  );

  assert(
    endpoints.length === 1,
    "安全拦截已经得到上游结论，不能再换端点重发",
  );
  assert(result.status === "request-error", `expected request-error, received ${result.status}`);
  assert(result.message.includes("blocked this response"), result.message);
  assert(
    !events.some((event) => event.type === "done"),
    "a blocked response must not report a normal finish",
  );
});

Deno.test("an empty 200 stream fails instead of returning a blank answer", async () => {
  const events: ModelEvent[] = [];
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "access-token",
        refreshToken: null,
        projectId: "test-project-123",
        expiresAtMs: Date.now() + 3600_000,
        quota: null,
      }),
      request: request(),
    },
    { emit: (event) => events.push(event) },
    context({
      stream: () => ({ status: 200, headers: {}, lines: sse([]) }),
    }),
  );

  assert(result.status === "request-error", `expected request-error, received ${result.status}`);
  assert(result.message.includes("no content"), result.message);
  assert(
    !events.some((event) => event.type === "done"),
    "an empty response must not report a normal finish",
  );
});

Deno.test("replayed tool calls carry a base64 thought signature", async () => {
  let requestBody = "";
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "access-token",
        refreshToken: null,
        projectId: "test-project-123",
        expiresAtMs: Date.now() + 3600_000,
        quota: null,
      }),
      request: {
        ...request(),
        messages: [
          { role: "user", content: [{ type: "text", text: "Run it" }] },
          {
            role: "assistant",
            text: "ok",
            thinking: "",
            replayState: null,
            toolCalls: [{
              index: 0,
              callId: "call-1",
              name: "run_command",
              arguments: { command: "ls" },
            }],
          },
          {
            role: "tool",
            callId: "call-1",
            name: "run_command",
            content: "a.ts",
            isError: false,
            parts: [{ type: "text", text: "a.ts" }],
          },
        ],
      },
    },
    { emit: () => undefined },
    context({
      stream: (_url, init) => {
        requestBody = init?.body ?? "";
        return {
          status: 200,
          headers: {},
          lines: sse([
            'data: {"response":{"candidates":[{"content":{"parts":[{"text":"done"}]},"finishReason":"STOP"}]}}',
          ]),
        };
      },
    }),
  );

  assert(result.status === "completed", `expected completed, received ${result.status}`);
  const body = JSON.parse(requestBody) as {
    request?: { contents?: Array<{ role: string; parts: Array<Record<string, unknown>> }> };
  };
  const model = body.request?.contents?.find((item) => item.role === "model");
  assert(model, "the assistant turn must be replayed");
  const call = model.parts.find((part) => "functionCall" in part);
  assert(call, "the tool call must be replayed");
  const signature = call.thoughtSignature;
  assert(typeof signature === "string", "the tool call must carry a thoughtSignature");
  assertEquals(atob(signature), "skip_thought_signature_validator");
});

/** 端点回退只针对"这个端点挂了"；上游明确的 4xx 换端点重发只会变成重复请求。 */
Deno.test("a 400 from the first endpoint is not replayed on the fallback", async () => {
  resetRefreshStateForTests();
  const endpoints: string[] = [];
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "access-token",
        refreshToken: null,
        projectId: "test-project-123",
        expiresAtMs: Date.now() + 3600_000,
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    context({
      stream: (url) => {
        endpoints.push(url);
        return { status: 400, headers: {}, lines: sse(['{"error":"invalid argument"}']) };
      },
    }),
  );
  assertEquals(endpoints.length, 1);
  assertEquals(result.status, "request-error");
});

Deno.test("a 429 from the first endpoint starts the cooldown instead of retrying", async () => {
  resetRefreshStateForTests();
  const endpoints: string[] = [];
  const before = Date.now();
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "access-token",
        refreshToken: null,
        projectId: "test-project-123",
        expiresAtMs: Date.now() + 3600_000,
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    context({
      stream: (url) => {
        endpoints.push(url);
        return {
          status: 429,
          headers: { "retry-after": "120" },
          lines: sse(['{"error":"RESOURCE_EXHAUSTED: quota exceeded"}']),
        };
      },
    }),
  );
  assertEquals(endpoints.length, 1);
  assertEquals(result.status, "resource-error");
  assertEquals(result.patch?.state?.status, "cooling");
  const quota = (result.patch?.privateData as Record<string, unknown>).quota as {
    coolingUntilMs: number;
  };
  assert(
    quota.coolingUntilMs >= before + 119_000,
    `429 的 Retry-After: 120 必须驱动冷却窗口，实际到 ${quota.coolingUntilMs - before}ms`,
  );
});

/** 空 `data:` 是流里的心跳，不能当成流结束，否则后面所有正文都会丢。 */
Deno.test("an empty data heartbeat does not truncate the stream", async () => {
  resetRefreshStateForTests();
  const events: ModelEvent[] = [];
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "access-token",
        refreshToken: null,
        projectId: "test-project-123",
        expiresAtMs: Date.now() + 3600_000,
        quota: null,
      }),
      request: request(),
    },
    { emit: (event) => events.push(event) },
    context({
      stream: () => ({
        status: 200,
        headers: {},
        lines: sse([
          "data:",
          "data: ",
          'data: {"response":{"candidates":[{"content":{"parts":[{"text":"hello"}]}}]}}',
          'data: {"response":{"candidates":[{"finishReason":"STOP"}]}}',
        ]),
      }),
    }),
  );
  assertEquals(result.status, "completed");
  const text = events.filter((event) => event.type === "text-delta")
    .map((event) => (event as { text: string }).text).join("");
  assertEquals(text, "hello");
});

/** 上游回显的请求头与令牌不能落到调用记录里，超大错误页也不能整份读进内存。 */
Deno.test("an oversized error page is truncated and redacted", async () => {
  resetRefreshStateForTests();
  const filler = "x".repeat(70 * 1024);
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "access-token",
        refreshToken: null,
        projectId: "test-project-123",
        expiresAtMs: Date.now() + 3600_000,
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    context({
      stream: () => ({
        status: 400,
        headers: {},
        lines: sse([
          `{"error":"bad","authorization":"Bearer ya29.secret-token","refresh_token":"1//secret",` +
          `"padding":"${filler}"}`,
        ]),
      }),
    }),
  );
  assert(result.status === "request-error", `expected request-error, received ${result.status}`);
  assert(!result.message.includes("ya29.secret-token"), "the bearer token must be redacted");
  assert(!result.message.includes("1//secret"), "the refresh token must be redacted");
  assert(result.message.includes("[redacted]"), "the redaction must be visible");
  assert(result.message.includes("…[truncated]"), "the body must be truncated");
});

/** 刷新到的凭据必须在刷新成功的那一刻落盘，而不是等这次调用顺利结束。 */
Deno.test("a refreshed credential is persisted before the request can fail", async () => {
  resetRefreshStateForTests();
  const persisted: JsonValue[] = [];
  const result = await antigravityProvider.invoke(
    {
      model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
      resource: snapshot({
        accessToken: "stale-access-token",
        refreshToken: "refresh-secret",
        displayName: "Fixture",
        projectId: "test-project-123",
        expiresAtMs: Date.now() - 1000,
        quota: null,
      }),
      request: request(),
    },
    { emit: () => {} },
    {
      ...context({
        fetch: (url) => {
          if (url === "https://oauth2.googleapis.com/token") {
            return {
              status: 200,
              headers: {},
              body: JSON.stringify({
                access_token: "fresh-access-token",
                refresh_token: "refresh-new",
                expires_in: 3600,
              }),
            };
          }
          return { status: 500, headers: {}, body: "unavailable" };
        },
        // 流式请求失败：凭据的落盘不能跟这次调用的结果绑定。
        stream: () => ({ status: 500, headers: {}, lines: sse(['{"error":"upstream down"}']) }),
      }),
      persistResourcePatch: (patch) => {
        persisted.push(patch.privateData as JsonValue);
        return Promise.resolve();
      },
    },
  );
  assert(result.status !== "completed", "the turn must fail");
  assertEquals(persisted.length, 1);
  assertEquals((persisted[0] as Record<string, unknown>).refreshToken, "refresh-new");
});

/**
 * 发起者被取消时它的刷新请求会跟着失败；共用同一账号刷新的另一个请求不能认领
 * 这个 `aborted`，而要拿自己的上下文重发一次，否则账号再也换不到新凭据。
 */
Deno.test("a cancelled initiator does not abort a concurrent refresh", async () => {
  resetRefreshStateForTests();
  const controller = new AbortController();
  let refreshes = 0;
  const initiatingFetch: FetchHandler = (url) => {
    if (url !== "https://oauth2.googleapis.com/token") {
      return Promise.resolve({ status: 500, headers: {}, body: "quota unavailable" });
    }
    refreshes += 1;
    return new Promise<NetworkResponse>((_resolve, reject) => {
      controller.signal.addEventListener("abort", () => reject(new Error("request cancelled")), {
        once: true,
      });
    });
  };
  const survivorFetch: FetchHandler = (url) => {
    if (url !== "https://oauth2.googleapis.com/token") {
      return { status: 500, headers: {}, body: "quota unavailable" };
    }
    refreshes += 1;
    return {
      status: 200,
      headers: {},
      body: JSON.stringify({
        access_token: "fresh-access-token",
        refresh_token: "refresh-new",
        expires_in: 3600,
      }),
    };
  };
  const handlers = (fetch: FetchHandler, signal?: AbortSignal) => ({
    ...context({ fetch, stream: () => completedStream() }),
    ...(signal ? { signal } : {}),
  });
  const input = () => ({
    model: { id: "gemini-2.5-flash", displayName: "Gemini 2.5 Flash" },
    resource: snapshot({
      accessToken: "stale-access-token",
      refreshToken: "refresh-old",
      displayName: "Fixture",
      projectId: "test-project-123",
      expiresAtMs: Date.now() - 1000,
      quota: null,
    }),
    request: request(),
  });
  const cancelled = antigravityProvider.invoke(
    input(),
    { emit: () => {} },
    handlers(initiatingFetch, controller.signal),
  );
  const survivor = antigravityProvider.invoke(
    input(),
    { emit: () => {} },
    handlers(survivorFetch),
  );
  controller.abort();
  const [first, second] = await Promise.all([cancelled, survivor]);
  assertEquals(first.status, "request-error");
  assert(!first.patch, "a cancelled call must not rewrite the account state");
  assertEquals(second.status, "completed");
  assertEquals(
    (second.patch?.privateData as Record<string, unknown>).refreshToken,
    "refresh-new",
  );
  // 发起者的请求被取消、未拿到凭据；接管的并发请求自己发了一次。
  assertEquals(refreshes, 2);
});
