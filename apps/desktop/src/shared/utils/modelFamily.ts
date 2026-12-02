import type { ModelFamily } from "../api";

export const MODEL_FAMILIES: readonly ModelFamily[] = [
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
] as const;

export function modelFamilyLabel(family: ModelFamily | undefined | null): string {
  switch (family ?? "default") {
    case "openai":
      return "OpenAI (GPT)";
    case "claude":
      return "Claude";
    case "deepseek":
      return "DeepSeek";
    case "gemini":
      return "Gemini";
    case "grok":
      return "Grok";
    case "kimi":
      return "Kimi";
    case "glm":
      return "GLM";
    case "qwen":
      return "Qwen";
    case "minimax":
      return "MiniMax";
    case "default":
    default:
      return t("默认 / 通用");
  }
}

export function modelFamilyOptions() {
  return MODEL_FAMILIES.map((value) => ({
    value,
    label: modelFamilyLabel(value),
  }));
}

/**
 * 先按模型 ID 识别（避免中转站 `/anthropic` 或 `/openai` 路径误判），
 * 未命中时再按官方域名推断。
 */
export function inferModelFamily(modelId: string, baseUrl = ""): ModelFamily {
  const lower = modelId.trim().toLowerCase();
  if (lower) {
    if (lower.includes("deepseek")) return "deepseek";
    if (lower.includes("claude")) return "claude";
    if (lower.includes("gemini")) return "gemini";
    if (lower.includes("grok")) return "grok";
    if (
      lower.includes("kimi")
      || lower.includes("moonshot")
      || lower === "k2"
      || lower === "k3"
      || lower.startsWith("k2.")
      || lower.startsWith("k2-")
      || lower.startsWith("k3.")
      || lower.startsWith("k3-")
    ) {
      return "kimi";
    }
    if (lower.includes("glm")) return "glm";
    if (lower.includes("qwen") || lower.includes("qwq")) return "qwen";
    if (lower.includes("minimax")) return "minimax";
    if (lower.includes("gpt") || lower.includes("codex") || /(?:^|[-/])o[134](?:$|[-.\d])/.test(lower)) {
      return "openai";
    }
  }

  const host = extractHost(baseUrl);
  if (host) {
    if (host === "deepseek.com" || host.endsWith(".deepseek.com")) return "deepseek";
    if (host === "api.anthropic.com") return "claude";
    if (host === "generativelanguage.googleapis.com") return "gemini";
    if (host === "x.ai" || host === "api.x.ai" || host.endsWith(".x.ai")) return "grok";
    if (
      host === "kimi.com"
      || host === "api.kimi.com"
      || host.endsWith(".kimi.com")
      || host === "moonshot.cn"
      || host.endsWith(".moonshot.cn")
      || host === "moonshot.ai"
      || host.endsWith(".moonshot.ai")
    ) {
      return "kimi";
    }
    if (
      host === "open.bigmodel.cn"
      || host === "bigmodel.cn"
      || host.endsWith(".bigmodel.cn")
      || host.includes("zhipuai")
    ) {
      return "glm";
    }
    if (host === "dashscope.aliyuncs.com" || host === "dashscope-intl.aliyuncs.com") return "qwen";
    if (
      host === "api.minimaxi.com"
      || host === "api.minimax.chat"
      || host === "minimaxi.com"
      || host.endsWith(".minimaxi.com")
    ) {
      return "minimax";
    }
    if (host === "api.openai.com") return "openai";
  }

  return "default";
}

function extractHost(baseUrl: string): string {
  const trimmed = baseUrl.trim().toLowerCase();
  if (!trimmed) return "";
  try {
    return new URL(trimmed).hostname.toLowerCase();
  } catch {
    try {
      return new URL(`https://${trimmed}`).hostname.toLowerCase();
    } catch {
      return trimmed;
    }
  }
}
