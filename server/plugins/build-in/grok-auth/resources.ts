import type { JsonValue, PluginContext } from "cursor-byok:plugin";
import type {
  ResourceDraft,
  ResourceImportFile,
  ResourceImportResult,
  ResourceImportSupport,
  ResourceMetric,
  ResourcePatch,
  ResourceSnapshot,
  ResourceState,
  ResourceView,
} from "cursor-byok:resource";

export const RESOURCE_TYPE = "grok-account";

const CREDITS_URL = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const ONE_HOUR_MS = 60 * 60 * 1000;

/** 设备码与刷新令牌共用同一个 xAI OAuth 客户端与交换端点。 */
export const OAUTH_CLIENT_ID = "b1a00492-073a-47ea-816f-4c329264a828";
export const OAUTH_TOKEN_URL = "https://auth.x.ai/oauth2/token";
/** 过期前 5 分钟刷新,给时钟偏差留余量。 */
const REFRESH_SKEW_MS = 5 * 60 * 1000;
/** 令牌端点明确返回 429/5xx 时最多重试 2 次;传输层错误不重试。 */
const MAX_REFRESH_RETRIES = 2;
const REFRESH_RETRY_BASE_MS = 400;
export const AUTH_EXPIRED_MESSAGE = "Grok authorization expired; sign in again";

export type AccountQuota = {
  planLabel: string | null;
  usedPercent: number | null;
  remainingPercent: number | null;
  resetAtMs: number | null;
  limitReached: boolean;
  updatedAtMs: number;
};

/** 单条 grok-account 资源的 privateData 形状。 */
export type AccountData = {
  accessToken: string;
  refreshToken: string | null;
  displayName: string;
  expiresAtMs: number | null;
  quota: AccountQuota | null;
};

export type CredentialCandidate = {
  accessToken: string;
  refreshToken: string | null;
  displayName: string | null;
  expiresAtMs?: number | null;
};

function object(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null;
}

function text(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value.trim() : null;
}

function number(value: unknown): number | null {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim()) {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

function decodeJwtPayload(token: string): Record<string, unknown> | null {
  const encoded = token.split(".")[1];
  if (!encoded) return null;
  try {
    const normalized = encoded.replace(/-/g, "+").replace(/_/g, "/");
    const padded = normalized.padEnd(Math.ceil(normalized.length / 4) * 4, "=");
    const bytes = Uint8Array.from(atob(padded), (character) => character.charCodeAt(0));
    return object(JSON.parse(new TextDecoder().decode(bytes)));
  } catch {
    return null;
  }
}

function claim(payload: Record<string, unknown> | null, key: string): string | null {
  return payload ? text(payload[key]) : null;
}

/** access token 自带的过期时间;拿不到时返回 null。 */
export function jwtExpiresAtMs(token: string): number | null {
  const exp = decodeJwtPayload(token)?.exp;
  return typeof exp === "number" && Number.isFinite(exp) ? exp * 1000 : null;
}

async function tokenFingerprint(token: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(token));
  return Array.from(
    new Uint8Array(digest).slice(0, 8),
    (byte) => byte.toString(16).padStart(2, "0"),
  ).join("");
}

export async function accountIdentity(
  accessToken: string,
): Promise<{ key: string; displayName: string }> {
  const payload = decodeJwtPayload(accessToken);
  const identity = claim(payload, "sub") ??
    claim(payload, "email") ??
    await tokenFingerprint(accessToken);
  const displayName = claim(payload, "email") ??
    claim(payload, "preferred_username") ??
    claim(payload, "name") ??
    identity;
  return { key: `grok:${identity}`, displayName };
}

export async function credentialDraft(credential: CredentialCandidate): Promise<ResourceDraft> {
  const identity = await accountIdentity(credential.accessToken);
  const data: AccountData = {
    accessToken: credential.accessToken,
    refreshToken: credential.refreshToken,
    displayName: credential.displayName ?? identity.displayName,
    expiresAtMs: credential.expiresAtMs ?? jwtExpiresAtMs(credential.accessToken),
    quota: null,
  };
  return { key: identity.key, privateData: data as unknown as JsonValue };
}

