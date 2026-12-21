import { defineProviderPlugin } from "cursor-byok:plugin";

/**
 * Orchestrator++ 是宿主内建功能扩展，不承载 provider 或资源。
 * 插件只声明只读入口；模型目录、网关和客户端配置的写权限留在宿主控制面。
 */
export default defineProviderPlugin({
  providers: [],
  integrations: [{
    id: "antigravity",
    displayName: {
      "en-US": "Antigravity Executor Model",
      "zh-CN": "Antigravity 自定义执行模型",
      "ru-RU": "Пользовательская модель исполнителя Antigravity",
    },
    description: {
      "en-US":
        "Replace only the Executor Model in Antigravity Orchestrator mode with one model from your haxsd byok library, without changing the main model list or orchestrators.",
      "zh-CN":
        "在 Antigravity Orchestrator 模式下仅替换执行模型（Executor Model），复用 haxsd byok 已配置模型，不改动主模型列表与 Orchestrator 规划模型。",
      "ru-RU":
        "Заменяет только модель исполнителя в режиме Orchestrator Antigravity одной моделью из библиотеки haxsd byok без изменения основного списка моделей и оркестраторов.",
    },
    actions: [{
      id: "status",
      displayName: {
        "en-US": "Read status",
        "zh-CN": "读取状态",
        "ru-RU": "Прочитать состояние",
      },
    }],
  }],
});
