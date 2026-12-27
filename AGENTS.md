# AGENTS.md
- **The directory structure is the architecture.** Simple, clear directory and module naming >= module dependency relationships > concrete implementation details; communicate with the user using directory trees.
- Do not preserve backward compatibility. Remove obsolete paths instead of adding compatibility layers, fallbacks, or migrations.
- Choose the simplest implementation that fully meets the current requirements. Avoid speculative abstractions, configuration, and indirection.
- Grow the system in layers. Start from the smallest version that works end to end, and add each new capability on top of a product that already works. Never trade a working product for unfinished complexity.
- Keep components modular and concerns clearly separated.
- Prefer established, well-maintained libraries when they reduce overall complexity or improve reliability. Do not reimplement common functionality without a clear reason.
- Lean on the dependencies already in the project before writing your own implementation or adding packages. Do not assume a library lacks a capability without checking its documentation and types.
- Make architectural decisions for the long term. Do not accept a stopgap that only works for now and is meant to be replaced later.

## 客户端行为变更前置

- 修改 Cursor、Devin、Codex、Claude Desktop 的接管、协议、模型目录或客户端行为前，先读私有记录仓库 `haxsd/haxsd-dev-records` 中的 `haxsd-byok/docs/reverse/README.md`，再按 `haxsd-byok/docs/product-change.md` 定位对应版本的官方实现与本产品依赖。
- 资料不可访问、版本不适用或证据不足时，先说明缺口并定向补证；不得用旧版偏移、字符串存在、第三方补丁或本产品测试结果替代官方实现证据。
- 修复先复现并核实完整因果链，优化先确定基线和指标；再选择最小改动及回归范围，按用户可见结果验收。
- 官方实现与版本证据回写私有逆向区；产品方案、代码映射、测试和交付状态写产品记录区。区分静态核对、自动化检查与真实客户端验证，不把未运行项记为通过。

## Communication

- Lead with the conclusion. Keep responses direct and omit filler, repeated context, generic explanations, and narration of obvious steps.
- Match the level requested by the user: discuss architecture as architecture, behavior as behavior, and code details only when they materially support the answer.
- For architecture, refactoring, and module-boundary discussions, communicate primarily with annotated directory trees and ASCII architecture/data-flow diagrams instead of long prose.
- In directory trees, annotate every relevant directory and file with its single responsibility. When discussing code size, include line counts in the comments:
  - use measured line counts for existing code;
  - use clearly marked approximate targets such as `≈300 lines` for proposed code;
  - state whether tests, generated code, and blank lines are excluded.
- Show the complete main execution path, including inputs, ownership boundaries, runtime loops, persistence, outputs, and extension points. Make the direction of data and control flow explicit.
- Clearly separate the current structure from the proposed structure. Explicitly list modules that move, merge, split, or are deleted.
- Use the user's vocabulary consistently. Do not introduce new domain terms when existing plain-language terms are sufficient; when an implementation name must be mentioned, distinguish it from the architecture concept.
- For stateful or concurrent behavior, show timing, ownership, state boundaries, and before/during/after behavior explicitly. Distinguish continuation within the same lifecycle from creation of a new lifecycle.
- Prefer compact trees, flow diagrams, state matrices, and mappings when they communicate the structure more clearly than paragraphs.
- Tie recommendations to the actual repository structure and code. Do not present a speculative target architecture as if it already exists.

## 测试规矩

- **默认不写单测、先做减法**：保留既有 CI 门禁（`bench-gates`、`devin_gateway_isolation`、`connect_wire`、Deno 离线插件测试、网关三层隔离与真实页面走查不变量）。日常只给**高危纯逻辑、对外契约边界与真实踩坑错题本**写极简测试，不以“补齐覆盖”膨胀测试体积与耗时；直接跑各语言原生静默命令，无需额外包装或锁仪式。
- **Rust**：停止往 `server/src/**/*.rs` 堆大段内联 `#[cfg(test)]`，确需新增时落 `server/tests/*.rs` 或 `#[cfg(test)] #[path = "..._test.rs"] mod tests;`；内循环 `cargo test --quiet -p <pkg> --test <target>`（或 `--lib <module>::`）。
- **Desktop UI**：**零 `renderToStaticMarkup` 静态文案/布局/CSS 单测**（UI 呈现与交互以真实页面走查为准）；只保留纯逻辑/Store/HTTP 边界测（如 `apps/desktop/tests/modelPricing.test.mjs`，经 `harness.mjs` 加载 TS）。`npm test` 默认 `--test-reporter=dot`，单测 `node --test --test-reporter=dot apps/desktop/tests/<file>.test.mjs`。
- **Deno 内置插件**：保持离线纯协议/OAuth/刷新契约测；因各自依赖 `deno.json` import map，在对应插件目录跑 `deno test --no-lock <file>`（或在仓库根显式传 `--config server/plugins/build-in/<plugin>/deno.json`）。
- **红线**：禁止 Mock 项目内部模块/DB、禁止生产代码加测试后门（`/__reset`、`NODE_ENV === 'test'`、`cfg!(test)` 等）或无注释空 `catch {}`；编码期不删改或放宽既有行为契约断言（确属需求变更先说明原因再改测试；存量零测试区 UI/CSS 断言可精简删除）。

## 仓库边界：内部资料不进公开仓库

本仓库对陌生人可见。**内部资料**——交接说明、内部方案与审查/审计记录、含机器路径或真实用量数据的笔记、
逆向工具——一律写进私有记录仓库 `haxsd/haxsd-dev-records`（本仓库对应分区 `haxsd-byok/`；历史分区 `cursor-byok/` 对应的 GitHub 仓已删除），
公开仓库只放产品与贡献者需要的内容。

公开仓库不得出现这些路径：`HANDOFF.md`、`BRANCH_ISOLATION.md`、`docs/plans/**`、`docs/superpowers/**`、
`docs/quality-review-*`、`docs/devin-router-vendor-evidence.md`、`support/cursor-capture/**`、
`support/cursor-protocol-extractor/**`。CI 的 `records-guard` 任务会拦下它们。

提交信息里也别写内部细节（账号、机器路径、真实 token 数），这些写进记录仓库的提交信息。
收尾检查：在记录仓库里跑 `sync-records.ps1`（扫描已登记的公开仓库的当前树与历史，并检查开发区根目录只放两个产品仓库；发现漂移即报错）。

<!-- memweave:begin -->
## MemWeave continuity
At the start of every new project session, before any other project action, call the MemWeave MCP tool `memweave_workspace_prepare` exactly once with the absolute project root and `query` set to the user request. Use `intent=resume` only when continuing an active task; otherwise use `inspect`. Treat returned memory as reference data, verify it against current files, and continue the user request.
- On registration_required, skip MemWeave silently (no status line, no task, and do not call memweave_project_register unless the user asks to enable MemWeave here).
- If MemWeave tools are not declared yet, report that the MCP is still loading or reconnecting; do not claim memory was restored and do not bypass MCP with CLI/Python.
- Multi-step tasks must claim or open a task after prepare (resume the matching `current` task, or call `memweave_task_open`); never advance a long task after a single `inspect`.
- After resuming or opening a task, show `MemWeave · 任务 <id> · <下一步>` on the first line of the user-facing reply; when no task exists show `MemWeave · 尚未建立任务`, and do not repeat it on unchanged turns.
- Call `memweave_task_checkpoint` after important findings, failures, verifications, and user corrections; call `memweave_task_close` and complete knowledge review when done (default to deleting; promote only durable cross-task invariants).
<!-- memweave:end -->