export function accountData(resource: ResourceSnapshot): AccountData {
  const data = object(resource.privateData);
  const accessToken = text(data?.accessToken);
  if (!accessToken) throw new Error("Grok account resource is missing its access token");
  return {
    accessToken,
    refreshToken: text(data?.refreshToken),
    displayName: text(data?.displayName) ?? "Grok account",
    expiresAtMs: typeof data?.expiresAtMs === "number"
      ? data.expiresAtMs
      : jwtExpiresAtMs(accessToken),
    quota: (data?.quota ?? null) as AccountQuota | null,
  };
}

export type CredentialRefresh =
  | { status: "refreshed"; data: AccountData }
  | { status: "invalid"; message: string }
  | { status: "failed"; message: string }
  | { status: "aborted"; message: string };

/**
 * access token 是否已进入刷新窗口。没有 refresh token 时不主动刷新,
 * 由调用方在 401 后决定账号状态。
 */
export function accessTokenNeedsRefresh(data: AccountData, nowMs = Date.now()): boolean {
  if (!data.refreshToken) return false;
  const expiresAtMs = data.expiresAtMs ?? jwtExpiresAtMs(data.accessToken);
  return expiresAtMs !== null && nowMs >= expiresAtMs - REFRESH_SKEW_MS;
}

function parseJsonBody(body: string): Record<string, unknown> {
  try {
    return object(JSON.parse(body)) ?? {};
  } catch {
    return {};
  }
}

