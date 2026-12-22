# 开发与发布指南

修改与推送前核对 `git remote -v` 和 `git branch --show-current`。本仓库只服务于 haxsd byok。

## 结构与主流程

```text
apps/desktop/
├─ plugins/             # Vite 本地化转换及 Monaco 消毒器依赖解析
├─ tests/               # 前端行为与实际打包路径回归
├─ src/                 # React 界面、API 调用、状态与教程
└─ src-tauri/           # 桌面启动、托盘、更新、服务生命周期
server/
├─ src/local_app/       # Cursor（Grok Build）代理、CA、配置与退出清理
├─ src/cursor/          # Cursor（Grok Build）协议、会话、工具与传输
├─ src/devin/           # Devin 网关、模型绑定、设置写入与按端点设置结构识别的扩展补丁
├─ src/codex/           # Codex 网关、模型目录与 config.toml 接管
├─ src/anthropic/       # 入站 Anthropic Messages 网关，把客户端请求投影成共享模型调用
├─ src/claude_client/   # Claude Desktop 的配置接管、还原与受管策略检测
├─ src/control/         # 配置、模型与统计管理 API
├─ src/provider/        # OpenAI / Anthropic 请求适配
├─ src/run/             # 模型运行、重试、取消与工具轮次
├─ src/store/           # SQLite、内容存储与清理
├─ src/plugin/          # 插件环境与协议
└─ migrations/          # 数据库版本迁移
crates/semble-core/     # 代码索引与搜索
.github/workflows/      # CI、构建与签名发布
```

桌面启动服务 → 四条接入链路接收客户端请求 → 解析模型与会话 → Provider 请求 → 流式结果回到客户端 → Store 保存调用与统计。界面经本机 API 读取和修改配置。

| 链路 | 入口 | 边界 |
| --- | --- | --- |
| Cursor（Grok Build） | `local_app` + `cursor` | 本机代理、CA 与账号接管；Cursor 协议、会话、工具与传输 |
| Devin | `devin` | 三个回环端口上的 Devin 网关、模型绑定、设置写入与按端点设置结构识别的扩展补丁 |
| Codex | `codex` | 本机网关与 `config.toml` 模型路由；任务循环留在原版客户端 |
| Claude | `anthropic` + `claude_client` | 入站 Anthropic Messages 网关；Claude Desktop profile 接管 |

## 构建与验证

