<div align="center">

# haxsd byok

**让 Grok Build（原 Cursor）、Devin、Codex 与 Claude Desktop 接入你自己的模型 API。**

[![Release](https://img.shields.io/github/v/release/haxsd/haxsd-byok)](https://github.com/haxsd/haxsd-byok/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64-blue)](https://github.com/haxsd/haxsd-byok/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue)](./LICENSE)

[下载安装包](https://github.com/haxsd/haxsd-byok/releases/latest) · [用户指南](./docs/user-guide.md) · [故障排查](./docs/troubleshooting.md) · 简体中文 · [English](./README-EN.md) · [Русский](./README-RU.md)

</div>

![haxsd byok 主界面](./images/en-home-1.png)

## 核心能力

- **不换工作流**：保留各客户端原有界面与工具链，仅将模型推理切换到你自备的 API 服务。
- **多协议模型库**：支持 OpenAI Chat / Responses 与 Anthropic 协议，支持模型系列识别、发现后多选添加与连接测试；Grok Build / Codex 可与官方模型共存。
- **成本与诊断**：记录每次调用的成败、耗时、Token 与估算费用；开发者模式提供四端 Harness 健康诊断（KV 缓存命中、推理回放一致性、截断/断流告警）与脱敏报告导出。
- **实用增强**：Grok Build 支持 Fast / Ultrafast 速度档；「图片识别」可借视觉模型转述图片；「外部 API」可在本机提供 OpenAI / Anthropic 兼容接口（默认关闭、需密钥）。
- **桌面管理**：中英俄三语、多主题、系统托盘、应用内教程与签名更新。

## 支持的客户端与能力边界

所有网关默认关闭且仅监听 `127.0.0.1`，不绕过各厂商的登录、套餐与额度。

| 客户端 | 接管方式 | 本机接管可用 | 仍需官方账号或云端 |
| --- | --- | --- | --- |
| Grok Build | 官方 / 本地 / 混合来源 + 本机代理与 CA（本地/混合模式下由网关负责摘要压缩） | Agent / Chat / Plan、本机子代理与工具、Rules / Skills / MCP、Checkpoint | Cloud Agents、Projects、Bugbot、Automations、Tab、CLI/IDE 插件、Remote Control、xAI 计费与 SSO |
| Devin | 可选本机网关，自配模型进入原生选择器（保留官方目录，支持备份恢复） | Cascade、Devin Local、本机工具、Rules / Memories / MCP、Checkpoint | 账号额度、Tab / Command / embedding、Devin Cloud、远程索引、外部平台集成 |
| Codex | 本地 / 混合模式 + 本机网关（仅改 `config.toml` 受管字段，可一键撤销） | Agent / TUI / exec、Plan、沙箱与审批、多会话、MCP / Skills / Hooks、图片输入 | ChatGPT Work、Codex Cloud、Remote Control、官方托管搜索 / 图像 / 语音 |
| Claude Desktop | 本机 Anthropic 网关 + `configLibrary` profile（组织托管时只读引导） | 桌面会话、本机工具、MCP / Skills / Hooks、Checkpoint、模型库路由 | Cloud session、Teleport、Ultrareview、云端定时任务、Remote Control、云端 WebSearch / WebFetch |
| Antigravity（Orchestrator++） | 本机网关单槽位替换 Executor Model（退出或关闭时自动清理配置） | 仅替换 Orchestrator 执行模型 | 主模型列表、规划模型与官方云端功能保持不变 |

各端受管配置、端口与详细说明见 [用户指南](./docs/user-guide.md)、[Devin 接入](./docs/devin-go-live.md) 与 [Codex 接入](./docs/codex-go-live.md)。

## 快速开始

**系统要求**：Windows x64 + 可用的 OpenAI Chat / Responses 或 Anthropic 兼容 API。

1. **安装**：从 [Releases](https://github.com/haxsd/haxsd-byok/releases/latest) 下载 `x64-setup.exe` 安装；或下载 `*-portable.zip` 解压即用（数据在同目录 `data\`，删目录即卸载）。
2. **配模型**：在「模型」页填写地址、API Key 与模型 ID，选择协议并点击「测试」。
3. **启接管**：在对应客户端页选好模型并启用网关，按页面提示应用配置：
   - **Grok Build**：先安装本地证书；进出官方模式需先保存工作并重开（本地 ↔ 混合无需重启）。
   - **Devin**：保存并重启本应用后按 [Devin 接入](./docs/devin-go-live.md) 应用。
   - **Codex**：点「应用到 Codex」后重开客户端或新建会话（见 [Codex 接入](./docs/codex-go-live.md)）。
   - **Claude Desktop**：先完全退出客户端（含托盘），应用接管后再启动。
4. **回滚**：Grok Build 切回官方模式，Codex / Claude 撤销接管即可恢复原配置。详见 [用户指南](./docs/user-guide.md)。

## 安全与合规

- **本地存储**：Key、设置与调用记录默认存于 `%USERPROFILE%\.haxsd-byok-devin-v3`（绿色版为程序旁 `data\`）；本地 CA 私钥仅留本机。搜索服务商（DeepSeek Search、Tavily、Brave Search API、Exa、Serper、Bocha、智谱 BigModel 及 Firecrawl、Parallel、TinyFish、AnySearch、OpenCode）的 API Key 同样只保存在本机数据库，仅发送给对应搜索服务；关闭全部本机搜索引擎不会删除这些已保存的 Key，也不影响 MCP 搜索工具或模型服务商自带的联网搜索。切勿将 Key、私钥或数据库上传到 Issue。
- **请求去向**：自配模型请求发往你填写的服务商；官方模型与账号请求仍发往官方。Grok Build 官方模式不写接管配置，也不记录官方调用。
- **Claude 订阅风险**：订阅 OAuth 接入（[说明](./docs/claude-account.md)）可能违反 Anthropic 条款并触发限流或封号，优先使用 Anthropic API Key。
- **免责**：本项目与 Grok Build、Devin、OpenAI、Anthropic 无隶属关系，使用前请自行确认并遵守相关条款。

## 常见问题

- **SmartScreen 拦截或提示“未知发布者”？** 安装包使用应用自身 Tauri 更新签名（非 Windows 代码签名），在 Releases 页确认来源后点「更多信息 → 仍要运行」即可。
- **和 `cursor-byok` 的关系？** 基于上游 [leookun/cursor-byok](https://github.com/leookun/cursor-byok) 演进，原 `haxsd/cursor-byok` 已删除。

## 开发、反馈与许可

构建与验证见 [开发说明](./docs/development.md)（常用命令见 `Makefile`）；第三方声明见 [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)。遇到问题先查 [故障排查](./docs/troubleshooting.md)，再提 [Issue](https://github.com/haxsd/haxsd-byok/issues)（附上版本与复现步骤，勿附敏感数据）。

沿用 [MIT 许可证](./LICENSE)。
