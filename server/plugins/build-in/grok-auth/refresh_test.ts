import type {
  JsonValue,
  NetworkEventStream,
  NetworkResponse,
  PluginContext,
} from "cursor-byok:plugin";
import type { LlmRequest } from "cursor-byok:provider";
import type { ResourceSnapshot } from "cursor-byok:resource";
import { grokProvider } from "./provider.ts";
import {
  AUTH_EXPIRED_MESSAGE,
  refreshAccount,
  resetRefreshStateForTests,
  RESOURCE_TYPE,
} from "./resources.ts";

const TOKEN_URL = "https://auth.x.ai/oauth2/token";

function assert(condition: unknown, message = "assertion failed"): asserts condition {
  if (!condition) throw new Error(message);
}

function assertEquals(actual: unknown, expected: unknown): void {
  const left = JSON.stringify(actual);
  const right = JSON.stringify(expected);
  if (left !== right) throw new Error(`expected ${right}, received ${left}`);
}

function jwt(payload: Record<string, unknown>): string {
  const encoded = btoa(JSON.stringify(payload)).replace(/=/g, "").replace(/\+/g, "-").replace(
    /\//g,
    "_",
  );
  return `header.${encoded}.signature`;
}

type RequestInit = { body?: string; headers?: Record<string, string> };
type FetchHandler = (url: string, init?: RequestInit) => NetworkResponse | Promise<NetworkResponse>;
type StreamHandler = (url: string, init?: RequestInit) => NetworkEventStream;

function context(
  handlers: { fetch?: FetchHandler; stream?: StreamHandler; signal?: AbortSignal },
  persisted: JsonValue[] = [],
): PluginContext {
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
    persistResourcePatch: (patch) => {
      persisted.push(patch.privateData as JsonValue);
      return Promise.resolve();
    },
    signal: handlers.signal ?? new AbortController().signal,
  };
}

function snapshot(privateData: JsonValue): ResourceSnapshot {
  return {
    id: "resource-1",
    type: RESOURCE_TYPE,
    key: "grok:acct-1",
    privateData,
    state: { status: "ready" },
  };
}

async function* sse(lines: string[]): AsyncGenerator<string> {
  for (const line of lines) yield line;
}

function request(): LlmRequest {
  return {
    instructions: "You are a coding assistant.",
    messages: [{ role: "user", content: [{ type: "text", text: "hi" }] }],
    tools: [],
    reasoning: { enabled: false, effort: null },
    latency: "standard",
    maxOutputTokens: 8_192,
    cacheKey: "conversation-1",
  };
}

function account(accessToken: string, refreshToken: string): JsonValue {
  return {
    accessToken,
    refreshToken,
    displayName: "person@example.com",
    quota: null,
  };
}

function staleToken(): string {
  return jwt({ sub: "user-1", exp: Math.floor(Date.now() / 1000) - 60 });
}

function freshToken(): string {
  return jwt({ sub: "user-1", exp: Math.floor(Date.now() / 1000) + 3600 });
}

function invoke(token: string, handlers: { fetch?: FetchHandler; stream?: StreamHandler }) {
  return grokProvider.invoke(
    {
      model: { id: "grok-4", displayName: "Grok 4" },
      resource: snapshot(account(token, "refresh-old")),
      request: request(),
    },
    { emit: () => {} },
    context(handlers),
  );
}

function completedStream(): NetworkEventStream {
  return {
    status: 200,
    headers: {},
    lines: sse([
      'data: {"choices":[{"delta":{},"finish_reason":"stop"}]}',
      "data: [DONE]",
    ]),
  };
}

function refreshResponse(accessToken: string): NetworkResponse {
  return {
    status: 200,
    headers: {},
    body: JSON.stringify({
      access_token: accessToken,
      refresh_token: "refresh-new",
      expires_in: 3600,
    }),
  };
}

Deno.test("a 401 after the preflight refresh invalidates without refreshing twice", async () => {
  resetRefreshStateForTests();
  const fresh = freshToken();
  let refreshes = 0;
  let streams = 0;
  const result = await invoke(staleToken(), {
    fetch: (url) => {
      refreshes += 1;
      assertEquals(url, TOKEN_URL);
      return refreshResponse(fresh);
    },
    stream: () => {
      streams += 1;
      return { status: 401, headers: {}, lines: sse(['{"error":"token expired"}']) };
    },
  });
  assertEquals(refreshes, 1);
  assertEquals(streams, 1);
  assert(result.status === "resource-error", `expected resource-error, received ${result.status}`);
  assertEquals(result.patch.state, { status: "invalid", message: AUTH_EXPIRED_MESSAGE });
  // 主动刷新已经换到新 refresh token,即使随后 401 也必须写回,避免下一轮重复消费旧值。
  assertEquals(
    (result.patch.privateData as Record<string, unknown>).refreshToken,
    "refresh-new",
  );
});