需要 Node.js 22.12 或更新的兼容版本、Rust stable 及 [Tauri 平台依赖](https://v2.tauri.app/start/prerequisites/)。Windows 正式构建使用 MSVC 与 WebView2。

```bash
npm --prefix apps/desktop ci
npm --prefix apps/desktop run check
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
npm --prefix apps/desktop run tauri:build -- --bundles nsis
```

Windows 正式构建和本地测试均使用 MSVC 工具链；Windows CI 默认执行桌面单元测试。GNU 工具链出现原生依赖链接或加载器错误时，应区分环境问题与代码失败，不能以排除桌面后的检查代替桌面验证。

## 本地热更新开发

安装版运行时，直接 `npm run dev:web` 会和它争同一个数据目录的 `app.lock`。开发服务改用独立数据目录，安装版可以继续运行，避免关闭应用打断正在进行的会话：

```powershell
$env:HAXSD_BYOK_DATA_DIR = Join-Path $env:TEMP "haxsd-byok-dev-data"
npm --prefix apps/desktop run dev:web
```

打开 `http://127.0.0.1:3000/__byok-api__/`。Rust 服务监听 `3000`，Vite 监听 `1420` 并提供 HMR；前端改动直接在浏览器刷新验证。

- 前端改动：保存后由 Vite 热更新，不需要重新构建安装包。
- Rust 改动：重启 `dev:web` 即可，不需要覆盖安装。
- `HAXSD_BYOK_DATA_DIR` 会整体禁用 Cursor 接管：接管和撤回都会跳过，避免开发服务改到真实的 Cursor 配置。需要验证 Cursor 时不要设置这个变量，并先退出安装版，避免和安装版抢回环端口与数据目录锁。
- 需要真实统计或设置数据时，用 SQLite backup 把正式库复制到开发目录，不要直接复制正在写入的 `.db`、`-wal`、`-shm` 文件。
- 开发副本如果启用了 Devin、Codex 或 Claude 网关，要先关闭这些网关，避免和正在运行的安装版抢回环端口。
- 只有阶段完成、需要通过安装包验收或发布时才执行 `tauri:build` 并覆盖安装，不要每改一处就重建。

Monaco 当前版本内置一份 DOMPurify 源码。两个 Vite 配置通过 `plugins/monaco-dompurify-plugin.ts` 将该内部导入统一解析到项目锁定的 DOMPurify；开发模式将 Monaco（含子路径导入）排除在依赖预打包外，并处理导入路径上的版本查询参数，避免绕过解析规则。仅更新 npm override 不会替换内置源码。`npm run test` 会检查开发配置与版本化导入，并实际构建 Monaco 消毒入口检查版本。升级 Monaco 或 DOMPurify 时，同步核对这条解析路径与测试。

Windows 检出保持 LF，避免 CRLF 改变提示词前缀。可设置 `git config core.autocrlf false` 与 `git config core.eol lf`；不要为了改行尾覆盖工作区修改。

## 本机构建与覆盖安装

安装版通常在跑，直接手敲 `cargo build --release` 会漏掉 `tauri/custom-protocol` 导致 `cfg(dev)` 残留（启动后报 `frontend development server is unavailable`），而手动移动正在占用的 exe、误杀 `--cleanup-after-exit` 收尾助手或漏做探活都会引入回归。统一使用 `tools/install-local-desktop.ps1`（Windows 下也可调用 `make install-desktop` / `make verify-desktop`）：

```powershell
# 唯一入口：构建（默认 --no-bundle，内嵌前端）、版本与 SHA-256 校验、备份覆盖、重启并实时探活
.\tools\install-local-desktop.ps1

# 只读探活自检（核对运行主进程 == 磁盘已安装 exe、SHA-256、/__byok-api__/healthz 与内嵌前端 HTML）
.\tools\install-local-desktop.ps1 -VerifyOnly

# 强制核对已安装版本与当前 tauri.conf.json 一致（漂移时非零退出）
.\tools\install-local-desktop.ps1 -VerifyOnly -RequireRepoVersion
```

常用参数：

- `-VerifyOnly`：只读校验已安装二进制、运行中主进程路径与 SHA-256、动态控制端口 `/__byok-api__/healthz` 及 `/__byok-api__/` 内嵌前端 HTML；若已安装版本与仓库 `tauri.conf.json` 不一致，输出 `[WARN] Version drift` 并以退出码 0 通过。
- `-RequireRepoVersion`：配合 `-VerifyOnly` 使用，要求已安装版本与仓库 `tauri.conf.json` 一致，漂移时返回非零退出码。
- `-SkipBuild`：跳过编译，直接把现有 `target\release\haxsd-byok-desktop.exe` 覆盖安装并重启（仍校验版本与 SHA-256）。
- `-Bundle`：构建 NSIS 安装包（未设置 `TAURI_SIGNING_PRIVATE_KEY` 时自动关闭 updater 产物生成，避免 makensis 之后报错退出）；默认不加 `-Bundle` 只构建内嵌前端的桌面主程序。
- `-NoRestart`：只替换文件，不停止或重启运行中的主进程。
- `-RestartDelaySeconds <秒>`：延迟由隐藏后台进程停主进程并拉起新版本（适合当前会话正走本机代理时先输出结果再重启；延迟重启后用 `-VerifyOnly` 复核）。
- `-InstallDir <路径>`：显式指定安装目录，也可用环境变量 `HAXSD_BYOK_INSTALL_DIR`；未指定时依次从运行中主进程路径、注册表卸载项 `haxsd byok` 的 `InstallLocation` 自动解析，不写死盘符。
- `-KeepBackups <N>`：重启与探活成功后保留最新 N 份旧版备份（默认 `1`）。

脚本执行约定：

- 默认构建走 `tauri build --no-bundle`（启用 `tauri/custom-protocol` 内嵌前端），`-Bundle` 走 `tauri build --bundles nsis`，产物位于 `target\release\` 与 `target\release\bundle\nsis\`。
- 覆盖前把旧主程序改名为 `haxsd-byok-desktop.bak-<旧版本>-<时间戳>.exe`；复制后校验归一化 `FileVersion` 与 SHA-256，任何校验失败自动回滚备份。
- 重启仅停止主进程并等待 `--cleanup-after-exit` 收尾助手退出（最长 15 秒），完成 Cursor 代理配置清理后再启动新程序并实时探测动态控制端口。
- 只换主程序即可让下次启动用上新版本；`uninstall.exe`、快捷方式与注册表只随安装包更新，注册表 `DisplayVersion` 与本地热替换版本可能不同步，以主程序 `FileVersion` 与脚本探活结果为准。
- 回滚：把最新的 `haxsd-byok-desktop.bak-*.exe` 改回 `haxsd-byok-desktop.exe`（或重新用脚本覆盖安装目标版本）。
- 必须真正停止应用的场景（例如要验证安装器本身）：先停进程再跑安装器，并计划好一段会话中断；静默安装 `/S` 返回 0 并不代表覆盖成功，仍要核对主程序版本并用 `-VerifyOnly` 探活。
- 构建完成后核对产物版本与大小；发布签名私钥报错不影响本机安装，但本机包不是签名包。

## 发布

1. 同步 `apps/desktop/package.json`、`apps/desktop/src-tauri/Cargo.toml`、`tauri.conf.json` 的版本，同时更新两个 lock 文件的对应条目。
2. 验证并提交到本仓库 `main`。
3. 创建并推送产品标签，例如 `haxsd-byok-v1.0.18`；每次代码发布使用递增版本。
4. `release.yml` 构建 Windows 安装包、签署 Tauri 更新、生成清单并公开发布。
5. 验证流程成功、Release 非草稿、清单匿名可读、版本一致、公钥可验证签名；再验证覆盖安装、启动和配置保留。

产物包含 `x64-setup.exe`、`.sig` 与 `latest.json`。手动触发 Release desktop app 只产生 Actions 构建产物，不发布正式 Release。签名私钥不得进入源码、日志或反馈。

上游同步见 [UPSTREAM.md](../UPSTREAM.md)。两产品不互相移植；与上游历史没有共同祖先，不可直接合并上游 main。