/** 可取消的等待：`signal` 触发时立刻返回 false，不白等到超时。 */
function sleep(ms: number, signal?: AbortSignal): Promise<boolean> {
  if (signal?.aborted) return Promise.resolve(false);
  return new Promise((resolve) => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const onAbort = () => {
      if (timer !== undefined) clearTimeout(timer);
      resolve(false);
    };
    timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve(true);
    }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

const ABORTED_MESSAGE = "Grok token refresh was cancelled";

/**
 * 用 refresh_token 换新的 access token(`https://auth.x.ai/oauth2/token`)。
 * 只有上游明确 invalid_grant 才判定凭证失效;网络或上游临时故障返回 failed,
 * 调用方不得据此把账号标成 invalid。429/5xx 是明确的拒绝响应,按有限次数重试;
 * 传输层错误不重试,因为请求可能已被上游消费。
 */
async function refreshCredential(
  data: AccountData,
  context: PluginContext,
): Promise<CredentialRefresh> {
  const refreshToken = data.refreshToken;
  if (!refreshToken) return { status: "invalid", message: AUTH_EXPIRED_MESSAGE };
  for (let attempt = 0;; attempt += 1) {
    if (context.signal.aborted) return { status: "aborted", message: ABORTED_MESSAGE };
    let response;
    try {
      response = await context.network.fetch(OAUTH_TOKEN_URL, {
        method: "POST",
        headers: {
          accept: "application/json",
          "content-type": "application/x-www-form-urlencoded",
        },
        body: new URLSearchParams({
          grant_type: "refresh_token",
          refresh_token: refreshToken,
          client_id: OAUTH_CLIENT_ID,
        }).toString(),
      });
    } catch (error) {
      if (context.signal.aborted) return { status: "aborted", message: ABORTED_MESSAGE };
      const message = error instanceof Error ? error.message : String(error);
      return { status: "failed", message: `Grok token refresh failed: ${message}` };
    }
    const body = parseJsonBody(response.body);
    if (response.status >= 200 && response.status < 300) {
      const accessToken = text(body.access_token);
      if (!accessToken) {
        return {
          status: "failed",
          message: `Grok token refresh returned no access token (HTTP ${response.status})`,
        };
      }
      const expiresIn = number(body.expires_in);
      return {
        status: "refreshed",
        data: {
          ...data,
          accessToken,
          refreshToken: text(body.refresh_token) ?? refreshToken,
          expiresAtMs: expiresIn !== null
            ? Date.now() + expiresIn * 1000
            : jwtExpiresAtMs(accessToken),
        },
      };
    }
    const code = text(object(body.error)?.code ?? body.error) ?? "";
    const detail = text(body.error_description ?? body.message);
    if (code === "invalid_grant" || code === "invalid_token" || response.status === 401) {
      return { status: "invalid", message: AUTH_EXPIRED_MESSAGE };
    }
    if (
      (response.status === 429 || response.status >= 500) && attempt < MAX_REFRESH_RETRIES
    ) {
      if (!(await sleep(REFRESH_RETRY_BASE_MS * 2 ** attempt, context.signal))) {
        return { status: "aborted", message: ABORTED_MESSAGE };
      }
      continue;
    }
    return {
      status: "failed",
      message: `Grok token refresh failed (HTTP ${response.status}${code ? ` ${code}` : ""})${
        detail ? `: ${detail}` : ""
      }`,
    };
  }
}

/**
 * 同一账号的并发刷新共用一个 Promise。refresh token 会轮换：并发各发一次时，
 * 后到的一方拿着已经作废的旧值换回 invalid_grant，正常账号会被误标成 invalid。
 * 成功与失败都共享同一个结果，各调用方只负责回写。
 */
const refreshFlights = new Map<string, Promise<CredentialRefresh>>();

/** 本进程内每个账号最近的刷新结果，连同被它替换掉的旧令牌。 */
type CachedAccount = {
  data: AccountData;
  supersededAccessTokens: Set<string>;
  supersededRefreshTokens: Set<string>;
};

const latestAccounts = new Map<string, CachedAccount>();

/**
 * 用进程内最新凭据替换快照里**已经确认作废**的令牌。
 *
 * 只有快照恰好持有被替换掉的旧值时才覆盖：用户重新登录或导入新凭据时快照与缓存
 * 无关，不能被旧缓存顶掉。
 */
export function latestAccountData(accountKey: string, snapshot: AccountData): AccountData {
  const entry = latestAccounts.get(accountKey);
  if (!entry) return snapshot;
  const stale = entry.supersededAccessTokens.has(snapshot.accessToken) ||
    (snapshot.refreshToken !== null && entry.supersededRefreshTokens.has(snapshot.refreshToken));
  if (!stale) return snapshot;
  return {
    ...snapshot,
    accessToken: entry.data.accessToken,
    refreshToken: entry.data.refreshToken,
    expiresAtMs: entry.data.expiresAtMs,
  };
}

/** 刷新成功立刻记账并落盘：这条调用之后可能被取消或失败，等结果里回传就晚了。 */
async function rememberRefreshed(
  accountKey: string,
  previous: AccountData,
  fresh: AccountData,
  context: PluginContext,
): Promise<void> {
  const existing = latestAccounts.get(accountKey);
  const supersededAccessTokens = new Set(existing?.supersededAccessTokens ?? []);
  const supersededRefreshTokens = new Set(existing?.supersededRefreshTokens ?? []);
  supersededAccessTokens.add(previous.accessToken);
  if (previous.refreshToken) supersededRefreshTokens.add(previous.refreshToken);
  latestAccounts.set(accountKey, {
    data: fresh,
    supersededAccessTokens,
    supersededRefreshTokens,
  });
  try {
    await context.persistResourcePatch?.({ privateData: fresh as unknown as JsonValue });
  } catch {
    // 宿主未绑定资源或写入失败时不能丢掉内存里的新凭据，后续请求仍要用它。
  }
}

export async function refreshCredentialForAccount(
  accountKey: string,
  data: AccountData,
  context: PluginContext,
): Promise<CredentialRefresh> {
  for (let attempt = 0; attempt < 2; attempt += 1) {
    if (context.signal.aborted) return { status: "aborted", message: ABORTED_MESSAGE };
    const existing = refreshFlights.get(accountKey);
    if (!existing) {
      const current = latestAccountData(accountKey, data);
      return await raceWithAbort(startRefresh(accountKey, current, context), context.signal);
    }
    const waited = await raceWithAbort(existing, context.signal);
    // 共享的刷新因发起者取消而中止；本调用没取消，改用本调用的上下文重发一次。
    if (waited.status === "aborted" && !context.signal.aborted) continue;
    return waited;
  }
  return { status: "failed", message: ABORTED_MESSAGE };
}

/**
 * 发起共享刷新。飞行中记录的是网络请求本身，跟随发起者的上下文取消：
 * 发起者被取消时共享结果返回 `aborted`，其它等待者会用自己的上下文重发。
 */
function startRefresh(
  accountKey: string,
  data: AccountData,
  context: PluginContext,
): Promise<CredentialRefresh> {
  const operation: Promise<CredentialRefresh> = refreshCredential(data, context).then(
    async (result) => {
      if (result.status === "refreshed") {
        await rememberRefreshed(accountKey, data, result.data, context);
      }
      return result;
    },
    // 刷新请求本身出错（宿主取消、网络抛错）不能让飞行记录变成 rejected。
    (error) => ({
      status: "failed" as const,
      message: error instanceof Error ? error.message : String(error),
    }),
  );
  const tracked = operation.finally(() => {
    if (refreshFlights.get(accountKey) === tracked) refreshFlights.delete(accountKey);
  });
  refreshFlights.set(accountKey, tracked);
  return tracked;
}

/** 本调用取消时不再等别人的刷新；否则一直等到同一个结果。 */
function raceWithAbort(
  operation: Promise<CredentialRefresh>,
  signal: AbortSignal,
): Promise<CredentialRefresh> {
  if (signal.aborted) return Promise.resolve({ status: "aborted", message: ABORTED_MESSAGE });
  return new Promise((resolve) => {
    const onAbort = () => resolve({ status: "aborted", message: ABORTED_MESSAGE });
    signal.addEventListener("abort", onAbort, { once: true });
    operation.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
      },
      (error) => {
        signal.removeEventListener("abort", onAbort);
        resolve({
          status: "failed",
          message: error instanceof Error ? error.message : String(error),
        });
      },
    );
  });
}

