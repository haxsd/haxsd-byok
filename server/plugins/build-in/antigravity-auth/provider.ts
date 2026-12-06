import type {
  LlmMessage,
  ProviderInvokeInput,
  ProviderOutput,
  ProviderResult,
  ProviderSupport,
} from "cursor-byok:provider";
import type { JsonValue, PluginContext } from "cursor-byok:plugin";
import type { ResourcePatch, ResourceSnapshot } from "cursor-byok:resource";
import { HttpError } from "cursor-byok:protocol/openai-chat";
import {
  ANTIGRAVITY_CLIENT_HEADERS,
  ANTIGRAVITY_ENDPOINTS,
  ANTIGRAVITY_USER_AGENT,
  antigravityModels,
} from "./models.ts";
import {
  type AccountData,
  accountData,
  AUTH_EXPIRED_MESSAGE,
  isTokenExpired,
  latestAccountData,
  quotaExhaustedPatch,
  refreshCredentialForAccount,
  RESOURCE_TYPE,
} from "./resources.ts";

export function isQuotaError(error: string): boolean {
  const message = error.toLowerCase();
  return message.includes("resource_exhausted") ||
    message.includes("quota_exceeded") ||
    message.includes("quota_exhausted") ||
    message.includes("rate_limit_exceeded") ||
    message.includes("rate limit") ||
    message.includes("model_capacity_exhausted") ||
    message.includes("too many requests") ||
    (message.includes("429") &&
      (message.includes("quota") ||
        message.includes("rate") ||
        message.includes("resource_exhausted") ||
        message.includes("capacity")));
}

function isQuotaHttpError(error: HttpError): boolean {
  if (error.status === 429) return true;
  const body = error.body.toLowerCase();
  return body.includes("resource_exhausted") ||
    body.includes("quota_exceeded") ||
    body.includes("quota_exhausted") ||
    body.includes("rate_limit_exceeded") ||
    body.includes("rate limit") ||
    body.includes("model_capacity_exhausted") ||
    body.includes("user rate limit exceeded") ||
    body.includes("too many requests");
}

/** `Retry-After` 可以是秒数或 HTTP-date；拿不到有效值就交给响应体兜底。 */
function retryAfterMs(headers: Record<string, string>): number | null {
  const value = new Headers(headers).get("retry-after")?.trim();
  if (!value) return null;
  const seconds = /^\d+$/.test(value) ? Number(value) : NaN;
  const parsed = Number.isFinite(seconds) ? seconds * 1000 : Date.parse(value) - Date.now();
  return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
}

/** 已经得到上游语义结论的错误：换端点重发同一轮只会重复计费/生成。 */
class TerminalProviderError extends Error {}

/** Gemini 用 finishReason 表示"为什么停"：这些值不是正常结束，必须报错而不是当 stop。 */
const BLOCKED_FINISH_REASONS = new Set([
  "SAFETY",
  "RECITATION",
  "BLOCKLIST",
  "PROHIBITED_CONTENT",
  "SPII",
  "IMAGE_SAFETY",
]);

