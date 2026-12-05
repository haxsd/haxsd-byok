import { defineProviderPlugin } from "cursor-byok:plugin";

/**
 * Orchestrator++ 是宿主内建集成，不承载 provider 或资源。
 * 插件只声明只读入口；模型目录、网关和客户端配置的写权限留在宿主控制面，
 * 插件运行时不能驱动 apply/revert/configure 这类副作用。
 */
export default defineProviderPlugin({
  providers: [],
  integrations: [{
    id: "antigravity",
    displayName: {
      "en-US": "Antigravity integration",
      "zh-CN": "Antigravity 接入",
      "ru-RU": "Интеграция с Antigravity",
    },
    description: {
      "en-US": "Read the Antigravity integration status from the host.",
      "zh-CN": "从宿主读取 Antigravity 接入状态。",
      "ru-RU": "Читать состояние интеграции Antigravity из хоста.",
    },
    actions: [{
      id: "status",
      displayName: {
        "en-US": "Read status",
        "zh-CN": "读取状态",
        "ru-RU": "Прочитать состояние",
      },
    }, {
      id: "takeover-status",
      displayName: {
        "en-US": "Read takeover status",
        "zh-CN": "读取接管状态",
        "ru-RU": "Прочитать состояние подключения",
      },
    }],
  }],
});
