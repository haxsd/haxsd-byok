import { defineProviderPlugin } from "cursor-byok:plugin";

/**
 * Orchestrator++ 是宿主内建集成，不承载 provider 或资源。
 * 插件只声明入口；模型目录、网关和客户端配置的写权限留在宿主。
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
      "en-US": "Expose local models to Antigravity and manage IDE/CLI takeover.",
      "zh-CN": "把本机模型暴露给 Antigravity，并管理 IDE/CLI 接管。",
      "ru-RU": "Откройте локальные модели для Antigravity и управляйте подключением IDE/CLI.",
    },
    actions: [{
      id: "status",
      displayName: {
        "en-US": "Read status",
        "zh-CN": "读取状态",
        "ru-RU": "Прочитать состояние",
      },
    }, {
      id: "configure",
      displayName: {
        "en-US": "Configure gateway",
        "zh-CN": "配置网关",
        "ru-RU": "Настроить шлюз",
      },
      destructive: true,
    }, {
      id: "launch",
      displayName: {
        "en-US": "Launch Antigravity",
        "zh-CN": "启动 Antigravity",
        "ru-RU": "Запустить Antigravity",
      },
    }, {
      id: "takeover-status",
      displayName: {
        "en-US": "Read takeover status",
        "zh-CN": "读取接管状态",
        "ru-RU": "Прочитать состояние подключения",
      },
    }, {
      id: "takeover-apply",
      displayName: {
        "en-US": "Apply takeover",
        "zh-CN": "应用接管",
        "ru-RU": "Применить подключение",
      },
      destructive: true,
    }, {
      id: "takeover-revert",
      displayName: {
        "en-US": "Revert takeover",
        "zh-CN": "撤销接管",
        "ru-RU": "Отменить подключение",
      },
      destructive: true,
    }],
  }],
});