/** 只给测试用：丢弃进程内刷新记录，避免用例之间互相影响。 */
export function resetRefreshStateForTests(): void {
  refreshFlights.clear();
  latestAccounts.clear();
}

function clampPercent(value: number): number {
  return Math.max(0, Math.min(100, value));
}

function resetAtMs(value: unknown): number | null {
  const numeric = number(value);
  if (numeric !== null) return numeric > 10_000_000_000 ? numeric : numeric * 1000;
  if (typeof value === "string") {
    const parsed = Date.parse(value);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

/** 解析 Grok CLI 计费接口的积分响应;creditUsagePercent 表示已用占比。 */
export function parseGrokUsage(body: unknown, nowMs = Date.now()): AccountQuota {
  const root = object(body) ?? {};
  const config = object(root.config) ?? root;
  let used = number(config.creditUsagePercent ?? config.credit_usage_percent);
  if (used === null) {
    const onDemandUsed = number(config.onDemandUsed ?? config.on_demand_used);
    const onDemandCap = number(config.onDemandCap ?? config.on_demand_cap);
    if (onDemandUsed !== null && onDemandCap !== null && onDemandCap > 0) {
      used = (onDemandUsed / onDemandCap) * 100;
    }
  }
  // 用量字段缺失时保持未知:不能当成 0 已用,否则界面会显示"额度满"。
  const remaining = used === null ? null : clampPercent(100 - used);
  const period = object(config.currentPeriod ?? config.current_period);
  return {
    planLabel: text(
      config.subscriptionTierDisplay ?? config.subscription_tier_display ??
        config.subscriptionTier ?? config.product,
    ),
    usedPercent: used === null ? null : clampPercent(used),
    remainingPercent: remaining,
    resetAtMs: resetAtMs(period?.end ?? config.billingPeriodEnd ?? config.billing_period_end),
    limitReached: remaining !== null && remaining <= 0,
    updatedAtMs: nowMs,
  };
}

export function quotaState(quota: AccountQuota | null, nowMs = Date.now()): ResourceState {
  if (!quota || !quota.limitReached) return { status: "ready" };
  if (quota.resetAtMs !== null && quota.resetAtMs <= nowMs) return { status: "ready" };
  return {
    status: "cooling",
    retryAtMs: quota.resetAtMs ?? nowMs + ONE_HOUR_MS,
    message: "Grok credits are exhausted",
  };
}

/** 额度耗尽时的资源补丁:标记积分耗尽并进入冷却,重置时间未知时回退 1 小时。 */
export function quotaExhaustedPatch(data: AccountData, nowMs = Date.now()): ResourcePatch {
  const quota: AccountQuota = {
    planLabel: data.quota?.planLabel ?? null,
    usedPercent: 100,
    remainingPercent: 0,
    resetAtMs: data.quota?.resetAtMs !== undefined && data.quota?.resetAtMs !== null &&
        data.quota.resetAtMs > nowMs
      ? data.quota.resetAtMs
      : null,
    limitReached: true,
    updatedAtMs: nowMs,
  };
  return {
    privateData: { ...data, quota } as unknown as JsonValue,
    state: quotaState(quota, nowMs),
  };
}

export function accountHeaders(data: AccountData): Record<string, string> {
  return {
    accept: "application/json",
    authorization: `Bearer ${data.accessToken}`,
    // Grok CLI 计费接口要求该头标识客户端来源。
    "x-xai-token-auth": "xai-grok-cli",
  };
}

function jwtDisplayName(token: string | null): string | null {
  if (!token) return null;
  const payload = decodeJwtPayload(token);
  return claim(payload, "email") ?? claim(payload, "preferred_username") ??
    claim(payload, "name");
}

export function presentAccount(resource: ResourceSnapshot): ResourceView {
  const data = accountData(resource);
  const metrics: ResourceMetric[] = [];
  const quota = data.quota;
  if (quota && quota.remainingPercent !== null) {
    metrics.push({
      id: "credits",
      label: { "en-US": "Credits", "zh-CN": "积分额度" },
      unit: "percent",
      value: quota.remainingPercent,
      ...(quota.resetAtMs !== null ? { resetAtMs: quota.resetAtMs } : {}),
    });
  }
  return {
    // 旧记录可能存的是账号 ID;展示时优先从 token 现算邮箱。
    displayName: jwtDisplayName(data.accessToken) ?? data.displayName,
    ...(quota?.planLabel ? { description: quota.planLabel } : {}),
    ...(metrics.length > 0 ? { metrics } : {}),
  };
}

/**
 * 刷新已成功、但随后的额度查询失败：轮换后的 refresh token 已被上游消费，必须写回，
 * 否则下一次刷新会拿旧 token 换到 invalid_grant，账号会被误标失效。
 * 额度保留旧值，账号状态不动。
 */
function keepRefreshed(data: AccountData): ResourcePatch {
  return { privateData: data as unknown as JsonValue };
}

export async function refreshAccount(
  resource: ResourceSnapshot,
  context: PluginContext,
): Promise<ResourcePatch> {
  let data = latestAccountData(resource.key, accountData(resource));
  let refreshed = false;

  if (accessTokenNeedsRefresh(data)) {
    const result = await refreshCredentialForAccount(resource.key, data, context);
    if (result.status === "invalid") {
      return { state: { status: "invalid", message: result.message } };
    }
    if (result.status !== "refreshed") throw new Error(result.message);
    data = result.data;
    refreshed = true;
  }

  let response;
  try {
    response = await context.network.fetch(CREDITS_URL, {
      method: "GET",
      headers: accountHeaders(data),
    });
  } catch (error) {
    // 刷新已经把 refresh token 轮换掉了：额度查不到也必须写回，否则账号会被误标失效。
    if (refreshed) return keepRefreshed(data);
    throw error;
  }
  // 401 只说明当前 access token 被拒;先刷新一次再判定账号失效。
  if (response.status === 401 && !refreshed && data.refreshToken) {
    const result = await refreshCredentialForAccount(resource.key, data, context);
    if (result.status === "invalid") {
      return { state: { status: "invalid", message: result.message } };
    }
    if (result.status !== "refreshed") throw new Error(result.message);
    data = result.data;
    refreshed = true;
    try {
      response = await context.network.fetch(CREDITS_URL, {
        method: "GET",
        headers: accountHeaders(data),
      });
    } catch {
      return keepRefreshed(data);
    }
  }
  if (response.status < 200 || response.status >= 300) {
    // 计费接口的 403 不证明推理令牌失效;报告查询失败但保留账号状态。
    if (response.status === 401) {
      return {
        ...(refreshed ? { privateData: data as unknown as JsonValue } : {}),
        state: { status: "invalid", message: AUTH_EXPIRED_MESSAGE },
      };
    }
    if (refreshed) return keepRefreshed(data);
    throw new Error(`Grok usage lookup failed (HTTP ${response.status}): ${response.body}`);
  }
  let body: unknown;
  try {
    body = JSON.parse(response.body);
  } catch {
    if (refreshed) return keepRefreshed(data);
    throw new Error("Grok usage lookup returned invalid JSON");
  }
  const quota = parseGrokUsage(body);
  const state = quotaState(quota);
  const rateLimited = resource.state.status === "cooling" &&
    (resource.state.retryAtMs ?? 0) > Date.now() && !data.quota?.limitReached;
  return {
    privateData: { ...data, quota } as unknown as JsonValue,
    // 额度查询成功不代表限速窗口结束;真实积分恢复仍可解除额度冷却。
    state: state.status === "ready" && rateLimited ? resource.state : state,
  };
}

function firstText(source: Record<string, unknown>, keys: string[]): string | null {
  for (const key of keys) {
    const value = text(source[key]);
    if (value) return value;
  }
  return null;
}

function collectCredentials(value: unknown, output: CredentialCandidate[]): void {
  if (Array.isArray(value)) {
    for (const item of value) collectCredentials(item, output);
    return;
  }
  const item = object(value);
  if (!item || item.disabled === true) return;
  for (const key of ["accounts", "credentials", "items"]) {
    if (Array.isArray(item[key])) {
      collectCredentials(item[key], output);
      return;
    }
  }
  const tokens = object(item.tokens) ?? item;
  const accessToken = firstText(tokens, ["access_token", "accessToken", "token", "key"]) ??
    firstText(item, ["access_token", "accessToken", "token", "key", "XAI_API_KEY"]);
  if (!accessToken) return;
  const refreshToken = firstText(tokens, ["refresh_token", "refreshToken"]) ??
    firstText(item, ["refresh_token", "refreshToken"]);
  const displayName = firstText(item, ["email", "display_name", "displayName", "name"]) ??
    firstText(tokens, ["email", "display_name", "displayName", "name"]);
  output.push({ accessToken, refreshToken, displayName });
}

export function parseCredentialFiles(files: ResourceImportFile[]): {
  credentials: CredentialCandidate[];
  warnings: string[];
} {
  const credentials: CredentialCandidate[] = [];
  const warnings: string[] = [];
  for (const file of files) {
    let content: unknown;
    try {
      content = JSON.parse(file.content);
    } catch {
      warnings.push(`${file.name}: not valid JSON`);
      continue;
    }
    const found: CredentialCandidate[] = [];
    collectCredentials(content, found);
    if (found.length === 0) {
      warnings.push(`${file.name}: no Grok access token found`);
      continue;
    }
    credentials.push(...found);
  }
  return { credentials, warnings };
}

export const credentialImport: ResourceImportSupport = {
  displayName: {
    "en-US": "Import Grok credentials",
    "zh-CN": "导入 Grok 凭证",
  },
  description: {
    "en-US": "Import one or more Grok JSON credential files.",
    "zh-CN": "导入一个或多个 Grok JSON 凭证文件。",
  },
  accept: [".json"],
  multiple: true,
  parse: async (files: ResourceImportFile[]): Promise<ResourceImportResult> => {
    const { credentials, warnings } = parseCredentialFiles(files);
    if (credentials.length === 0) {
      throw new Error(warnings.join("; ") || "credential JSON does not contain an access token");
    }
    return {
      resources: await Promise.all(credentials.map(credentialDraft)),
      ...(warnings.length > 0 ? { warnings } : {}),
    };
  },
};