Deno.test("two concurrent requests share one preflight refresh and persist the rotation", async () => {
  resetRefreshStateForTests();
  const fresh = freshToken();
  const stale = staleToken();
  let refreshes = 0;
  const authorizations: string[] = [];
  const handlers = {
    fetch: async (url: string) => {
      refreshes += 1;
      assertEquals(url, TOKEN_URL);
      // 让两个请求都先进入刷新等待,证明它们共享同一个 Promise。
      await new Promise((resolve) => setTimeout(resolve, 10));
      return refreshResponse(fresh);
    },
    stream: (_url: string, init?: RequestInit) => {
      authorizations.push(init?.headers?.authorization ?? "");
      return completedStream();
    },
  };
  const result = await Promise.all([invoke(stale, handlers), invoke(stale, handlers)]);
  assertEquals(refreshes, 1);
  assertEquals(authorizations, [`Bearer ${fresh}`, `Bearer ${fresh}`]);
  for (const item of result) {
    assertEquals(item.status, "completed");
    const privateData = item.patch?.privateData as Record<string, unknown>;
    assertEquals(privateData.accessToken, fresh);
    assertEquals(privateData.refreshToken, "refresh-new");
  }
});

Deno.test("a preflight refresh and a 401 refresh share the same account flight", async () => {
  resetRefreshStateForTests();
  const fresh = freshToken();
  // 第二个请求的令牌看起来仍然有效,只有上游 401 才会触发刷新。
  const stillValid = jwt({
    sub: "still-valid-user",
    exp: Math.floor(Date.now() / 1000) + 3600,
  });
  let refreshes = 0;
  const authorizations: string[] = [];
  const handlers = {
    fetch: async (url: string) => {
      refreshes += 1;
      assertEquals(url, TOKEN_URL);
      // 预刷新先占住 single-flight,401 分支必须复用它而不是再发一次。
      await new Promise((resolve) => setTimeout(resolve, 10));
      return refreshResponse(fresh);
    },
    stream: (_url: string, init?: RequestInit) => {
      const authorization = init?.headers?.authorization ?? "";
      authorizations.push(authorization);
      return authorization === `Bearer ${stillValid}`
        ? { status: 401, headers: {}, lines: sse(['{"error":"token expired"}']) }
        : completedStream();
    },
  };
  const result = await Promise.all([
    invoke(staleToken(), handlers),
    invoke(stillValid, handlers),
  ]);
  assertEquals(refreshes, 1);
  assertEquals(authorizations.length, 3);
  assertEquals(authorizations.filter((value) => value === `Bearer ${fresh}`).length, 2);
  for (const item of result) {
    assertEquals(item.status, "completed");
    assertEquals(
      (item.patch?.privateData as Record<string, unknown>).refreshToken,
      "refresh-new",
    );
  }
});

Deno.test("a 503 refresh is retried twice while a transport error is not retried", async () => {
  resetRefreshStateForTests();
  let attempts = 0;
  const unavailable = await invoke(staleToken(), {
    fetch: () => {
      attempts += 1;
      return { status: 503, headers: {}, body: "token service unavailable" };
    },
  });
  assertEquals(attempts, 3);
  assert(
    unavailable.status === "request-error",
    `expected request-error, received ${unavailable.status}`,
  );
  assert(!unavailable.patch, "an exhausted transient refresh must not rewrite the state");

  resetRefreshStateForTests();
  attempts = 0;
  const unreachable = await invoke(staleToken(), {
    fetch: () => {
      attempts += 1;
      throw new Error("network down");
    },
  });
  assertEquals(attempts, 1);
  assert(
    unreachable.status === "request-error",
    `expected request-error, received ${unreachable.status}`,
  );
  assert(!unreachable.patch, "a transport failure must not rewrite the state");
});

Deno.test("a shared refresh failure aborts both requests without invalidating the account", async () => {
  resetRefreshStateForTests();
  const stale = staleToken();
  let refreshes = 0;
  let streams = 0;
  const handlers = {
    fetch: async (url: string) => {
      refreshes += 1;
      assertEquals(url, TOKEN_URL);
      await new Promise((resolve) => setTimeout(resolve, 10));
      throw new Error("network down");
    },
    stream: () => {
      streams += 1;
      return completedStream();
    },
  };
  const result = await Promise.all([invoke(stale, handlers), invoke(stale, handlers)]);
  assertEquals(refreshes, 1);
  assertEquals(streams, 0);
  for (const item of result) {
    assert(item.status === "request-error", `expected request-error, received ${item.status}`);
    assert(!item.patch, "a transient refresh failure must not rewrite the resource state");
  }
});

