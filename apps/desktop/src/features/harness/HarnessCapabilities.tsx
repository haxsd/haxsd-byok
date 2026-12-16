import { TitledCard } from "../../shared/ui/TitledCard";
import styles from "./HarnessCapabilities.module.scss";

type Client = "cursor" | "codex" | "devin" | "claude" | "antigravity";

/**
 * One shared list for every takeover page: local features stay usable, while
 * vendor cloud/account features remain official. Keep this deliberately short;
 * the goal is to tell users where the boundary is, not to document every menu.
 */
export function HarnessCapabilities({ client, collapsible = false }: { client: Client; collapsible?: boolean }) {
  let usable: string[] = [];
  let official: string[] = [];

  if (client === "cursor") {
    usable = [
      t("Agent、Chat、Plan 和本地子代理"),
      t("本地 Rules、Skills、MCP、工具与 Checkpoint"),
      t("本地文件、终端、浏览器和提交信息"),
      t("模型库路由与连接测试"),
    ];
    official = [
      t("Cloud Agents、Projects、Bugbot 与 Automations"),
      t("Tab 补全的独立模型通道"),
      t("CLI（grok-build）、JetBrains/Zed/Neovim 集成"),
      t("Remote Control 的账号配对与云端中继"),
      t("xAI SSO 登录身份"),
      t("Grok Bot、Connectors 与 Plugins"),
      t("xAI 预付余额与计费"),
    ];
  } else if (client === "codex") {
    usable = [
      t("本地 Agent、TUI、桌面线程和 exec"),
      t("Plan、工具、审批、沙箱和多会话"),
      t("本地 MCP、Skills、Plugins、Hooks 与代码审查"),
      t("模型库路由"),
      t("图片输入（模型声明支持时）"),
    ];
    official = [
      t("ChatGPT Work、Codex Cloud 等云端任务"),
      t("Remote Control 的账号配对与中继"),
      t("官方托管 Web 搜索"),
      t("云端浏览器与厂商托管工具"),
    ];
  } else if (client === "devin") {
    usable = [
      t("Cascade、Devin Local 和本机工具"),
      t("Rules、Memories、MCP 与本地文件编辑"),
      t("模型选择、默认模型和本地 Checkpoint"),
      t("本地预览和终端执行"),
    ];
    official = [
      t("官方模型、登录与账号额度"),
      t("Tab 补全、内联 Command 和 embedding"),
      t("Devin Cloud 会话与远程索引"),
      t("Slack、Linear、Jira、Teams、GitHub 集成"),
    ];
  } else if (client === "antigravity") {
    usable = [
      t("Orchestrator / Executor 模型角色分配"),
      t("由本机网关把模型库里的模型暴露给 Antigravity"),
      t("自动启用网关并以接入模式启动 Antigravity Hub"),
      t("本地会话与模型选择器"),
    ];
    official = [
      t("Antigravity 账号、订阅与额度"),
      t("官方模型目录与云端模型"),
      t("云端任务、Remote 与厂商托管工具"),
      t("Antigravity CLI / IDE 独立配置"),
    ];
  } else {
    usable = [
      t("Claude Desktop 会话、Agent 和工具"),
      t("本机子代理、后台会话、MCP、Skills 与 Hooks"),
      t("Checkpoint、Rewind 与自动压缩"),
      t("模型库路由"),
    ];
    official = [
      t("Claude Code CLI / IDE（独立配置）"),
      t("Cloud session、Teleport 与 Ultrareview"),
      t("云端定时任务与 Remote Control 中继"),
      t("WebSearch / WebFetch（取决于供应商）"),
      t("Claude Desktop 的云账号与厂商托管能力"),
    ];
  }

  return (
    <TitledCard
      title={t("能力与限制")}
      collapsible={collapsible}
      storageKey={collapsible ? `harness-capabilities:${client}` : undefined}
    >
      <div className={styles.grid}>
        <section className={styles.group}>
          <strong className={styles.groupTitle}>{t("本机接管可用")}</strong>
          <ul className={styles.items}>{usable.map((item) => <li key={item}>{item}</li>)}</ul>
        </section>
        <section className={styles.group}>
          <strong className={styles.groupTitle}>{t("不随本机接管")}</strong>
          <ul className={styles.items}>{official.map((item) => <li key={item}>{item}</li>)}</ul>
        </section>
      </div>
    </TitledCard>
  );
}
