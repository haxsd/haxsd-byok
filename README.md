<div align="center">

# haxsd byok

**让 Grok Build（原 Cursor）、Devin、Codex 和 Claude Desktop 改用你自己的模型 API。装在 Windows 电脑上，不用换工具，调用记录和估算花费一眼能看到。**

[![Release](https://img.shields.io/github/v/release/haxsd/haxsd-byok)](https://github.com/haxsd/haxsd-byok/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64-blue)](https://github.com/haxsd/haxsd-byok/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue)](./LICENSE)

[下载 Windows 安装包](https://github.com/haxsd/haxsd-byok/releases/latest) · [用户指南](./docs/user-guide.md) · [故障排查](./docs/troubleshooting.md) · 简体中文 · [English](./README-EN.md) · [Русский](./README-RU.md)

</div>

![haxsd byok 主界面](./images/en-home-1.png)
## 为什么用它

- **不换工作流**：继续用 Grok Build、Devin、Codex 与 Claude Desktop 的界面和习惯，只把模型推理换成你配置的服务（需自备）。
- **模型自己管**：模型库支持 OpenAI Chat / Responses 与 Anthropic 协议，支持模型系列自动识别或手动指定、发现后多选添加和连接测试；Grok Build 可让官方模型和自配模型同时可用。
- **成本与诊断看得见**：每次调用的成败、耗时、Token、按参考单价估算的金额，以及开发者模式下的四端 Harness 健康诊断（续轮 KV 缓存命中、推理回放一致性、截断与断流告警），并支持一键复制本地化诊断报告。
- **桌面管理**：中英俄三语、多主题、托盘、应用内教程与签名更新。
- **速度、图片与外部接口**：Grok Build 里可为自配模型选择 Fast / Ultrafast 速度档；对话模型读不了图片时，可在「图片识别」用视觉模型先写成文字；「外部 API」可在本机提供 OpenAI / Anthropic 兼容接口（只监听本机、默认关闭、需密钥），让脚本或其他工具共用同一套模型库。
- **Antigravity 接入（Orchestrator++）**：内置插件可把自配模型绑定为 Antigravity 的执行模型（保留官方 Orchestrator 规划、省官方额度），也可整段对话直接用自配模型；模型、思考档位与上下文继承模型库，插件页只有「应用 / 撤销」两个动作。

## 支持的客户端

| 客户端 | 接管方式 | 说明 |
|---|---|---|
| Grok Build | 官方 / 本地 / 混合模型来源 + 本机代理与本地 CA | 只用自配模型选本地，官方模型同时可用选混合；本地模式不在模型库的模型会被明确拒绝，不会静默走官方。本地/混合模式下长会话的上下文压缩（自动与手动摘要）由本应用网关执行，官方模式仍由 Grok Build 自己压缩 |
| Devin | 可选本机网关 + 模型库模型进入原生选择器 | 添加的模型以原名直接出现在 Devin 原生选择器；保留官方目录；按端点设置结构识别的补丁，带备份恢复与自定义安装目录 |
| Codex（ChatGPT 客户端） | 本地 / 混合模式 + 本机网关 + “应用到 Codex” | 保留工具、终端、审批、沙箱与任务循环，只替换推理；混合模式需登录 ChatGPT，官方模型与自配模型同时可选；支持 Responses / Chat Completions / Anthropic；只改 `config.toml` 受管字段，撤销即恢复 |
| Claude Desktop | 本机 Anthropic 网关 + `%LOCALAPPDATA%\Claude-3p\configLibrary` 下的 profile | 组织策略托管时只读，只给手工配置引导 |
| Antigravity（插件接入） | 内置 Orchestrator++ 插件 + 本机网关 + Orchestrator / Executor 角色绑定 | 官方 Orchestrator 规划保留，执行模型可换成自配模型以节省官方额度；也可整段对话使用自配模型；模型、思考档位与上下文继承模型库，插件页只有「应用 / 撤销」两个动作，详见 [Antigravity 接入](./docs/antigravity-go-live.md) |

各网关默认关闭，只监听 `127.0.0.1`。受管配置、端口修改等细节见 [用户指南](./docs/user-guide.md) 与 [Codex 接入](./docs/codex-go-live.md)。

### 能力边界

| 客户端 | 本机接管可用 | 仍需官方账号或云端 |
| --- | --- | --- |
| Grok Build | Agent / Chat / Plan、本机子代理与工具、Rules / Skills / MCP、Checkpoint | Cloud Agents、Projects、Bugbot、Automations、Tab 补全、CLI / IDE 插件、Remote Control、xAI SSO、Grok Bot / Connectors / Plugins、xAI 预付余额与计费 |
| Codex | 本地 Agent / TUI / exec、Plan、工具、审批、沙箱、多会话、MCP / Skills / Plugins / Hooks、图片输入 | ChatGPT Work、Codex Cloud、Remote Control、官方托管搜索 / 图像 / 语音 |
| Devin | Cascade、Devin Local、本机工具、Rules / Memories / MCP、Checkpoint | 账号套餐与额度、Tab / Command / embedding、Devin Cloud、远程索引、Slack / Linear / Jira / Teams / GitHub 集成 |
| Claude | Claude Desktop 会话、本机工具、MCP / Skills / Hooks、Checkpoint、模型库路由 | Cloud session、Teleport、Ultrareview、云端定时任务、Remote Control、供应商侧 WebSearch / WebFetch、云账号能力 |
| Antigravity | Hub 的模型选择器与 Orchestrator / 执行器角色绑定、宿主模型生成与工具调用、IDE / CLI 配置写回 | Google 账号、套餐与额度；官方 Orchestrator 自身的规划仍走官方模型；Cloud Agents 等官方云端功能；Hub 需由本应用启动才能带上接入环境 |

接管只改变本机可控制的模型请求；登录、套餐、额度和厂商云端功能仍由对应客户端管理，不会绕过。

## 快速开始

**系统要求**：Windows x64；一个可用的模型服务（OpenAI Chat Completions / Responses 或 Anthropic 兼容接口）。

1. 从 [Releases](https://github.com/haxsd/haxsd-byok/releases/latest) 下载名称含 `x64-setup.exe` 的安装包并安装。不想安装时也可以下载 `*-portable.zip`，解压到可写目录后直接运行，数据保存在同目录的 `data\`，删除整个目录即卸载。
2. 在「模型」页添加地址、API Key 与模型 ID，选择协议，用「测试」确认可用。
3. **用 Grok Build**：在「Grok Build」页按提示安装本地证书，再选择模型来源。**进出官方模式会结束正在运行的 Grok Build，先保存工作并手动重新打开**；本地与混合模式之间切换不需要重启。
4. **用 Devin**：添加模型库里的模型（以原名直接出现在 Devin 原生选择器），再选默认模型、启用网关并保存；自定义安装目录在「高级」填写。重启应用后按 [Devin 接入](./docs/devin-go-live.md) 点「应用到 Devin」并验证。
5. **用 Codex**：在「Codex」页选择模型、启用网关并保存，点「应用到 Codex」，然后重新打开客户端或新建会话；详见 [Codex 接入](./docs/codex-go-live.md)。
6. **用 Claude**：在「Claude」页选择默认模型、启用网关并保存，再应用 Claude Desktop 接管；**Desktop 需先完全退出（含托盘），应用后再启动**。
7. **用 Antigravity**：先在「插件」页初始化插件运行时，打开内置 **Orchestrator++**，勾选模型并分配 Orchestrator / Executor 角色；**先完全退出 Antigravity**，再点「应用」由本应用启动；详见 [Antigravity 接入](./docs/antigravity-go-live.md)。

地址填写、升级、备份与恢复的完整步骤见 [用户指南](./docs/user-guide.md)。

![模型库与连接测试](./images/en-model-1.png)

## 数据、隐私与安全

- API Key、设置与调用记录默认保存在本机数据库 `%USERPROFILE%\.haxsd-byok-devin-v3`；绿色免安装版改为程序目录旁的 `data\`。自配模型请求发往你配置的服务商，官方模型与账号相关请求仍发往对应官方服务。Grok Build 官方模式不写 Grok Build 接管配置，也不记录其官方模型调用。
- 本地 CA 私钥只在本机，用于 Grok Build 本地代理。备份按敏感文件保管，不要把 API Key、CA 私钥或整个数据库发给别人或上传到 Issue。

## 合规

- Claude 订阅账号接入（[说明](./docs/claude-account.md)）用订阅 OAuth 作为模型来源，可能违反 Anthropic 的条款并导致限流或封号；优先使用 Anthropic API Key。本应用不伪装客户端，也无法保证平台不处罚。
- 本项目与 Grok Build、Devin、OpenAI、Anthropic 等厂商无隶属关系。接入会改写客户端本地配置，请自行确认并遵守目标客户端与模型服务商的条款。

## 常见问题

- **Windows 提示“未知发布者”或 SmartScreen 拦截？** 更新包使用本产品自己的 Tauri 更新签名，不等同于 Windows 代码签名。选择「更多信息 → 仍要运行」即可；正式分发版本以 Releases 页为准。
- **怎么回滚？** 切回官方模式后 Grok Build 不再经过本地网关；Codex 侧撤销“应用到 Codex”恢复原配置；Claude 侧撤销 Desktop 接管，移除本应用写入的 profile。详见 [用户指南](./docs/user-guide.md)。
- **和 cursor-byok 是什么关系？** 本项目基于上游 [leookun/cursor-byok](https://github.com/leookun/cursor-byok)；作者个人仓 `haxsd/cursor-byok` 已删除。

## 构建、反馈与许可

开发环境、构建与验证见 [开发说明](./docs/development.md)（常用命令在根目录 `Makefile`）；第三方组件与许可见 [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)。遇到问题先看 [故障排查](./docs/troubleshooting.md)，再提 [Issue](https://github.com/haxsd/haxsd-byok/issues)，附上版本与出错步骤（勿附 Key、CA 私钥或数据库）。

基于 [leookun/cursor-byok](https://github.com/leookun/cursor-byok)，沿用 [MIT 许可证](./LICENSE)。