/** 刷新成功的那一刻就要落盘：请求随后失败甚至被取消，旧 refresh token 也已经作废。 */
Deno.test("a successful refresh is persisted before the request can fail", async () => {
  resetRefreshStateForTests();
  const fresh = freshToken();
  const persisted: JsonValue[] = [];
  const result = await grokProvider.invoke(
    {
      model: { id: "grok-4", displayName: "Grok 4" },
      resource: snapshot(account(staleToken(), "refresh-old")),
      request: request(),
    },
    { emit: () => {} },
    context(
      {
        fetch: () => refreshResponse(fresh),
        stream: () => ({ status: 500, headers: {}, lines: sse(['{"error":"boom"}']) }),
      },
      persisted,
    ),
  );
  assertEquals(result.status, "request-error");
  assertEquals(persisted.length, 1);
  assertEquals((persisted[0] as Record<string, unknown>).refreshToken, "refresh-new");
});

/** 普通 429 只是限流，但刷新后的新凭据必须一起写回，否则下一轮会重复消费旧 refresh token。 */
Deno.test("a rate-limited retry keeps the refreshed credential", async () => {
  resetRefreshStateForTests();
  const fresh = freshToken();
  const result = await invoke(staleToken(), {
    fetch: () => refreshResponse(fresh),
    stream: () => ({
      status: 429,
      headers: { "retry-after": "30" },
      lines: sse(['{"error":"slow down"}']),
    }),
  });
  assert(result.status === "resource-error", `expected resource-error, got ${result.status}`);
  assertEquals(result.patch?.state?.status, "cooling");
  assertEquals(
    (result.patch?.privateData as Record<string, unknown>).refreshToken,
    "refresh-new",
  );
});

/** 积分接口本身挂了不能丢掉刚刚轮换成功的凭据。 */
Deno.test("a credits lookup transport error keeps the refreshed credential", async () => {
  resetRefreshStateForTests();
  const fresh = freshToken();
  const patch = await refreshAccount(
    snapshot(account(staleToken(), "refresh-old")),
    context({
      fetch: (url) => {
        if (url === TOKEN_URL) return refreshResponse(fresh);
        throw new Error("credits endpoint unreachable");
      },
    }),
  );
  assertEquals((patch.privateData as Record<string, unknown>).refreshToken, "refresh-new");
  assert(!patch.state, "a credits transport error must not change the account state");
});

/**
 * 发起者被取消时，它的刷新请求会跟着失败；共用同一账号刷新的另一个请求不能
 * 认领这个 `aborted`，而要拿自己的上下文重发一次，否则账号再也换不到新凭据。
 */
Deno.test("a cancelled initiator does not abort a concurrent refresh", async () => {
  resetRefreshStateForTests();
  const fresh = freshToken();
  const controller = new AbortController();
  let refreshes = 0;
  // 真实宿主取消时，发起者的 network.fetch 会被直接 reject，而不只是 signal 变 aborted。
  const initiatingFetch: FetchHandler = (url) => {
    refreshes += 1;
    assertEquals(url, TOKEN_URL);
    return new Promise((_resolve, reject) => {
      controller.signal.addEventListener("abort", () => reject(new Error("request cancelled")), {
        once: true,
      });
    });
  };
  const survivorFetch: FetchHandler = (url) => {
    refreshes += 1;
    assertEquals(url, TOKEN_URL);
    return refreshResponse(fresh);
  };
  // 两个请求都为「token 已过期」进入刷新路径，才会共用同一个刷新飞行。
  const expiredStream: StreamHandler = () => ({
    status: 401,
    headers: {},
    lines: sse(['{"error":"token expired"}']),
  });
  const cancelled = grokProvider.invoke(
    {
      model: { id: "grok-4", displayName: "Grok 4" },
      resource: snapshot(account(staleToken(), "refresh-old")),
      request: request(),
    },
    { emit: () => {} },
    context({ fetch: initiatingFetch, stream: expiredStream, signal: controller.signal }),
  );
  const survivor = grokProvider.invoke(
    {
      model: { id: "grok-4", displayName: "Grok 4" },
      resource: snapshot(account(staleToken(), "refresh-old")),
      request: request(),
    },
    { emit: () => {} },
    context({ fetch: survivorFetch, stream: expiredStream }),
  );
  controller.abort();
  const [first, second] = await Promise.all([cancelled, survivor]);
  assertEquals(first.status, "request-error");
  assert(!first.patch, "a cancelled call must not rewrite the account state");
  assertEquals(second.status, "resource-error");
  assertEquals(
    (second.patch?.privateData as Record<string, unknown>).refreshToken,
    "refresh-new",
  );
  // 发起者的请求被取消、未拿到凭据；接管的并发请求自己发了一次。
  assertEquals(refreshes, 2);
});