function invalidResult(
  message: string,
  stateMessage: string,
  privateData: JsonValue | null = null,
): ProviderResult {
  return {
    status: "resource-error",
    message,
    patch: {
      ...(privateData ? { privateData } : {}),
      state: { status: "invalid", message: stateMessage },
    },
  };
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** 不触发刷新的失败分类;刷新后的重试也走这里。`carried` 是本次请求期间已经刷新出
 * 的新凭据：普通失败也必须带上，否则宿主会把刚换到的 token 退回旧值。 */
function failure(
  error: unknown,
  data: AccountData,
  carried: ResourcePatch | null = null,
): ProviderResult {
  const carry = carried?.privateData ? { patch: { privateData: carried.privateData } } : {};
  if (error instanceof HttpError) {
    // 401 是授权失败;403 还可能是权限/模型限制,不能据此停用整个账号。
    if (error.status === 401) {
      return invalidResult(error.message, AUTH_EXPIRED_MESSAGE, carried?.privateData ?? null);
    }
    if (isQuotaHttpError(error)) {
      return {
        status: "resource-error",
        message: error.message,
        patch: quotaExhaustedPatch(data, error.body, Date.now(), retryAfterMs(error.headers)),
      };
    }
    return { status: "request-error", message: error.message, ...carry };
  }
  const message = errorMessage(error);
  if (isQuotaError(message)) {
    return { status: "resource-error", message, patch: quotaExhaustedPatch(data, message) };
  }
  return { status: "request-error", message, ...carry };
}

/** 错误正文的采集上限。上游错误页可能很大（HTML 页、调试转储），全读会把内存与
 * 调用记录一起撑爆；截断后仍保留开头足以判断原因的部分。 */
const MAX_ERROR_BODY_BYTES = 64 * 1024;

/** 错误正文里常见的可复用凭据字段：上游偶尔把请求回显进报错里。 */
const CREDENTIAL_PATTERNS: Array<[RegExp, string]> = [
  [/((?:refresh_token|access_token|id_token|client_secret|code_verifier|device_code)"\s*:\s*")[^"]*"/g, "$1[redacted]\""],
  [/((?:refresh_token|access_token|id_token|client_secret|code_verifier|device_code)=)[^&\s"]+/g, "$1[redacted]"],
  [/(Bearer\s+)[A-Za-z0-9._~+\/-]+=*/g, "$1[redacted]"],
];

function redactCredentials(body: string): string {
  return CREDENTIAL_PATTERNS.reduce((current, [pattern, replacement]) =>
    current.replace(pattern, replacement), body);
}

async function readBody(lines: AsyncIterable<string>): Promise<string> {
  const collected: string[] = [];
  let size = 0;
  let truncated = false;
  for await (const line of lines) {
    const cost = line.length + 1;
    if (size + cost > MAX_ERROR_BODY_BYTES) {
      // 保留这一行能放下的前缀：压缩成单行的 JSON 错误体只有一行，整行丢弃会让
      // 截断后的正文为空，失去判断原因的唯一线索。
      const remaining = MAX_ERROR_BODY_BYTES - size;
      if (remaining > 0) collected.push(line.slice(0, remaining));
      truncated = true;
      break;
    }
    size += cost;
    collected.push(line);
  }
  const body = redactCredentials(collected.join("\n"));
  return truncated ? `${body}\n…[truncated]` : body;
}

function resolveAntigravityModel(modelId: string): string {
  const raw = modelId.trim();
  const lower = raw.toLowerCase();

  // 1. If explicit tier is already specified in the model ID, pass it directly!
  if (
    lower.startsWith("gemini-3.8-flash-") ||
    lower.startsWith("gemini-3.7-flash-") ||
    lower.startsWith("gemini-3.6-flash-") ||
    lower.startsWith("gemini-3.1-pro-") ||
    lower === "gemini-3.8-flash" ||
    lower === "gemini-3.7-flash" ||
    lower === "gemini-3.6-flash" ||
    lower === "gemini-2.5-flash" ||
    lower === "gemini-2.5-pro" ||
    lower === "gemini-2.0-flash" ||
    lower === "claude-sonnet-4-6" ||
    lower === "claude-sonnet-4-6-thinking" ||
    lower === "claude-opus-4-6-thinking" ||
    lower === "gemini-3.1-flash-image" ||
    lower === "gpt-oss-120b-medium"
  ) {
    if (lower === "gemini-3.1-pro-high") return "gemini-pro-agent";
    return raw;
  }

  // 2. Canonical Antigravity-Manager mapping for aliases
  if (
    lower === "claude-3-7-sonnet" || lower === "claude-3-5-sonnet" || lower === "claude-sonnet-4-5"
  ) {
    return "claude-sonnet-4-6";
  }
  if (lower === "claude-3-5-haiku" || lower === "claude-haiku-4") {
    return "claude-sonnet-4-6";
  }
  if (
    lower === "claude-3-7-opus" || lower === "claude-opus-4" || lower === "claude-opus-4.6" ||
    lower === "claude-opus-4-5-thinking"
  ) {
    return "claude-opus-4-6-thinking";
  }
  if (
    lower === "gpt-4" || lower === "gpt-4o" || lower === "gpt-4o-mini" || lower === "gpt-3.5-turbo"
  ) {
    return "gemini-2.5-flash";
  }
  if (lower === "gemini-2.5-flash-lite") {
    return "gemini-2.5-flash";
  }
  if (lower === "gemini-3-flash" || lower === "gemini-3.5-flash") {
    return "gemini-3.7-flash";
  }
  if (lower === "gemini-3-pro" || lower === "gemini-3.1-pro") {
    return "gemini-3.1-pro-preview";
  }
  if (lower === "gemini-3-pro-high") {
    return "gemini-pro-agent";
  }

  return raw;
}

function randomHex(length = 8): string {
  const array = new Uint8Array(Math.ceil(length / 2));
  crypto.getRandomValues(array);
  return Array.from(array, (byte) => byte.toString(16).padStart(2, "0")).join("").slice(0, length);
}

function generateRequestId(): string {
  return `agent/${Date.now()}/${randomHex(8)}`;
}

/** 上游 CloudCode 的默认输出上限;模型目录没有声明值时使用。 */
const DEFAULT_MAX_OUTPUT_TOKENS = 65_536;

/**
 * Gemini 的 thoughtSignature 是 proto 的 bytes 字段，protojson 要求合法 base64；
 * 官方 Hub 已接受这段 sentinel 的 base64 形式，裸字符串会被判为非法。
 */
const PLACEHOLDER_SIGNATURE = "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I=";

/**
 * 输出上限来自客户端请求,并夹到模型目录声明的上限内:
 * 请求更大时按目录截断,请求更小时尊重请求。
 */
export function outputTokenLimit(requested: number | null, declared: number | null): number {
  const declaredLimit = declared !== null && Number.isFinite(declared) && declared > 0
    ? Math.floor(declared)
    : null;
  const requestedLimit = requested !== null && Number.isFinite(requested) && requested > 0
    ? Math.floor(requested)
    : null;
  if (requestedLimit === null) return declaredLimit ?? DEFAULT_MAX_OUTPUT_TOKENS;
  if (declaredLimit === null) return requestedLimit;
  return Math.min(requestedLimit, declaredLimit);
}

// Keys the CloudCode v1internal Schema proto rejects with "Cannot find field"
const UNSUPPORTED_SCHEMA_KEYS: Record<string, true> = {
  "$schema": true,
  "$ref": true,
  "$defs": true,
  "$comment": true,
  "examples": true,
  "unevaluatedProperties": true,
  "unevaluatedItems": true,
  "patternProperties": true,
  "propertyNames": true,
  "exclusiveMinimum": true,
  "exclusiveMaximum": true,
  "multipleOf": true,
  "dependencies": true,
  "dependentSchemas": true,
  "dependentRequired": true,
  "deprecated": true,
  "readOnly": true,
  "writeOnly": true,
  "x-mcp-header": true,
  "const": true,
  "default": true,
  "additionalProperties": true,
  "title": true,
  "format": true,
};

const PROTO_TYPE_MAP: Record<string, string> = {
  string: "STRING",
  number: "NUMBER",
  integer: "INTEGER",
  boolean: "BOOLEAN",
  array: "ARRAY",
  object: "OBJECT",
};

function enforceUppercaseTypes(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(enforceUppercaseTypes);
  if (value === null || typeof value !== "object") return value;
  const out: Record<string, unknown> = {};
  for (const [key, child] of Object.entries(value as Record<string, unknown>)) {
    if (UNSUPPORTED_SCHEMA_KEYS[key]) continue;
    if (key === "type" && typeof child === "string") {
      out[key] = PROTO_TYPE_MAP[child.toLowerCase()] ?? child.toUpperCase();
    } else {
      out[key] = enforceUppercaseTypes(child);
    }
  }
  if (!out.type && out.properties) {
    out.type = "OBJECT";
  }
  return out;
}

function sanitizeSchema(value: unknown): unknown {
  if (!value || typeof value !== "object") {
    return { type: "OBJECT", properties: {} };
  }
  const clean = enforceUppercaseTypes(value) as Record<string, unknown>;
  if (!clean.type) clean.type = "OBJECT";
  return clean;
}

function convertToCloudCodeContents(
  instructions: string,
  messages: LlmMessage[],
): {
  contents: Array<{ role: string; parts: Array<Record<string, unknown>> }>;
  systemInstruction?: { role: string; parts: Array<{ text: string }> };
} {
  const rawContents: Array<{ role: string; parts: Array<Record<string, unknown>> }> = [];
  let systemText = instructions || "";

  for (const msg of messages) {
    if (msg.role === "system") {
      const txt = msg.content
        .map((p) => (p.type === "text" ? p.text : ""))
        .filter(Boolean)
        .join("\n");
      if (txt) {
        systemText += (systemText ? "\n\n" : "") + txt;
      }
      continue;
    }

    if (msg.role === "assistant") {
      const parts: Array<Record<string, unknown>> = [];
      if (msg.text) {
        parts.push({ text: msg.text });
      }

      const replayVal = msg.replayState?.providerKind === "antigravity"
        ? (msg.replayState.value as Record<string, unknown> | null)
        : null;
      const sig = typeof replayVal?.thoughtSignature === "string"
        ? replayVal.thoughtSignature
        : null;

      for (const call of msg.toolCalls) {
        parts.push({
          functionCall: {
            name: call.name,
            args: typeof call.arguments === "object" && call.arguments !== null
              ? call.arguments
              : {},
          },
          thoughtSignature: sig || PLACEHOLDER_SIGNATURE,
        });
      }

      if (parts.length > 0) {
        rawContents.push({ role: "model", parts });
      }
    } else if (msg.role === "tool") {
      rawContents.push({
        role: "user",
        parts: [
          {
            functionResponse: {
              name: msg.name || "function",
              response: { result: msg.content },
            },
          },
        ],
      });
    } else if (msg.role === "user") {
      const parts: Array<Record<string, unknown>> = [];
      for (const p of msg.content) {
        if (p.type === "text") {
          if (p.text) parts.push({ text: p.text });
        } else if (p.type === "image") {
          parts.push({
            inlineData: {
              mimeType: p.mediaType,
              data: p.dataBase64,
            },
          });
        }
      }
      if (parts.length === 0) {
        parts.push({ text: " " });
      }
      rawContents.push({ role: "user", parts });
    }
  }

  // Merge consecutive same-role messages so contents strictly alternate user -> model -> user -> model
  const contents: Array<{ role: string; parts: Array<Record<string, unknown>> }> = [];
  for (const item of rawContents) {
    if (item.parts.length === 0) continue;
    const last = contents[contents.length - 1];
    if (last && last.role === item.role) {
      last.parts.push(...item.parts);
    } else {
      contents.push(item);
    }
  }

  if (contents.length > 0 && contents[0].role !== "user") {
    contents.unshift({ role: "user", parts: [{ text: " " }] });
  }

  return {
    contents,
    ...(systemText.trim()
      ? { systemInstruction: { role: "system", parts: [{ text: systemText.trim() }] } }
      : {}),
  };
}

async function streamCloudCode(
  accessToken: string,
  projectId: string,
  modelId: string,
  input: ProviderInvokeInput,
  output: ProviderOutput,
  context: PluginContext,
): Promise<void> {
  const actualModel = resolveAntigravityModel(modelId);
  const { contents, systemInstruction } = convertToCloudCodeContents(
    input.request.instructions,
    input.request.messages,
  );

  const tools = input.request.tools && input.request.tools.length > 0
    ? [
      {
        functionDeclarations: input.request.tools.map((t) => ({
          name: t.name,
          description: t.description || "",
          parameters: sanitizeSchema(t.parameters),
        })),
      },
    ]
    : undefined;

  const toolConfig = tools
    ? {
      functionCallingConfig: { mode: "AUTO" },
    }
    : undefined;

  const payload = {
    project: projectId || "bamboo-precept-lgxtn",
    model: actualModel,
    userAgent: "antigravity",
    requestType: "agent",
    requestId: generateRequestId(),
    enabledCreditTypes: ["GOOGLE_ONE_AI"],
    request: {
      contents,
      ...(systemInstruction ? { systemInstruction } : {}),
      ...(tools ? { tools } : {}),
      ...(toolConfig ? { toolConfig } : {}),
      generationConfig: {
        maxOutputTokens: outputTokenLimit(
          input.request.maxOutputTokens,
          input.model.maxOutputTokens ?? null,
        ),
      },
    },
  };

  const headers: Record<string, string> = {
    authorization: `Bearer ${accessToken}`,
    "content-type": "application/json",
    accept: "text/event-stream",
    "user-agent": ANTIGRAVITY_USER_AGENT,
    ...ANTIGRAVITY_CLIENT_HEADERS,
  };
  if (actualModel.toLowerCase().includes("claude")) {
    headers["anthropic-beta"] =
      "claude-code-20250219,interleaved-thinking-2025-05-14,fine-grained-tool-streaming-2025-05-14";
  }

  let lastError: Error | null = null;
  let hasEmittedAnyChunk = false;

  for (const endpoint of ANTIGRAVITY_ENDPOINTS) {
    if (hasEmittedAnyChunk) break;

    try {
      const response = await context.network.stream(
        `${endpoint}/v1internal:streamGenerateContent?alt=sse`,
        {
          method: "POST",
          headers,
          body: JSON.stringify(payload),
        },
      );

      if (response.status < 200 || response.status >= 300) {
        const errorBody = await readBody(response.lines);
        lastError = new HttpError(response.status, errorBody, response.headers);
        if (
          response.status === 503 || response.status === 502 || response.status === 504 ||
          response.status === 404
        ) {
          continue;
        }
        throw lastError;
      }

      let textStarted = false;
      let thinkingStarted = false;
      let doneEmitted = false;
      let sawPayload = false;
      let hasTools = false;
      let toolIndex = 0;
      let lastThoughtSignature: string | null = null;
      let finalUsage: {
        inputTokens: number | null;
        outputTokens: number | null;
        totalTokens: number | null;
        cacheReadTokens: number | null;
      } | null = null;

      for await (const line of response.lines) {
        if (!line.startsWith("data:")) continue;
        const raw = line.slice(5).trim();
        // 空 `data:` 是上游心跳，不能当成结束；结束了就再也不读后续正文了。
        if (!raw) continue;
        if (raw === "[DONE]") break;

        let json: Record<string, unknown>;
        try {
          json = JSON.parse(raw) as Record<string, unknown>;
        } catch {
          continue;
        }
        sawPayload = true;

        const resp = (json.response as Record<string, unknown> | undefined) ?? json;
        if (!resp) continue;

        const usage = resp.usageMetadata as Record<string, number> | undefined;
        if (usage) {
          finalUsage = {
            inputTokens: typeof usage.promptTokenCount === "number" ? usage.promptTokenCount : null,
            outputTokens: typeof usage.candidatesTokenCount === "number"
              ? usage.candidatesTokenCount
              : null,
            totalTokens: typeof usage.totalTokenCount === "number" ? usage.totalTokenCount : null,
            cacheReadTokens: typeof usage.cachedContentTokenCount === "number"
              ? usage.cachedContentTokenCount
              : null,
          };
        }

        const candidates = resp.candidates as Array<Record<string, unknown>> | undefined;
        const candidate = candidates?.[0];
        const content = candidate?.content as Record<string, unknown> | undefined;
        const parts = content?.parts as Array<Record<string, unknown>> | undefined;

        if (parts) {
          for (const part of parts) {
            const sig = typeof part.thoughtSignature === "string" ? part.thoughtSignature : null;
            if (sig) {
              lastThoughtSignature = sig;
            }

            const isThought = part.thought === true;
            const textPart = typeof part.text === "string" ? part.text : null;

            if (isThought && textPart) {
              const cleanThought = textPart.replace(/<\/?think>/gi, "");
              if (cleanThought) {
                hasEmittedAnyChunk = true;
                if (!thinkingStarted) {
                  thinkingStarted = true;
                  output.emit({ type: "thinking-start" });
                }
                output.emit({ type: "thinking-delta", text: cleanThought });
              }
            } else if (textPart) {
              if (thinkingStarted) {
                thinkingStarted = false;
                output.emit({ type: "thinking-end" });
              }
              const cleanText = textPart.replace(/<\/?think>/gi, "");
              if (cleanText) {
                hasEmittedAnyChunk = true;
                if (!textStarted) {
                  textStarted = true;
                  output.emit({ type: "text-start" });
                }
                output.emit({ type: "text-delta", text: cleanText });
              }
            }

            const fnCall = part.functionCall as { name: string; args: unknown } | undefined;
            if (fnCall) {
              hasEmittedAnyChunk = true;
              if (thinkingStarted) {
                thinkingStarted = false;
                output.emit({ type: "thinking-end" });
              }
              if (textStarted) {
                textStarted = false;
                output.emit({ type: "text-end" });
              }
              hasTools = true;
              const currentIdx = toolIndex++;
              const callId = `call_${Date.now()}_${currentIdx}`;
              output.emit({
                type: "tool-call-start",
                index: currentIdx,
                callId,
                name: fnCall.name,
              });
              const argsStr = typeof fnCall.args === "string"
                ? fnCall.args
                : JSON.stringify(fnCall.args || {});
              output.emit({
                type: "tool-call-arguments-delta",
                index: currentIdx,
                delta: argsStr,
              });
              output.emit({
                type: "tool-call-end",
                index: currentIdx,
              });
            }
          }
        }

        const finishReason = typeof candidate?.finishReason === "string"
          ? candidate.finishReason
          : null;
        if (finishReason) {
          if (thinkingStarted) {
            thinkingStarted = false;
            output.emit({ type: "thinking-end" });
          }
          if (textStarted) {
            textStarted = false;
            output.emit({ type: "text-end" });
          }
          if (lastThoughtSignature) {
            output.emit({
              type: "replay-state",
              providerKind: "antigravity",
              value: { thoughtSignature: lastThoughtSignature },
            });
            lastThoughtSignature = null;
          }
          if (finalUsage) {
            output.emit({
              type: "usage",
              usage: {
                inputTokens: finalUsage.inputTokens,
                outputTokens: finalUsage.outputTokens,
                totalTokens: finalUsage.totalTokens,
                cacheReadTokens: finalUsage.cacheReadTokens,
                cacheWriteTokens: null,
                reasoningTokens: null,
              },
            });
            finalUsage = null;
          }
          const normalized = finishReason.toUpperCase();
          // 截断与安全拦截不能伪装成正常结束：宿主靠 `length` 区分"半段回答"，
          // 安全拦截则必须让用户知道是上游拒绝生成，而不是模型没说话。
          if (BLOCKED_FINISH_REASONS.has(normalized)) {
            throw new TerminalProviderError(
              `Antigravity blocked this response (${finishReason}); rephrase the request or switch models`,
            );
          }
          if (
            normalized === "MALFORMED_FUNCTION_CALL" ||
            normalized === "UNEXPECTED_TOOL_CALL"
          ) {
            throw new TerminalProviderError(
              `Antigravity returned an invalid tool call (${finishReason}); retry the turn`,
            );
          }
          const isTool = normalized === "STOP" &&
            (hasTools || parts?.some((p) => p.functionCall));
          output.emit({
            type: "done",
            reason: normalized === "MAX_TOKENS" ? "length" : isTool ? "tool-use" : "stop",
          });
          doneEmitted = true;
          break;
        }
      }

      if (thinkingStarted) {
        output.emit({ type: "thinking-end" });
      }
      if (textStarted) {
        output.emit({ type: "text-end" });
      }
      if (lastThoughtSignature) {
        output.emit({
          type: "replay-state",
          providerKind: "antigravity",
          value: { thoughtSignature: lastThoughtSignature },
        });
      }
      if (finalUsage) {
        output.emit({
          type: "usage",
          usage: {
            inputTokens: finalUsage.inputTokens,
            outputTokens: finalUsage.outputTokens,
            totalTokens: finalUsage.totalTokens,
            cacheReadTokens: finalUsage.cacheReadTokens,
            cacheWriteTokens: null,
            reasoningTokens: null,
          },
        });
      }
      if (!doneEmitted) {
        // 200 但零内容的响应（HTML 错误页、被代理吞掉的 SSE、只有 error 帧）原先会
        // 补一个 done:stop，界面显示"成功但空回答"；改成明确失败，让用户知道要重试。
        if (!sawPayload || !hasEmittedAnyChunk) {
          throw new TerminalProviderError(
            "Antigravity returned no content; check the account and try again",
          );
        }
        output.emit({
          type: "done",
          reason: hasTools ? "tool-use" : "stop",
        });
      }
      return;
    } catch (err) {
      lastError = err instanceof Error ? err : new Error(String(err));
      if (hasEmittedAnyChunk || context.signal.aborted) {
        throw lastError;
      }
      // 上游给了响应（4xx/5xx）就别换端点：同一个 400/401/429 发到另一个端点
      // 只会换来同样的拒绝，还会把一次请求变成多次。只有传输层失败才值得回退。
      if (lastError instanceof HttpError || lastError instanceof TerminalProviderError) {
        throw lastError;
      }
    }
  }

  if (lastError) throw lastError;
}

async function invoke(
  input: ProviderInvokeInput,
  output: ProviderOutput,
  context: PluginContext,
): Promise<ProviderResult> {
  const resource = input.resource;
  if (!resource) {
    return {
      status: "request-error",
      message: "Add a Google Antigravity account before calling Antigravity",
    };
  }
  let data: AccountData;
  try {
    data = latestAccountData(resource.key, accountData(resource));
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return invalidResult(message, message);
  }

  let patch: ResourcePatch | null = null;

  // Auto-refresh token if expired or close to expiration (skew 5 mins).
  // 失效结果必须原样上报:没有 privateData 的 patch 不意味着可以继续用旧 token。
  if (data.refreshToken && isTokenExpired(data)) {
    const refreshed = await refreshCredentialForAccount(resource.key, data, context);
    if (refreshed.status === "invalid") {
      return invalidResult(refreshed.message, refreshed.message);
    }
    if (refreshed.status !== "refreshed") {
      return { status: "request-error", message: refreshed.message };
    }
    data = refreshed.data;
    patch = { privateData: data as unknown as JsonValue, state: { status: "ready" } };
  }

  const projectId = data.projectId ?? "bamboo-precept-lgxtn";

  try {
    await streamCloudCode(data.accessToken, projectId, input.model.id, input, output, context);
    return patch === null ? { status: "completed" } : { status: "completed", patch };
  } catch (error) {
    if (
      error instanceof HttpError && (error.status === 401 || error.status === 403) &&
      !isQuotaHttpError(error)
    ) {
      return await recoverAuthorization(error, resource, data, patch, input, output, context);
    }
    return failure(error, data, patch);
  }
}

/**
 * 授权被拒后的恢复:刷新一次并重试一次。刷新判定 invalid 时把资源标为 invalid;
 * 刷新只是暂时失败时中止本次请求,绝不拿旧 token 再发一次。
 * 401/403 在读到响应头时抛出,首轮尚未发出任何事件,重试不会重复输出。
 */
async function recoverAuthorization(
  authError: HttpError,
  resource: ResourceSnapshot,
  data: AccountData,
  patch: ResourcePatch | null,
  input: ProviderInvokeInput,
  output: ProviderOutput,
  context: PluginContext,
): Promise<ProviderResult> {
  // 本次请求已经主动刷新过:刷新后的令牌仍被拒,授权确实失效,不再刷新第二次。
  // 401 是授权失败;403 还可能是权限/模型限制,不能据此停用整个账号。
  if (patch !== null) {
    return authError.status === 401
      ? invalidResult(authError.message, AUTH_EXPIRED_MESSAGE, patch.privateData ?? null)
      : {
        status: "request-error",
        message: authError.message,
        ...(patch.privateData ? { patch: { privateData: patch.privateData } } : {}),
      };
  }
  if (!data.refreshToken) {
    // 没有刷新令牌时,401 只能重新登录;403 仍按请求错误上报。
    return authError.status === 401
      ? invalidResult(authError.message, AUTH_EXPIRED_MESSAGE)
      : { status: "request-error", message: authError.message };
  }
  const refreshed = await refreshCredentialForAccount(resource.key, data, context);
  if (refreshed.status === "invalid") {
    return invalidResult(refreshed.message, refreshed.message);
  }
  if (refreshed.status !== "refreshed") {
    return {
      status: "request-error",
      message: `${authError.message}; ${refreshed.message}`,
    };
  }
  const fresh = refreshed.data;
  const freshPatch: ResourcePatch = {
    privateData: fresh as unknown as JsonValue,
    state: { status: "ready" },
  };
  try {
    await streamCloudCode(
      fresh.accessToken,
      fresh.projectId ?? "bamboo-precept-lgxtn",
      input.model.id,
      input,
      output,
      context,
    );
    return { status: "completed", patch: freshPatch };
  } catch (retryError) {
    return failure(retryError, fresh, freshPatch);
  }
}

export const antigravityProvider: ProviderSupport = {
  id: "antigravity",
  displayName: {
    "en-US": "Google Antigravity",
    "zh-CN": "Google Antigravity",
  },
  description: {
    "en-US": "Google Antigravity / Gemini model access with hybrid reasoning & agent tools.",
    "zh-CN": "通过 Google Antigravity / Gemini API 使用混合推理与 Agent 工具。",
  },
  providerType: "google",
  resourceType: RESOURCE_TYPE,
  models: antigravityModels,
  invoke,
};
