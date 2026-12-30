import type { Locale } from "../i18n/runtime";
import { clipConsoleBody, errorBodyMessage, errorBodyNeedsConsole } from "./utils/errorBody";

export type ModelType = "openai" | "anthropic";

export type ModelFamily =
  | "default"
  | "openai"
  | "claude"
  | "deepseek"
  | "gemini"
  | "grok"
  | "kimi"
  | "glm"
  | "qwen"
  | "minimax";

export interface Model {
  model_hash: string;
  sort_order: number;
  display_name: string;
  group_name: string | null;
  type: ModelType;
  model_family: ModelFamily;
  base_url: string;
  use_full_url: boolean;
  /** 凭据只留在服务端：这里只说明"已配置"，明文永远不回传。 */
  api_key_configured: boolean;
  tooltip_data: string;
  model_id: string;
  reasoning_effort: string | null;
  openai_endpoint: string;
  openai_extra_params_enabled: boolean;
  openai_extra_params: Record<string, unknown>;
  custom_headers_enabled: boolean;
  custom_headers: Record<string, string>;
  anthropic_extra_params_enabled: boolean;
  anthropic_extra_params: Record<string, unknown>;
  context_window_tokens: number | null;
  max_completion_tokens: number | null;
  anthropic_max_tokens: number | null;
  anthropic_thinking_effort: string | null;
  thinking_budget_tokens: number | null;
  /** 能否接收图片输入；Cursor / Devin / Codex 的模型目录按它声明。缺省 true。 */
  supports_images: boolean;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface ModelInput {
  sort_order: number;
  display_name: string;
  group_name: string | null;
  type: ModelType;
  model_family?: ModelFamily;
  base_url: string;
  use_full_url: boolean;
  /** 新建时必填；编辑时留空表示沿用已保存的凭据。 */
  api_key: string;
  tooltip_data: string;
  model_id: string;
  reasoning_effort: string | null;
  openai_endpoint: string;
  openai_extra_params_enabled: boolean;
  openai_extra_params: Record<string, unknown>;
  custom_headers_enabled: boolean;
  custom_headers: Record<string, string>;
  anthropic_extra_params_enabled: boolean;
  anthropic_extra_params: Record<string, unknown>;
  context_window_tokens: number | null;
  max_completion_tokens: number | null;
  anthropic_max_tokens: number | null;
  anthropic_thinking_effort: string | null;
  thinking_budget_tokens: number | null;
  /** 缺席表示不改：新建按支持图片处理，编辑保持已保存的值。 */
  supports_images?: boolean;
}

export interface ModelDiscoveryInput {
  type: ModelType;
  base_url: string;
  /** 留空并带上 model_hash 时，服务端用已保存的凭据发起发现请求。 */
  api_key: string;
  model_hash?: string;
  custom_headers_enabled: boolean;
  custom_headers: Record<string, string>;
}

export interface LegacyModelImportPreviewItem {
  model_hash: string;
  display_name: string;
  model_id: string;
  type: ModelType;
  existing: boolean;
}

export interface LegacyModelImportPreview {
  source: string;
  total: number;
  new_models: number;
  existing_models: number;
  models: LegacyModelImportPreviewItem[];
}

export interface LegacyModelImportResult {
  imported: number;
  skipped: number;
  total: number;
}

export interface ModelConnectivityResult {
  duration_ms: number;
  first_valid_response_ms: number | null;
  output_tokens: number;
  tokens_per_second: number;
  tokens_estimated: boolean;
  output: string;
}

export type CaState = "missing" | "untrusted" | "ready" | "invalid";
export type IntegrationState = "disabled" | "enabled" | "degraded";
/** 模型来源模式：官方 / 本地 / 混合。 */
export type CursorMode = "official" | "local" | "mixed";
/** 客户端当前用的账号：没有 / 我们注入的本地账号 / 用户自己的账号。 */
export type CursorAccountState = "missing" | "local" | "official";
export interface CursorAccount {
  state: CursorAccountState;
  email: string | null;
}
/** 官方模型目录最近一次抓取的成败；本地模式不使用官方目录。 */
export interface CatalogHealth {
  last_success_ms: number | null;
  last_failure_ms: number | null;
  last_failure: string | null;
}
export interface CursorHarnessStatus {
  platform: string;
  ca: CaState;
  mode: CursorMode;
  configured_models: number;
  enabled_models: number;
  integration: IntegrationState;
  settings_applied: boolean;
  /** Cursor 的代理配置由另一个软件写入：我们不覆盖它，界面要说明这件事。 */
  foreign_configuration: boolean;
  proxy_url: string | null;
  ca_install_command: string | null;
  account: CursorAccount;
  catalog: CatalogHealth;
  /** 客户端最近一次用了网关还没实现的运行时/协议；非空时提示用户完全重启 Cursor。 */
  runtime_mismatch?: {
    kind: "inference_local_model" | "unknown_append" | string;
    model_id: string | null;
    conversation_id: string | null;
    detected_at_ms: number;
    count: number;
  } | null;
}

export interface PortSettings {
  proxy_port: number;
  service_port: number;
}

/** 运行副本的自证信息：版本、可执行文件路径、数据目录。 */
export interface AppInfo {
  version: string;
  executable_path: string;
  data_dir: string;
  /** 绿色免安装版：没有安装器，数据与 WebView2 缓存都在程序目录旁。 */
  portable: boolean;
}


export interface DevinModelBinding {
  model_uid: string;
  model_hash: string;
  display_name: string;
  context_window_tokens: number | null;
  enabled: boolean;
}

export interface DevinSettings {
  enabled: boolean;
  api_port: number;
  inference_port: number;
  local_api_port: number;
  /** Every request the gateway does not serve locally is forwarded here. */
  upstream_api_url: string;
  bindings: DevinModelBinding[];
  /** Devin-side model UID selected when the client opens. */
  default_model_uid: string | null;
}

/** Codex 的接入模式：本地只发布自有模型；混合同时发布官方模型与自有模型。 */
export type CodexMode = "local" | "hybrid";

/** Reported by the server: the gateway ports belong to another origin, so the page cannot probe them. */
export interface CodexSettings {
  enabled: boolean;
  port: number;
  home: string;
  model_hashes: string[];
  default_model_hash: string | null;
  mode: CodexMode;
}

/** 一个受管字段与接管快照的差异：`applied`/`current` 是 TOML 值的渲染文本（未设置时是空串）。 */
export interface CodexConfigConflict {
  key: string;
  applied: string;
  current: string;
}

/**
 * Codex 冲突/不可用状态的机器可读分类。
 *
 * `managed`：管理员 requirements 覆盖路由；`local_drift`：端点仍归本机但目录/模型漂移；
 * `foreign_provider`：别家 provider/端点占用；`policy_unavailable`：策略读取失败；
 * `incomplete_update`：配置已写但最终收据缺失；`unreadable`：配置/收据无法解析。
 */
export type CodexConflictKind = "none" | "managed" | "local_drift" | "foreign_provider" | "policy_unavailable" | "incomplete_update" | "unreadable";

/** 管理员 requirements 与本次发布路由的差异。 */
export interface CodexManagedConflict {
  field: string;
  required: string;
  published: string;
}

export interface CodexStatus {
  enabled: boolean;
  listening: boolean;
  port: number;
  mode: CodexMode;
  configured: boolean;
  config_conflict: boolean;
  /** 有接管凭证：撤销接管随时可用，哪怕受管字段被外部改过。 */
  restorable: boolean;
  /** 与接管快照不一致的受管字段；没有差异时是空数组。 */
  conflicts: CodexConfigConflict[];
  /** 冲突的机器可读分类；当前服务端总会返回。 */
  conflict_kind: CodexConflictKind;
  /** 当前 provider/base_url/token 仍等于接管时发布的那一条。 */
  route_owned: boolean;
  /** 管理员 requirements 中真正改变请求出口的要求。 */
  managed_conflicts: CodexManagedConflict[];
  /** 撤销时因为用户后来改过而保留下来的受管字段；普通状态读取为空。 */
  restore_preserved: string[];
  /** requirements 读取/解析失败的原因；此时仍可凭有效收据撤销。 */
  managed_error: string | null;
  /** 当前只核对本地系统 requirements 层。 */
  managed_scope: "local_system_only";
  /** Codex 配置目录里存在有效的 ChatGPT 登录凭据；接管只换模型请求凭据，不碰它。 */
  chatgpt_signed_in: boolean;
  home: string;
  calls: number;
  last_error: string | null;
}

/** Codex 桌面界面的 Statsig 本地缓存状态；与接管配置无关。 */
export type CodexUiCacheState = "ready" | "restorable" | "blocked" | "missing" | "unsupported";

export interface CodexUiCacheStatus {
  state: CodexUiCacheState;
  cache_present: boolean;
  backup_present: boolean;
  codex_running: boolean;
}

export interface DevinGatewayPorts {
  api: number;
  inference: number;
  local_api: number;
}

export interface DevinStatus {
  enabled: boolean;
  listening: boolean;
  ready: boolean;
  bound_ports: DevinGatewayPorts | null;
  calls: number;
  last_call_success: boolean | null;
  last_call_at_ms: number | null;
}

/** Claude 网关设置：模型字段存模型库里的 `model_hash`，不是显示名。 */
export interface ClaudeSettings {
  enabled: boolean;
  port: number;
  default_model_hash: string | null;
  sonnet_model_hash: string | null;
  opus_model_hash: string | null;
  haiku_model_hash: string | null;
}

/**
 * Claude Desktop 的接管状态。
 *
 * `managed` 表示配置由系统策略托管，我们不会改写；`stale` 表示客户端文件仍与接管
 * 收据一致，但网关地址、令牌或模型列表已经变了——客户端还指着旧配置，需要重新应用。
 * 运行状态由独立的 `running` 表达，不覆盖配置是否已应用。
 */
export type ClaudeTakeoverState = "missing" | "ready" | "applied" | "stale" | "conflict" | "managed";

/** Claude Desktop 读到的配置来源：本地配置或两级系统策略。 */
export type ClaudeConfigSource = "none" | "local" | "user_policy" | "machine_policy";

/**
 * 服务端判定的冲突或提示。
 *
 * `code` 是稳定标识（同一类问题永远同一个值），`message` 是给人看的说明；`blocking`
 * 为 true 时写入会覆盖别人的配置，界面必须把它和"只提示"分开呈现。
 */
export interface ClaudeTakeoverConflict {
  code: string;
  key: string | null;
  message: string;
  blocking: boolean;
}

export interface ClaudeDesktopTakeover {
  state: ClaudeTakeoverState;
  config_source: ClaudeConfigSource;
  profile_path: string;
  backup_path: string;
  /** 接管收据存在且属于当前安装：撤销只在这时为 true。 */
  restorable: boolean;
  /** Claude Desktop 进程正在运行：运行中可以保留 applied/stale，但不能写入。 */
  running: boolean;
  conflicts: ClaudeTakeoverConflict[];
  /** Claude Desktop 只能手工填第三方推理配置：为 true 时页面走引导视图。 */
  guided: boolean;
}

export interface ClaudeTakeover {
  desktop: ClaudeDesktopTakeover;
}

/**
 * Claude 网关的运行状态。
 *
 * `models` 是当前映射里实际可用、且 `GET /v1/models` 会返回的模型数，不是哈希数组。
 */
export interface ClaudeStatus {
  enabled: boolean;
  listening: boolean;
  port: number;
  base_url: string;
  token: string;
  models: number;
  default_model_hash: string | null;
  calls: number;
  last_error: string | null;
}

/**
 * 一次令牌轮换的结果。
 *
 * Desktop 处于 applied/stale/running 时服务端直接拒绝轮换，要求先撤销 Desktop 接管。
 */
export interface ClaudeTokenRotation {
  token: string;
}

export interface ClaudeDesktopModel {
  model_hash: string;
  label?: string;
}

export interface ClaudeDesktopTakeoverInput {
  action: "apply" | "undo";
  models: ClaudeDesktopModel[];
}

/** Orchestrator++（Antigravity 自定义执行模型）持久化设置。 */
export interface AntigravityExecutorSettings {
  enabled: boolean;
  port: number;
  model_id: string;
}

export interface AntigravityExecutorSettingsUpdate extends AntigravityExecutorSettings {
  /** 关闭自定义执行模型时，若 Hub 正在运行，是否顺手以原生模式重启 Hub。 */
  restart_hub?: boolean;
}

export interface AntigravityExecutorStatus {
  enabled: boolean;
  listening: boolean;
  port: number;
  endpoint: string | null;
  model_id: string;
  model_display_name: string | null;
  catalog_model_key: string | null;
  hub_installed: boolean;
  hub_path: string | null;
  hub_running: boolean;
  has_residual_config: boolean;
  catalog_fetches: number;
  experiments_fetches: number;
  executor_requests: number;
  last_error: string | null;
}

export interface DevinHostPorts {
  api_port: number;
  inference_port: number;
  local_api_port?: number | null;
}

export interface DevinHostStatus {
  path: string;
  compatible: boolean;
  unconfigured: boolean;
  configured: boolean;
  parts: { api: boolean; inference: boolean };
  ports: DevinHostPorts | null;
  backup_path: string;
  backup_available: boolean;
  current_sha256: string;
  backup_sha256: string | null;
  restore_receipt: DevinHostReceipt | null;
  extension: DevinExtensionStatus;
  message: string;
}

export interface DevinHostReceipt {
  path: string;
  backup_path: string;
  /** 设置文件原本不存在时为 null，恢复会删除本应用创建的文件。 */
  original_sha256: string | null;
  patched_sha256: string;
  ports: DevinHostPorts;
}

/**
 * `extension.js` 的一次性接入补丁状态。
 *
 * 设置文件只给出端点；打包版 Devin 只有在补丁写入后才会读取它们，所以状态面板
 * 必须同时看到 `settings.configured`、`extension.compatible` 和 `extension.patched`。
 * `patched` 也用于保留旧补丁的安全恢复，不单独保证新版仍按显式端点路由。
 */
export interface DevinExtensionStatus {
  path: string | null;
  version: string;
  compatible: boolean;
  clean: boolean;
  patched: boolean;
  backup_path: string | null;
  backup_available: boolean;
  current_sha256: string;
  backup_sha256: string | null;
  restore_receipt: DevinExtensionReceipt | null;
  message: string;
}

export interface DevinExtensionReceipt {
  path: string;
  backup_path: string;
  version: string;
  original_sha256: string;
  patched_sha256: string;
}

export interface DevinHostApplyResult {
  settings: DevinHostReceipt;
  extension: DevinExtensionReceipt;
}

/** 选择器里的一个模型：显示用名字，映射用 uid（两者不是同一个字符串）。 */
export interface DevinModelChoice {
  name: string;
  uid: string;
}

/** Devin 客户端自己会请求的模型标识；`byok` 是给第三方模型用的那一类。 */
export interface DevinModelUids {
  path: string;
  choices: DevinModelChoice[];
}

/** 一次后台清理的进度快照（服务端 `ClearProgress`）。 */
export interface ClearProgress {
  /** 已删掉的行数。 */
  deleted_rows: number;
  /** 已删掉的缓存文件数：只有 `web_cache` 作用域会动它，其它作用域一直是 0。 */
  deleted_files: number;
}

export interface StatisticsStorage {
  /** 数据库文件的当前分配大小：清理不会让它变小。 */
  database_bytes: number;
  /** 文件里仍装着有效数据与索引的页。 */
  database_used_bytes: number;
  /** 删除后留在 SQLite freelist 中、等待复用或压缩归还的页。 */
  database_free_bytes: number;
  /** SQLite 的 `-wal` 独立文件；正常由 checkpoint 自动截断。 */
  wal_bytes: number;
  /** `llm_calls` 摘要与轨迹索引的估算大小；统计摘要不会被自动清理。 */
  call_record_bytes: number;
  /** 请求/响应正文与追踪附件的估算大小；清理详细记录只删这一部分。 */
  call_detail_bytes: number;
  /** 当前可观测数据的估算总量。 */
  observability_bytes: number;
  /** 请求/响应明细的自动回收窗口（天）：只读，来自服务端的回收常量。 */
  call_detail_retention_days: number;
  call_count: number;
  trace_count: number;
  /** 对话消息正文与内容块正文的估算大小；清理统计不碰它们。 */
  conversation_bytes: number;
  message_count: number;
  /** 内容块数量。 */
  blob_count: number;
  /**
   * 落盘的大工具结果与压缩历史（`<数据目录>/tool-results`、`compaction-history`）的合计大小。
   *
   * 与库内统计分开：这两块不归"清理统计"管，服务端按引用与保留期清理。
   */
  artifact_bytes: number;
  /** 上面那两个落盘目录的保留天数（服务端的清理常量，只读）。 */
  artifact_retention_days: number;
  /** 服务端对话副本的闲置回收窗口（天）：只读，来自服务端的回收常量。 */
  conversation_retention_days: number;
  /**
   * 抓取结果缓存（`<数据目录>/cache/web`）的当前占用。
   *
   * 它不在数据库里，服务端刻意与库内统计分开报：界面也必须分行显示，把两个数字合并会让
   * "清理之后数据库文件没变小"更难解释。只有 `web_cache` 作用域会清它。
   */
  web_cache_bytes: number;
  web_cache_files: number;
  /** 滚动日志目录的占用与文件数；不是数据库的一部分。 */
  log_bytes: number;
  log_files: number;
  /** 插件目录（运行时、已安装插件、账号数据）的递归占用；不是数据库的一部分。 */
  plugin_bytes: number;
  plugin_files: number;
  /** 是否已启用增量 `auto_vacuum`；既有库第一次启用需要一次整库压缩。 */
  incremental_vacuum_enabled: boolean;
  /** 有后台清理在跑时是它此刻的进度；清理是后台分批跑的，界面据此显示"正在清理"并轮询。 */
  clearing?: ClearProgress | null;
  /** 压缩已经排队，正在等待活跃 Agent 请求结束。 */
  compaction_requested: boolean;
  /** 整库压缩正在执行。 */
  compacting: boolean;
  /** 上一次压缩失败；界面应提示检查磁盘空间/日志。 */
  compaction_failed: boolean;
}

/**
 * 清理作用域。
 *
 * - `details`：只删请求/响应正文与追踪工件，保留调用摘要与概览统计；
 * - `calls`：清空全部调用记录、运行追踪与关联明细，不动对话消息、模型与配置；
 * - `web_cache`：只删抓取缓存文件，不碰数据库。
 */
export type StatisticsStorageScope = "details" | "calls" | "web_cache";


export type ProxyMode = "default" | "custom" | "direct";

export interface ProxySettings {
  mode: ProxyMode;
  address: string;
  auth_enabled: boolean;
  username: string;
  has_password: boolean;
}

export interface ProxySettingsInput {
  mode: ProxyMode;
  address: string;
  auth_enabled: boolean;
  username: string;
  password?: string;
}

/** 出网的运行时状态：设置存的是"该怎么走"，这里回答"此刻实际怎么走"。 */
export interface OutboundStatus {
  /** 系统代理刚被判定连不上，出网临时绕开它直连；兜底窗口到期后自动放回。 */
  system_proxy_bypassed: boolean;
}

export type TabMode = "direct" | "custom";

export interface TabSettings {
  mode: TabMode;
  address: string;
}

/** 待核对的升级记录（`{from,to}`），见 features/settings/pendingUpdate.ts。 */
export interface PendingUpdateRecord {
  from: string;
  to: string;
}

/**
 * 界面偏好在服务端的形状（17/P2-1 / 01/P2-3）。
 *
 * 这些字段以前只存在 webview 的 localStorage 里，而 localStorage 按 origin 隔离、origin 里
 * 带着管理端口——端口一变（产品明说的行为）偏好就全读不到了。现在服务端是唯一权威。
 *
 * 语义：字段**缺席** = 这个字段服务端还没有值（旧版本服务端，或从没设置过）；`null` = 显式
 * 清空回默认。PUT 时缺席 = 不改，`null` = 清空，有值 = 设置；`disclosure` 是**按卡片键合并**，
 * 不是整份替换（否则两个卡片先后折叠会互相撤销）。
 */
export interface DesktopUiPreferences {
  /** "midnight" | "default-dark" | "default-light" */
  theme?: string | null;
  /** "system" | "zh-CN" | "en-US" | "ru-RU" */
  locale?: string | null;
  tutorial_read?: boolean | null;
  pending_update?: PendingUpdateRecord | null;
  devin_host_path?: string | null;
  /** Devin installation directory, or its `extension.js`; null means auto-detect. */
  devin_install_root?: string | null;
  /** 折叠状态：卡片键 → 是否展开。 */
  disclosure?: Record<string, boolean> | null;
  /** 顶栏「接入」与切换栏里显示的接入客户端 ID 列表；null / 缺席时使用默认集合。 */
  visible_harness_clients?: string[] | null;
}

export interface DesktopSettings extends DesktopUiPreferences {
  silent_start: boolean;
  show_dock_icon: boolean;
  /** 开发者模式：显示内部标识与协议字段，并让日志记录更详细。默认关。 */
  developer_mode: boolean;
}

/**
 * 桌面设置的一次修订：只提交改动的字段。
 *
 * 服务端在写锁内读回已保存的设置、合并这次修订再写回。前端不得先 GET 整份设置
 * 再整份 PUT：两个开关各自读到的旧快照会把对方刚保存的字段撤销掉。
 */
export type DesktopSettingsPatch = Partial<DesktopSettings>;

export interface CommitSettings {
  model_id: string;
  prompt: string;
}

/** Context-compaction policy; `null` numeric fields mean "use the shipped default". */
export interface CompactionSettings {
  auto: boolean;
  summary_model_hash: string;
  summary_output_tokens: number | null;
  reserve_percent: number | null;
  retention_percent: number | null;
  max_retained_tokens: number | null;
}

/** 非视觉模型的图片描述兜底。 */
export type VisionSettings =
  | { mode: "disabled" }
  | { mode: "model"; model_hash: string };

/** 本机 OpenAI / Anthropic 兼容 API。 */
export interface ExternalApiSettings {
  enabled: boolean;
  api_key: string;
}

/** 本机内置 WebSearch 工具的搜索策略。只影响内置引擎，不影响 MCP 搜索或模型服务商自带联网。 */
export type SearchStrategy = "multiple" | "single";

export type CustomSearchMethod = "GET" | "POST";

/** 用户自定义的 REST 搜索源配置（非凭据字段；Key 单独通过 keys 保存，明文永不回传）。 */
export interface CustomSearchProvider {
  id: string;
  name: string;
  method: CustomSearchMethod;
  url: string;
  auth_header: string;
  auth_prefix: string;
  body_template: string;
  items_path: string;
  title_path: string;
  link_path: string;
  snippet_path: string;
}

/** 设置面板里的一行搜索源。凭据只以 `key_configured` 布尔值表示，明文永不回传。 */
export interface WebSearchProvider {
  id: string;
  name: string;
  kind: "html" | "json" | "api" | string;
  requires_key: boolean;
  keyless_allowed: boolean;
  accepts_key: boolean;
  key_configured: boolean;
  enabled: boolean;
  docs_url: string;
  default_enabled: boolean;
  custom?: boolean;
}

export interface WebSearchSettingsView {
  strategy: SearchStrategy;
  enabled: string[];
  single_provider: string | null;
  providers: WebSearchProvider[];
  custom_providers: CustomSearchProvider[];
}

/** PUT /settings/web-search：keys 里空串表示沿用已保存的凭据；clear_keys 显式删除。 */
export interface WebSearchSettingsInput {
  strategy: SearchStrategy;
  enabled: string[];
  single_provider: string | null;
  keys?: Record<string, string>;
  clear_keys?: string[];
  custom_providers?: CustomSearchProvider[];
}

/** "测试"按钮的结果：一次真实最小搜索。带 Key 的提供方测试会按其计费规则收费。 */
export interface WebSearchTestResult {
  ok: boolean;
  hits: number;
  duration_ms: number;
  first_title: string | null;
  error: string | null;
}

export interface CommitSettingsView extends CommitSettings {
  default_prompt: string;
}

/** 一组 Token 单价（每百万 token）。 */
export interface TokenPrice {
  /** 输入价格（缓存未命中）。 */
  input_per_million: number;
  output_per_million: number;
  /** 输入价格（缓存命中）。 */
  cache_read_per_million: number;
}

/** 单一币种下的整套价格。 */
export interface CurrencyPricing {
  /** 「固定单价」模式使用的价格。 */
  fixed: TokenPrice;
  /** 高峰时段价格。 */
  peak: TokenPrice;
  /** 低谷时段价格。 */
  off_peak: TokenPrice;
}

/** 首页「价值估算」的计价模式。 */
export type PricingMode = "fixed" | "peak_off_peak";

/**
 * 首页「价值估算」的价格设置。
 *
 * 界面语言决定使用哪一套价格：中文用人民币，其它语言用美元。
 * 两种币种各自维护完整的价格表，切换语言不会互相影响。
 */
export interface ModelTokenPricing {
  mode: PricingMode;
  /** null means no estimate is available in this currency. */
  cny: CurrencyPricing | null;
  usd: CurrencyPricing | null;
}

/** 单价按模型的稳定标识保存，缺失条目表示未定价。 */
export interface TokenPricingSettings {
  models: Record<string, ModelTokenPricing>;
}

export type PluginRuntimeState = "uninitialized" | "initializing" | "ready" | "failed" | "unsupported";
export type PluginRuntimePhase = "checking" | "downloading" | "verifying" | "installing" | "validating";

export interface PluginRuntimeStatus {
  state: PluginRuntimeState;
  version: string;
  target: string | null;
  phase: PluginRuntimePhase | null;
  downloaded_bytes: number;
  total_bytes: number | null;
  error: string | null;
}

/** 插件提供的显示文本:纯字符串或 locale → 文本映射。 */
export type PluginLocalizedText = string | Record<string, string>;

export function pluginText(value: PluginLocalizedText | null | undefined, locale: string): string {
  if (!value) return "";
  if (typeof value === "string") return value;
  if (value[locale]) return value[locale];
  const language = locale.split("-")[0].toLowerCase();
  for (const [key, text] of Object.entries(value)) {
    const normalized = key.toLowerCase();
    if (normalized === language || normalized.startsWith(`${language}-`)) return text;
  }
  return value["en-US"] ?? value["en"] ?? Object.values(value)[0] ?? "";
}

export interface PluginResourceState {
  status: "ready" | "cooling" | "invalid";
  retryAtMs?: number | null;
  message?: string | null;
}

export interface PluginResourceMetric {
  id: string;
  label: PluginLocalizedText;
  unit: "percent" | "count";
  value: number;
  resetAtMs?: number | null;
}

export interface PluginResourceView {
  id: string;
  state: PluginResourceState;
  displayName: string;
  description: PluginLocalizedText | null;
  metrics: PluginResourceMetric[];
  createdAtMs: number;
}

export interface PluginAddMethod {
  type: "oauth2.0" | "oauth2.authorization-code";
  id: string;
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  callback?: { port: number | null; path: string | null };
}

export interface PluginImportDescriptor {
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  accept: string[];
  multiple: boolean;
}

export interface PluginResourceAction {
  id: string;
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  target: "resource" | "card";
  destructive: boolean;
}

export interface PluginResourceActionField {
  id: string;
  label: PluginLocalizedText;
  value: string;
}

export interface PluginResourceActionCard {
  id: string;
  title: PluginLocalizedText;
  status: PluginLocalizedText | null;
  grantedAtMs: number | null;
  expiresAtMs: number | null;
  fields: PluginResourceActionField[];
}

export interface PluginResourceActionResult {
  title: PluginLocalizedText;
  description: PluginLocalizedText | null;
  cards: PluginResourceActionCard[];
}

export interface PluginResourceDescriptor {
  type: string;
  displayName: PluginLocalizedText;
  add: PluginAddMethod[];
  import: PluginImportDescriptor | null;
  canRefresh: boolean;
  canRemove: boolean;
  actions: PluginResourceAction[];
  resources: PluginResourceView[];
}

export interface PluginModelDescriptor {
  id: string;
  pluginId: string;
  pluginName: string;
  providerId: string;
  modelId: string;
  displayName: string;
  description: string | null;
  icon: string;
  providerType: string;
  maxOutputTokens: number | null;
  images: boolean;
  enabled: boolean;
}

export interface PluginProviderDescriptor {
  id: string;
  pluginId: string;
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  providerType: string;
  resourceType: string | null;
  hasModels: boolean;
  configured: boolean;
  models: PluginModelDescriptor[];
}

export interface PluginIntegrationAction {
  id: string;
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  destructive: boolean;
}

export interface PluginIntegrationDescriptor {
  id: string;
  displayName: PluginLocalizedText;
  description: PluginLocalizedText | null;
  actions: PluginIntegrationAction[];
}

export interface PluginDescriptor {
  id: string;
  name: string;
  version: string;
  author: string | null;
  icon: string;
  providers: PluginProviderDescriptor[];
  resources: PluginResourceDescriptor[];
  integrations?: PluginIntegrationDescriptor[];
}

export interface PluginOAuthBegin {
  sessionId: string;
  userCode: string | null;
  verificationUrl: string;
  verificationUrlComplete: string | null;
  expiresAtMs: number;
  pollIntervalMs: number;
}

export type PluginOAuthPoll =
  | { status: "pending"; pollIntervalMs: number }
  | { status: "completed"; added: number; updated: number; modelSyncError: string | null }
  | { status: "denied"; message: string | null }
  | { status: "failed"; message: string };

export interface PluginImportFile {
  name: string;
  content: string;
}

export interface PluginImportResult {
  added: number;
  updated: number;
  warnings: string[];
  modelSyncError: string | null;
}

export function configuredPluginModels(plugins: PluginDescriptor[]): PluginModelDescriptor[] {
  return plugins.flatMap((plugin) =>
    plugin.providers.flatMap((provider) => provider.configured ? provider.models.filter((model) => model.enabled) : []));
}

export interface OverviewMetrics {
  llm_calls: number;
  successful_calls: number;
  failed_calls: number;
  token_usage: number;
  prompt_tokens: number;
  input_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  output_tokens: number;
}

export type TokenUsageGranularity = "minute" | "hour" | "day";

export interface ModelTokenUsage {
  model_hash: string | null;
  model_id: string;
  display_name: string;
  llm_calls: number;
  input_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  output_tokens: number;
}

export interface OverviewTokenUsageBucket {
  bucket_start_ms: number;
  input_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  output_tokens: number;
  models: ModelTokenUsage[];
}

export interface Overview {
  metrics: OverviewMetrics;
  token_usage_granularity: TokenUsageGranularity;
  token_usage_series: OverviewTokenUsageBucket[];
}

export interface LlmCall {
  client_source: "cursor" | "devin" | "codex" | "claude" | "antigravity" | "external_api" | "internal";
  call_kind: "provider_llm" | "cursor_official";
  route: "local_byok" | "cursor_official";
  call_id: string;
  run_id: string;
  conversation_id: string;
  provider_call_index: number;
  model_hash: string | null;
  provider_type: string;
  provider_url: string;
  request_type: string;
  request_url: string;
  model_id: string;
  display_name: string;
  reasoning_effort: string | null;
  fast: boolean | null;
  status: string;
  finish_reason: string | null;
  created_at_ms: number;
  ttfb_ms: number | null;
  ttft_ms: number | null;
  ttfr_ms: number | null;
  duration_ms: number | null;
  input_tokens: number | null;
  context_input_tokens?: number | null;
  output_tokens: number | null;
  total_tokens: number | null;
  cache_read_tokens: number | null;
  cache_write_tokens: number | null;
  reasoning_tokens: number | null;
  usage?: { context_input_tokens?: number | null } | null;
  message_count: number;
  tool_count: number;
  request_bytes?: number | null;
  http_status: number | null;
  error_kind: string | null;
  error_message: string | null;
  detailed: boolean;
  /** `chat` 或 `compaction-summary`：摘要调用在列表里要能区分出来。 */
  purpose: string;
  thinking_chars?: number;
  effort_fallback_retries?: number;
  thinking_degraded?: string | null;
  max_tokens_fallback?: boolean;
}

export interface CapabilityCheck {
  id: string;
  status: "pass" | "warn" | "fail" | "skipped" | string;
  summary: string;
  code?: string | null;
  meta?: Record<string, unknown> | null;
  detail: string | null;
  duration_ms: number;
}

export interface ModelCapabilityProbeResult {
  model_hash: string;
  model_id: string;
  provider_type: string;
  duration_ms: number;
  effective_max_output_tokens: number | null;
  max_output_fallback: boolean;
  checks: CapabilityCheck[];
}

/** 一次已提交的上下文压缩：压掉多少条、摘要多长、归档在哪。 */
export interface CompactionRecord {
  conversation_id: string;
  run_id: string;
  checkpoint_id: number;
  trigger: string;
  retention: string;
  estimated_tokens: number | null;
  calibration: number | null;
  compactable_messages: number;
  replacement_messages: number;
  summary_chars: number;
  archive_path: string | null;
  created_at_ms: number;
}

export interface CallDetail {
  call: LlmCall;
  request: { headers: unknown; body: unknown; byte_count: number } | null;
  response_chunks: Array<{ seq: number; received_offset_ms: number; data: string; byte_count: number }>;
  cursor_trace: {
    trace: {
      request_id: string;
      conversation_id: string | null;
      route: "local_byok" | "cursor_official";
      model_id: string | null;
      status: string;
      request_bytes: number;
      response_bytes: number;
      response_event_count: number;
      http_status: number | null;
      received_at_ms: number;
      first_response_at_ms: number | null;
      finished_at_ms: number | null;
      error_message: string | null;
    };
    artifacts: Array<{
      seq: number;
      artifact_type: string;
      source: string;
      metadata: unknown;
      created_at_ms: number;
      byte_count: number;
      encoding: "utf8" | "base64";
      data: string;
    }>;
  } | null;
  /** 这个 run 触发过上下文压缩时的记录。 */
  compaction: CompactionRecord | null;
}

/**
 * 调用记录一页的筛选条件。
 *
 * 筛选、分页与聚合都在服务端做：本地只拉最新一批再筛，会让「成功率」只是那一批的结论，
 * 搜索也永远搜不到更早的调用。
 */
export interface CallPageQuery {
  limit?: number;
  offset?: number;
  client?: string;
  status?: "completed" | "failed" | "other";
  route?: "byok" | "official";
  model?: string;
  from_ms?: number;
  to_ms?: number;
  q?: string;
  degraded_only?: boolean;
}

/** 全匹配集的统计：翻到第几页，这几个数字都是同一份口径。 */
export interface CallPageSummary {
  calls: number;
  completed: number;
  average_duration_ms: number | null;
  average_ttfb_ms: number | null;
  total_tokens: number;
}

/** 模型下拉项；它不受当前模型筛选影响，否则选中一个就会把其他模型从下拉里挤掉。 */
export interface CallModelOption {
  value: string;
  label: string;
}

/** 一页调用记录：当页行、全匹配集统计与模型下拉项。 */
export interface CallPage {
  items: LlmCall[];
  total: number;
  limit: number;
  offset: number;
  summary: CallPageSummary;
  models: CallModelOption[];
}

const packagedDesktop = "__TAURI_INTERNALS__" in window
  || window.location.protocol === "tauri:"
  || window.location.hostname === "tauri.localhost";
const API_ROOT = "/__byok-api__/api";

/**
 * 本地管理服务不可达（进程还没起来、重启中、被防火墙挡住）。
 *
 * 单独一个类型是为了让界面能区分「服务没连上」和「服务答了一个错误」：前者要持续
 * 重试并明确告诉用户，后者只是一条失败信息。以前两者都只是弹一条提示，于是服务挂了
 * 的界面看起来像「还没有数据」。
 */
export class ServiceUnreachableError extends Error {
  constructor(options?: ErrorOptions) {
    super(t("无法连接本地管理服务"), options);
    this.name = "ServiceUnreachableError";
  }
}

/**
 * 管理请求超时：本地服务在给定时间内没有回应。
 *
 * 和 ServiceUnreachableError 分开：超时通常说明服务还活着、只是这次太慢，
 * 界面不该把它当成「服务没连上」持续重试，只当作一次普通的模块失败。
 */
export class RequestTimeoutError extends Error {
  constructor(options?: ErrorOptions) {
    super(t("管理请求超时"), options);
    this.name = "RequestTimeoutError";
  }
}

/**
 * 服务端列表里的坏行（null、缺标识字段）在这里丢掉，并留一条控制台记录。
 *
 * 这些数组会直接进界面外壳（命令面板、顶栏计数），以前一条坏数据会一路抛到渲染，
 * 把整棵组件树卸掉——窗口只剩空白，也没有恢复入口（实测：`[null]` 的模型列表就能
 * 让整个窗口白屏）。宁可少显示一行，也不要整屏崩掉。
 *
 * 只校验标识字段（以及调用方点名要求的数组字段）：其余字段由界面按"读不到就当空"的方式
 * 处理（见调用页的搜索、模型库的筛选）。控制台信息只给开发者看，不参与翻译。
 */
function normalizeLlmCall(call: LlmCall): LlmCall {
  let next = call;
  if (typeof next.context_input_tokens !== "number") {
    const usageContext = next.usage && typeof next.usage.context_input_tokens === "number"
      ? next.usage.context_input_tokens
      : null;
    if (usageContext !== null) {
      next = { ...next, context_input_tokens: usageContext };
    }
  }
  const thinkingChars = typeof next.thinking_chars === "number" && Number.isFinite(next.thinking_chars) ? next.thinking_chars : 0;
  const effortFallbackRetries = typeof next.effort_fallback_retries === "number" && Number.isFinite(next.effort_fallback_retries) ? next.effort_fallback_retries : 0;
  const thinkingDegraded = typeof next.thinking_degraded === "string" ? next.thinking_degraded : null;
  const maxTokensFallback = Boolean(next.max_tokens_fallback);
  if (
    next.thinking_chars !== thinkingChars
    || next.effort_fallback_retries !== effortFallbackRetries
    || next.thinking_degraded !== thinkingDegraded
    || next.max_tokens_fallback !== maxTokensFallback
  ) {
    next = {
      ...next,
      thinking_chars: thinkingChars,
      effort_fallback_retries: effortFallbackRetries,
      thinking_degraded: thinkingDegraded,
      max_tokens_fallback: maxTokensFallback,
    };
  }
  return next;
}

function usableRows<T>(payload: unknown, identityField: string, label: string, requiredArrays: readonly string[] = []): T[] {
  if (!Array.isArray(payload)) {
    console.warn(`[api] ${label}：返回的不是数组，已按空列表处理`);
    return [];
  }
  const rows = payload.filter((row): row is Record<string, unknown> => {
    if (typeof row !== "object" || row === null) return false;
    if (typeof (row as Record<string, unknown>)[identityField] !== "string") return false;
    return requiredArrays.every((field) => Array.isArray((row as Record<string, unknown>)[field]));
  });
  const dropped = payload.length - rows.length;
  if (dropped > 0) console.warn(`[api] ${label}：丢弃了 ${dropped} 条结构不完整的数据`);
  return rows as T[];
}

/** 单个对象的接口：结构不对时给一句用户能读懂的失败，而不是把渲染带崩。 */
function requireRow<T>(payload: unknown, identityField: string, label: string): T {
  if (typeof payload !== "object" || payload === null || typeof (payload as Record<string, unknown>)[identityField] !== "string") {
    console.warn(`[api] ${label}：返回的数据不完整`);
    // 写入类接口：失败的说法沿用产品里已有的那一句（保存失败），具体原因在控制台。
    throw new Error(t("保存失败"));
  }
  return payload as T;
}

/** 读取类接口拿到坏结构时的说法：读是读到了，但内容不能用。 */
function unusableRead(label: string): Error {
  console.warn(`[api] ${label}：返回的数据不完整`);
  return new Error(t("读取失败"));
}

/**
 * 状态类接口（Devin / Codex）：`listening` 这类字段缺失时，界面会把"没在监听"当成事实显示，
 * 比报错更糟——用户会照着这个假状态去改配置。缺字段时按一次读取失败处理。
 */
function requireStatus<T>(payload: T, label: string): T {
  const status = payload as unknown as Record<string, unknown> | null;
  if (
    typeof status !== "object" ||
    status === null ||
    typeof status.listening !== "boolean" ||
    typeof status.calls !== "number"
  ) {
    throw unusableRead(label);
  }
  return payload as T;
}

/**
 * Devin readiness is stricter than "some Devin process is listening": the bound
 * ports must be the saved ports. Treat a missing field as a failed read rather
 * than silently painting the page green.
 */
function requireDevinStatus(payload: unknown): DevinStatus {
  const status = requireStatus(payload as DevinStatus, "Devin 状态");
  const ports = status.bound_ports;
  const validPorts = ports === null || (
    typeof ports === "object"
    && typeof ports.api === "number"
    && typeof ports.inference === "number"
    && typeof ports.local_api === "number"
  );
  if (
    typeof status.ready !== "boolean"
    || !validPorts
    || (status.last_call_success !== null && typeof status.last_call_success !== "boolean")
    || (status.last_call_at_ms !== null && typeof status.last_call_at_ms !== "number")
  ) {
    throw unusableRead("Devin 状态");
  }
  return status;
}

const CODEX_CONFLICT_KINDS: readonly CodexConflictKind[] = [
  "none",
  "managed",
  "local_drift",
  "foreign_provider",
  "policy_unavailable",
  "incomplete_update",
  "unreadable",
];

function codexManagedConflicts(value: unknown): CodexManagedConflict[] {
  if (!Array.isArray(value)) throw unusableRead("Codex 状态");
  return value.map((entry) => {
    if (typeof entry !== "object" || entry === null) throw unusableRead("Codex 状态");
    const candidate = entry as Record<string, unknown>;
    if (
      typeof candidate.field !== "string"
      || typeof candidate.required !== "string"
      || typeof candidate.published !== "string"
    ) {
      throw unusableRead("Codex 状态");
    }
    return { field: candidate.field, required: candidate.required, published: candidate.published };
  });
}

/**
 * Codex 界面缓存状态只来自本机目录/进程探测；字段不完整时按读取失败处理，页面不能
 * 把未知状态误当成“已有缓存”。
 */
function usableCodexUiCache(payload: unknown): CodexUiCacheStatus {
  const status = payload as Record<string, unknown> | null;
  const states: readonly CodexUiCacheState[] = ["ready", "restorable", "blocked", "missing", "unsupported"];
  if (
    typeof status !== "object"
    || status === null
    || typeof status.state !== "string"
    || !states.includes(status.state as CodexUiCacheState)
    || typeof status.cache_present !== "boolean"
    || typeof status.backup_present !== "boolean"
    || typeof status.codex_running !== "boolean"
  ) {
    throw unusableRead("Codex 界面缓存");
  }
  return status as unknown as CodexUiCacheStatus;
}

/**
 * Codex 状态里的可用部分。
 *
 * 当前服务端总会返回诊断字段；缺失/非法按一次读取失败处理，不把缺失字段默认成
 * `foreign_provider`/`none`，也不从旧字段推断 `restorable`。`conflicts` 中的坏条目
 * 仍按既有约定丢弃并留一条控制台记录。
 */
function usableCodexStatus(payload: unknown): CodexStatus {
  const status = requireStatus(payload as CodexStatus, "Codex 状态");
  if (
    typeof status.enabled !== "boolean"
    || typeof status.port !== "number"
    || typeof status.configured !== "boolean"
    || typeof status.config_conflict !== "boolean"
    || typeof status.restorable !== "boolean"
    || !Array.isArray(status.conflicts)
    || typeof status.chatgpt_signed_in !== "boolean"
    || typeof status.home !== "string"
    || (status.last_error !== null && typeof status.last_error !== "string")
    || !CODEX_CONFLICT_KINDS.includes(status.conflict_kind)
    || typeof status.route_owned !== "boolean"
    || !Array.isArray(status.managed_conflicts)
    || (status.managed_error !== null && typeof status.managed_error !== "string")
    || status.managed_scope !== "local_system_only"
  ) {
    throw unusableRead("Codex 状态");
  }
  const raw = status.conflicts as unknown[];
  const conflicts = raw.filter(
    (conflict): conflict is CodexConfigConflict => {
      if (typeof conflict !== "object" || conflict === null) return false;
      const candidate = conflict as Record<string, unknown>;
      return typeof candidate.key === "string"
        && typeof candidate.applied === "string"
        && typeof candidate.current === "string";
    },
  );
  if (conflicts.length !== raw.length) {
    console.warn(`[api] Codex 状态：丢弃了 ${raw.length - conflicts.length} 条结构不完整的冲突记录`);
  }
  const managed_conflicts = codexManagedConflicts(status.managed_conflicts);
  const restore_preserved = Array.isArray(status.restore_preserved)
    ? status.restore_preserved.filter((field): field is string => typeof field === "string")
    : [];
  return {
    ...status,
    mode: status.mode === "hybrid" ? "hybrid" : "local",
    conflicts,
    managed_conflicts,
    restore_preserved,
  };
}

/**
 * 设置类接口：对象本身（以及调用方点名的数组字段）结构不对时给一句可读失败。
 *
 * `/devin/settings` 缺 `bindings` 时，Devin 页会在渲染里抛错——页面级边界会兜住，但用户
 * 只会看到"这个页面出错了"，看不出是数据坏了；这里提前拦住，读失败就说读失败，写入的
 * 回包坏了就说保存失败（沿用既有写法）。
 */
function usableSettings<T>(payload: unknown, requiredArrays: readonly string[], label: string, write: boolean): T {
  const settings = payload as Record<string, unknown> | null;
  const broken =
    typeof settings !== "object" ||
    settings === null ||
    requiredArrays.some((field) => !Array.isArray(settings[field]));
  if (broken) {
    console.warn(`[api] ${label}：返回的数据不完整`);
    throw new Error(write ? t("保存失败") : t("读取失败"));
  }
  return payload as T;
}

/** Codex 设置的可用部分：`model_hashes` 里非字符串的条目丢掉（渲染只看字符串）。 */
function usableCodexSettings(payload: unknown, write: boolean): CodexSettings {
  const settings = usableSettings<CodexSettings>(payload, ["model_hashes"], "Codex 设置", write);
  const hashes = settings.model_hashes.filter((hash): hash is string => typeof hash === "string");
  if (hashes.length !== settings.model_hashes.length) {
    console.warn(`[api] Codex 设置：丢弃了 ${settings.model_hashes.length - hashes.length} 个非字符串模型标识`);
  }
  return { ...settings, model_hashes: hashes, mode: settings.mode === "hybrid" ? "hybrid" : "local" };
}

/** 模型哈希字段：空串与 null 都按"没选"处理，避免界面显示一个空选项。 */
function optionalHash(value: unknown): string | null {
  return typeof value === "string" && value.trim() !== "" ? value : null;
}

/** Claude 设置：`enabled`/`port` 缺失时不能把"关闭"当成事实，按读取/保存失败处理。 */
function usableClaudeSettings(payload: unknown, write: boolean): ClaudeSettings {
  const settings = usableSettings<ClaudeSettings>(payload, [], "Claude 设置", write);
  if (typeof settings.enabled !== "boolean" || typeof settings.port !== "number") {
    console.warn("[api] Claude 设置：缺少 enabled 或 port");
    throw new Error(write ? t("保存失败") : t("读取失败"));
  }
  return {
    enabled: settings.enabled,
    port: settings.port,
    default_model_hash: optionalHash(settings.default_model_hash),
    sonnet_model_hash: optionalHash(settings.sonnet_model_hash),
    opus_model_hash: optionalHash(settings.opus_model_hash),
    haiku_model_hash: optionalHash(settings.haiku_model_hash),
  };
}

/** Claude 状态：`models` 不是数字时按 0 处理（它只用于显示数量，不该让整页读失败）。 */
function usableClaudeStatus(payload: unknown): ClaudeStatus {
  const status = requireStatus(payload as ClaudeStatus, "Claude 状态");
  if (typeof status.models !== "number") console.warn("[api] Claude 状态：models 不是数字，已按 0 处理");
  return {
    ...status,
    base_url: typeof status.base_url === "string" ? status.base_url : "",
    token: typeof status.token === "string" ? status.token : "",
    models: typeof status.models === "number" ? status.models : 0,
    default_model_hash: optionalHash(status.default_model_hash),
    last_error: typeof status.last_error === "string" ? status.last_error : null,
  };
}

function usableAntigravityExecutorSettings(payload: unknown, write: boolean): AntigravityExecutorSettings {
  const settings = payload as Record<string, unknown> | null;
  if (
    typeof settings !== "object"
    || settings === null
    || typeof settings.enabled !== "boolean"
    || typeof settings.port !== "number"
    || typeof settings.model_id !== "string"
  ) {
    console.warn("[api] Orchestrator++ 设置：返回的数据不完整");
    throw new Error(write ? t("保存失败") : t("读取失败"));
  }
  return {
    enabled: settings.enabled,
    port: settings.port,
    model_id: settings.model_id,
  };
}

function usableAntigravityExecutorStatus(payload: unknown): AntigravityExecutorStatus {
  const status = payload as Record<string, unknown> | null;
  if (
    typeof status !== "object"
    || status === null
    || typeof status.enabled !== "boolean"
    || typeof status.listening !== "boolean"
    || typeof status.port !== "number"
    || typeof status.model_id !== "string"
    || typeof status.hub_installed !== "boolean"
    || typeof status.hub_running !== "boolean"
    || typeof status.has_residual_config !== "boolean"
    || typeof status.catalog_fetches !== "number"
    || typeof status.experiments_fetches !== "number"
    || typeof status.executor_requests !== "number"
    || (status.endpoint !== null && typeof status.endpoint !== "string")
    || (status.model_display_name !== null && typeof status.model_display_name !== "string")
    || (status.catalog_model_key !== null && typeof status.catalog_model_key !== "string")
    || (status.hub_path !== null && typeof status.hub_path !== "string")
    || (status.last_error !== null && typeof status.last_error !== "string")
  ) {
    throw unusableRead("Orchestrator++ 状态");
  }
  return {
    enabled: status.enabled,
    listening: status.listening,
    port: status.port,
    endpoint: typeof status.endpoint === "string" ? status.endpoint : null,
    model_id: status.model_id,
    model_display_name: typeof status.model_display_name === "string" ? status.model_display_name : null,
    catalog_model_key: typeof status.catalog_model_key === "string" ? status.catalog_model_key : null,
    hub_installed: status.hub_installed,
    hub_path: typeof status.hub_path === "string" ? status.hub_path : null,
    hub_running: status.hub_running,
    has_residual_config: status.has_residual_config,
    catalog_fetches: status.catalog_fetches,
    experiments_fetches: status.experiments_fetches,
    executor_requests: status.executor_requests,
    last_error: typeof status.last_error === "string" ? status.last_error : null,
  };
}

const claudeTakeoverStates: readonly ClaudeTakeoverState[] = ["missing", "ready", "applied", "stale", "conflict", "managed"];
const claudeConfigSources: readonly ClaudeConfigSource[] = ["none", "local", "user_policy", "machine_policy"];

function takeoverState<T extends string>(value: unknown, allowed: readonly T[], fallback: T, label: string): T {
  if (typeof value === "string" && (allowed as readonly string[]).includes(value)) return value as T;
  console.warn(`[api] Claude 接管状态：${label} 的 state 无法识别（${String(value)}），按 ${fallback} 处理`);
  return fallback;
}

function stringField(value: unknown): string {
  return typeof value === "string" ? value : "";
}

/**
 * 冲突条目。缺 `code` 或 `message` 的条目既不能呈现也不能分支，直接丢掉；`key`
 * 缺失按"不针对单一键"处理。布尔值只认真正的 `true`，避免把字符串 "false" 当成阻断。
 */
function takeoverConflicts(value: unknown, label: string): ClaudeTakeoverConflict[] {
  if (!Array.isArray(value)) {
    if (value !== undefined) console.warn(`[api] Claude 接管状态：${label} 不是数组，已按空列表处理`);
    return [];
  }
  const conflicts: ClaudeTakeoverConflict[] = [];
  let dropped = 0;
  for (const item of value) {
    if (typeof item !== "object" || item === null) {
      dropped += 1;
      continue;
    }
    const record = item as Record<string, unknown>;
    if (typeof record.code !== "string" || typeof record.message !== "string") {
      dropped += 1;
      continue;
    }
    conflicts.push({
      code: record.code,
      key: typeof record.key === "string" && record.key !== "" ? record.key : null,
      message: record.message,
      blocking: record.blocking === true,
    });
  }
  if (dropped > 0) console.warn(`[api] Claude 接管状态：${label} 丢弃了 ${dropped} 条结构不完整的条目`);
  return conflicts;
}

function desktopTakeover(raw: Record<string, unknown>): ClaudeDesktopTakeover {
  const configSource = typeof raw.config_source === "string"
    && (claudeConfigSources as readonly string[]).includes(raw.config_source)
    ? raw.config_source as ClaudeConfigSource
    : "none";
  return {
    state: takeoverState(raw.state, claudeTakeoverStates, "missing", "desktop"),
    config_source: configSource,
    profile_path: stringField(raw.profile_path),
    backup_path: stringField(raw.backup_path),
    restorable: raw.restorable === true,
    running: raw.running === true,
    conflicts: takeoverConflicts(raw.conflicts, "desktop.conflicts"),
    guided: raw.guided === true,
  };
}

/** 接管状态：desktop 缺失时整份读取失败，界面不能把"没读到"画成"未接管"。 */
function usableClaudeTakeover(payload: unknown): ClaudeTakeover {
  const raw = payload as { desktop?: unknown } | null;
  if (typeof raw !== "object" || raw === null
    || typeof raw.desktop !== "object" || raw.desktop === null) {
    throw unusableRead("Claude Desktop 接管状态");
  }
  return {
    desktop: desktopTakeover(raw.desktop as Record<string, unknown>),
  };
}

/** 应用/撤销的回包就是 Desktop 的接管状态：页面直接用返回的结论，不再猜。 */
function usableClaudeDesktopTakeover(payload: unknown): ClaudeDesktopTakeover {
  if (typeof payload !== "object" || payload === null) throw unusableRead("Claude Desktop 接管状态");
  return desktopTakeover(payload as Record<string, unknown>);
}

/** Devin 设置的可用部分：坏绑定丢掉，缺字段交给界面按"读不到就当空"处理。 */
function usableDevinSettings(payload: unknown, write: boolean): DevinSettings {
  const settings = usableSettings<DevinSettings>(payload, ["bindings"], "Devin 设置", write);
  const bindings = settings.bindings
    .filter((binding): binding is DevinModelBinding => (
      typeof binding === "object" && binding !== null
    ));
  if (bindings.length !== settings.bindings.length) {
    console.warn(`[api] Devin 设置：丢弃了 ${settings.bindings.length - bindings.length} 条结构不完整的映射`);
  }
  if (settings.default_model_uid !== null && typeof settings.default_model_uid !== "string") {
    console.warn("[api] Devin 设置：default_model_uid 缺失或不是字符串");
    throw new Error(write ? t("保存失败") : t("读取失败"));
  }
  const defaultModelUid = typeof settings.default_model_uid === "string" && settings.default_model_uid.trim()
    ? settings.default_model_uid.trim()
    : null;
  return { ...settings, bindings, default_model_uid: defaultModelUid };
}

/**
 * 价格设置只由「模型哈希 → 一套价格」组成，语言/币种各一套。
 *
 * `models` 不是对象时按空表处理：那一页只是暂时没有单价，不该让整个设置页出错。
 */
function usablePricing(payload: unknown): TokenPricingSettings {
  const models = (payload as TokenPricingSettings | null)?.models;
  if (typeof models !== "object" || models === null || Array.isArray(models)) {
    console.warn("[api] 价格设置：models 不是对象，已按空表处理");
    return { models: {} };
  }
  return { models };
}

/** 默认请求超时（毫秒）。长任务显式传 `timeoutMs: null` 关闭。 */
const DEFAULT_TIMEOUT_MS = 15000;

/**
 * 写请求的超时（毫秒）。
 *
 * 读和写的超时不是一回事：读超时就是"没读到"，写超时是"服务端可能已经落库了"。15 秒对
 * 一次批量导入、一次宿主设置写入（要读写文件、算 SHA-256）根本不够，而且超时会把这次写入
 * 报成失败，诱导用户重复提交。写请求一律给 60 秒（服务端自己的关停预算才 30 秒）。
 * 显式传 `timeoutMs` 仍然优先。
 */
const WRITE_TIMEOUT_MS = 60_000;

/** 带 HTTP 状态码的请求错误，便于调用方区分 404（如 Web 态无桌面桥接路由）与其它失败。 */
export class HttpStatusError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "HttpStatusError";
    this.status = status;
  }
}

/** 这个方法算不算写。GET/HEAD 之外的都按写处理（含 DELETE、PUT、POST、PATCH）。 */
export function requestTimeoutMs(method: string | undefined): number {
  const normalized = (method ?? "GET").toUpperCase();
  return normalized === "GET" || normalized === "HEAD" ? DEFAULT_TIMEOUT_MS : WRITE_TIMEOUT_MS;
}

/** 请求选项：在标准 RequestInit 之上多一个可选的超时毫秒数。 */
type RequestOptions = RequestInit & { timeoutMs?: number | null };

/** 判断一个错误是否由超时中止产生（原生 AbortSignal.timeout 抛 name 为 TimeoutError 的异常）。 */
function isTimeoutAbort(cause: unknown): boolean {
  if (typeof cause !== "object" || cause === null) return false;
  return (cause as { name?: unknown }).name === "TimeoutError";
}

async function request<T>(path: string, init?: RequestOptions): Promise<T> {
  const { timeoutMs, ...rest } = init ?? {};
  const callerSignal = rest.signal ?? undefined;
  const effectiveTimeoutMs = typeof timeoutMs === "undefined"
    ? requestTimeoutMs(rest.method as string | undefined)
    : typeof timeoutMs === "number" && timeoutMs > 0 ? timeoutMs : null;
  const hasTimeout = effectiveTimeoutMs !== null;

  // AbortSignal.timeout / AbortSignal.any 不一定存在：按需探测，缺失时用兜底实现。
  const abortStatics: {
    timeout?: (ms: number) => AbortSignal;
    any?: (signals: AbortSignal[]) => AbortSignal;
  } = typeof AbortSignal !== "undefined"
    ? (AbortSignal as unknown as { timeout?: (ms: number) => AbortSignal; any?: (signals: AbortSignal[]) => AbortSignal })
    : {};
  const nativeTimeout = abortStatics.timeout;
  const nativeAny = abortStatics.any;

  let combinedSignal: AbortSignal | undefined = callerSignal;
  let timedOut = false;
  let timeoutTimer: ReturnType<typeof setTimeout> | null = null;

  if (hasTimeout) {
    if (nativeTimeout && (!callerSignal || nativeAny)) {
      // 优先用平台自带的超时信号；有调用方信号时用 any 合并两者。
      const timeoutSignal = nativeTimeout.call(AbortSignal, effectiveTimeoutMs);
      combinedSignal = callerSignal && nativeAny
        ? nativeAny.call(AbortSignal, [callerSignal, timeoutSignal])
        : timeoutSignal;
    } else {
      // 兜底：AbortController + setTimeout，并把调用方的取消转发进来。
      const controller = new AbortController();
      timeoutTimer = setTimeout(() => {
        timedOut = true;
        controller.abort(new DOMException("timeout", "TimeoutError"));
      }, effectiveTimeoutMs);
      combinedSignal = controller.signal;
      if (callerSignal) {
        if (callerSignal.aborted) controller.abort(callerSignal.reason);
        else callerSignal.addEventListener("abort", () => controller.abort(callerSignal.reason), { once: true });
      }
    }
  }

  const abortedByTimeout = (cause: unknown): boolean =>
    timedOut || isTimeoutAbort(cause) || isTimeoutAbort(combinedSignal?.reason);

  try {
    let response: Response;
    try {
      response = await fetch(`${API_ROOT}${path}`, {
        ...rest,
        signal: combinedSignal,
        headers: rest.body ? { "content-type": "application/json", ...rest.headers } : rest.headers,
      });
    } catch (cause) {
      // 超时和「连不上」必须分开：前者是这次请求太慢，后者是服务没起来。
      if (abortedByTimeout(cause)) throw new RequestTimeoutError({ cause });
      // 调用方主动取消：原样抛出，交给上层判断。
      if (callerSignal?.aborted) throw cause;
      throw new ServiceUnreachableError({ cause });
    }
    if (!response.ok) {
      const body = await response.text();
      const message = errorBodyMessage(response.status, response.statusText, body);
      // 被截断或被整段丢掉的正文留一份现场：提示条只放一句能看的话，细节不该消失。
      if (errorBodyNeedsConsole(message, body)) {
        console.warn(`[api] ${response.status} ${path} 的错误正文（提示条用的是截断版）`, clipConsoleBody(body));
      }
      throw new HttpStatusError(response.status, message);
    }
    if (response.status === 204) return undefined as T;
    return response.json() as Promise<T>;
  } finally {
    if (timeoutTimer !== null) clearTimeout(timeoutTimer);
  }
}

/**
 * Devin 的校验接口同时接受设置文件与安装目录。两段都按“非空才带”处理：
 * 空的输入代表自动探测，不是当前目录或空路径。
 */
function devinHostQuery(path?: string, installRoot?: string): string {
  const params = new URLSearchParams();
  if (path?.trim()) params.set("path", path.trim());
  if (installRoot?.trim()) params.set("install_root", installRoot.trim());
  const query = params.toString();
  return query ? `?${query}` : "";
}

function devinHostBody(path?: string, installRoot?: string, force = false): string {
  const body: { path?: string; install_root?: string; force?: boolean } = {};
  if (path?.trim()) body.path = path.trim();
  if (installRoot?.trim()) body.install_root = installRoot.trim();
  if (force) body.force = true;
  return JSON.stringify(body);
}

/** 调用记录一页的请求：结构不对时按空页处理，不把渲染带崩。 */
function usableCallPage(payload: unknown): CallPage {
  if (typeof payload !== "object" || payload === null) throw unusableRead("调用记录分页");
  const page = payload as Record<string, unknown>;
  const summary = (typeof page.summary === "object" && page.summary !== null ? page.summary : {}) as Record<string, unknown>;
  const numberOrNull = (value: unknown) => typeof value === "number" && Number.isFinite(value) ? value : null;
  return {
    items: usableRows<LlmCall>(page.items, "call_id", "调用记录").map(normalizeLlmCall),
    total: numberOrNull(page.total) ?? 0,
    limit: numberOrNull(page.limit) ?? 0,
    offset: numberOrNull(page.offset) ?? 0,
    summary: {
      calls: numberOrNull(summary.calls) ?? 0,
      completed: numberOrNull(summary.completed) ?? 0,
      average_duration_ms: numberOrNull(summary.average_duration_ms),
      average_ttfb_ms: numberOrNull(summary.average_ttfb_ms),
      total_tokens: numberOrNull(summary.total_tokens) ?? 0,
    },
    models: usableRows<CallModelOption>(page.models, "value", "模型选项").map(option => ({ value: option.value, label: option.label || option.value })),
  };
}

export const api = {
  appInfo: () => request<AppInfo>("/app-info"),
  models: (signal?: AbortSignal) => request<unknown>("/models", { signal }).then(rows => usableRows<Model>(rows, "model_hash", "模型列表")),
  createModels: (models: ModelInput[]) => request<unknown>("/models", { method: "POST", body: JSON.stringify({ models }) }).then(rows => usableRows<Model>(rows, "model_hash", "模型库")),
  duplicateModel: (hash: string, displayName: string) => request<unknown>(`/models/${encodeURIComponent(hash)}/duplicate`, { method: "POST", body: JSON.stringify({ display_name: displayName }) }).then(row => requireRow<Model>(row, "model_hash", "复制模型")),
  reorderModels: (modelHashes: string[]) => request<unknown>("/models/order", { method: "PUT", body: JSON.stringify({ model_hashes: modelHashes }) }).then(rows => usableRows<Model>(rows, "model_hash", "模型库")),
  discoverModels: (input: ModelDiscoveryInput) => request<{ models: string[] }>("/models/discover", { method: "POST", body: JSON.stringify(input) }),
  previewV0049Models: () => request<LegacyModelImportPreview>("/models/import-v0049"),
  importV0049Models: () => request<LegacyModelImportResult>("/models/import-v0049", { method: "POST" }),
  updateModel: (hash: string, model: ModelInput) => request<unknown>(`/models/${hash}`, { method: "PUT", body: JSON.stringify(model) }).then(row => requireRow<Model>(row, "model_hash", "更新模型")),
  deleteModel: (hash: string) => request<void>(`/models/${hash}`, { method: "DELETE" }),
  // 连通性测试可能跑几十秒，关掉默认超时，沿用调用方传进来的取消信号。
  testModel: (hash: string, testId: string, signal?: AbortSignal) => request<ModelConnectivityResult>(`/models/${encodeURIComponent(hash)}/test/${encodeURIComponent(testId)}`, { method: "POST", signal, timeoutMs: null }),
  probeModel: (hash: string, testId: string, signal?: AbortSignal) => request<ModelCapabilityProbeResult>(`/models/${encodeURIComponent(hash)}/probe/${encodeURIComponent(testId)}`, { method: "POST", signal, timeoutMs: null }),
  cancelModelTest: (hash: string, testId: string) => request<void>(`/models/${encodeURIComponent(hash)}/test/${encodeURIComponent(testId)}`, { method: "DELETE" }),
  overview: (filter?: { startMs: number; endMs: number; modelHashes?: string[]; clientSource?: string; bucketMs?: number }, signal?: AbortSignal) => {
    const params = new URLSearchParams();
    if (filter) {
      params.set("start_ms", String(filter.startMs));
      params.set("end_ms", String(filter.endMs));
      if (filter.modelHashes?.length) params.set("model_hashes", JSON.stringify(filter.modelHashes));
      // 客户端来源是单选：不传就是全部客户端，和模型多选是两套语义。
      if (filter.clientSource) params.set("client_source", filter.clientSource);
      if (filter.bucketMs) params.set("bucket_ms", String(filter.bucketMs));
    }
    const query = params.toString();
    return request<Overview>(`/overview${query ? `?${query}` : ""}`, { signal }).then(report => {
      // 分桶序列与四项计数是首页每一块数据的入口：缺了它们，页面会在 .map 处抛错。
      // 这里当作一次普通的读取失败（保留上一份数据），而不是把坏结构交给渲染。
      if (typeof report !== "object" || report === null
        || !Array.isArray(report.token_usage_series)
        || typeof report.metrics !== "object" || report.metrics === null
        || typeof report.metrics.llm_calls !== "number") {
        throw unusableRead("概览统计");
      }
      return report;
    });
  },
  cursorHarness: (signal?: AbortSignal) => request<CursorHarnessStatus>("/harness/cursor/status", { signal }),
  codexSettings: () => request<unknown>("/codex/settings").then(settings => usableCodexSettings(settings, false)),
  setCodexSettings: (settings: CodexSettings) => request<unknown>("/codex/settings", { method: "PUT", body: JSON.stringify(settings) }).then(saved => usableCodexSettings(saved, true)),
  codexStatus: (signal?: AbortSignal) => request<unknown>("/codex/status", { signal }).then(usableCodexStatus),
  codexUiCache: (signal?: AbortSignal) => request<unknown>("/codex/ui-cache", { signal }).then(usableCodexUiCache),
  repairCodexUiCache: () => request<unknown>("/codex/ui-cache/repair", { method: "POST" }).then(usableCodexUiCache),
  applyCodex: (force = false) => request<unknown>("/codex/apply", { method: "POST", body: JSON.stringify({ force }) }).then(usableCodexStatus),
  restoreCodex: () => request<unknown>("/codex/restore", { method: "POST" }).then(usableCodexStatus),
  claudeSettings: () => request<unknown>("/claude/settings").then(settings => usableClaudeSettings(settings, false)),
  setClaudeSettings: (settings: ClaudeSettings) => request<unknown>("/claude/settings", { method: "PUT", body: JSON.stringify(settings) }).then(saved => usableClaudeSettings(saved, true)),
  claudeStatus: (signal?: AbortSignal) => request<unknown>("/claude/status", { signal }).then(usableClaudeStatus),
  rotateClaudeToken: () => request<unknown>("/claude/token/rotate", { method: "POST" }).then((payload): ClaudeTokenRotation => {
    const result = payload as { token?: unknown } | null;
    if (typeof result?.token !== "string" || result.token === "") {
      throw new Error(t("服务端没有返回新令牌"));
    }
    return { token: result.token };
  }),
  claudeTakeover: (signal?: AbortSignal) => request<unknown>("/claude/takeover", { signal }).then(usableClaudeTakeover),
  antigravityExecutorSettings: () => request<unknown>("/antigravity-executor/settings").then(settings => usableAntigravityExecutorSettings(settings, false)),
  setAntigravityExecutorSettings: (settings: AntigravityExecutorSettingsUpdate) => request<unknown>("/antigravity-executor/settings", { method: "PUT", body: JSON.stringify(settings) }).then(usableAntigravityExecutorStatus),
  antigravityExecutorStatus: (signal?: AbortSignal) => request<unknown>("/antigravity-executor/status", { signal }).then(usableAntigravityExecutorStatus),
  launchAntigravityExecutorHub: (options?: { restart?: boolean; direct?: boolean }) => request<unknown>("/antigravity-executor/launch", { method: "POST", body: JSON.stringify(options ?? {}) }).then(usableAntigravityExecutorStatus),
  cleanupAntigravityExecutorResidual: () => request<unknown>("/antigravity-executor/cleanup", { method: "POST" }).then(usableAntigravityExecutorStatus),
  // 应用/撤销都返回服务端状态：撤销结果可能保留用户改动，页面要显示服务端实际做了什么。
  applyClaudeDesktop: (models: ClaudeDesktopModel[], force = false) => request<unknown>("/claude/takeover/desktop", { method: "PUT", body: JSON.stringify({ action: "apply", models, ...(force ? { force: true } : {}) }) }).then(usableClaudeDesktopTakeover),
  undoClaudeDesktop: () => request<unknown>("/claude/takeover/desktop", { method: "PUT", body: JSON.stringify({ action: "undo", models: [] }) }).then(usableClaudeDesktopTakeover),
  devinSettings: () => request<unknown>("/devin/settings").then(settings => usableDevinSettings(settings, false)),
  devinStatus: (signal?: AbortSignal) => request<unknown>("/devin/status", { signal }).then(requireDevinStatus),
  setDevinSettings: (settings: DevinSettings) => request<unknown>("/devin/settings", { method: "PUT", body: JSON.stringify(settings) }).then(saved => usableDevinSettings(saved, true)),
  /** Without a path the server finds the Devin data directory itself. */
  devinHostStatus: (path?: string, installRoot?: string, signal?: AbortSignal) => request<DevinHostStatus>(`/harness/devin/host/status${devinHostQuery(path, installRoot)}`, { signal }),
  /** The identifiers Devin itself asks for, read from the installed client. */
  devinModelUids: (installRoot?: string) => request<DevinModelUids>(`/harness/devin/model-uids${devinHostQuery(undefined, installRoot)}`),
  applyDevinHostConfiguration: (path?: string, installRoot?: string, force = false) => request<DevinHostApplyResult>("/harness/devin/host/apply", { method: "POST", body: devinHostBody(path, installRoot, force) }),
  /** 只重打扩展补丁；设置已经指向本机网关时用于客户端升级后的修复。 */
  repairDevinHostConfiguration: (path?: string, installRoot?: string) => request<DevinHostStatus>("/harness/devin/host/repair", { method: "POST", body: devinHostBody(path, installRoot) }),
  restoreDevinHostConfiguration: (path?: string, installRoot?: string) => request<{ restored: boolean }>("/harness/devin/host/restore", { method: "POST", body: devinHostBody(path, installRoot) }),
  initializeCursorCa: () => request<CursorHarnessStatus>("/harness/cursor/ca/initialize", { method: "POST" }),
  plugins: (signal?: AbortSignal) => request<unknown>("/plugins", { signal }).then(rows => usableRows<PluginDescriptor>(
    rows,
    "id",
    "插件列表",
    // providers / resources 是插件信息的两个数组入口：缺了它们，插件列表与模型选择器
    // 都会在 .flatMap 处抛错，所以整条丢掉（控制台留记录）。
    ["providers", "resources"],
  )),
  pluginOAuthBegin: (pluginId: string, resourceType: string, methodId: string) => request<PluginOAuthBegin>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/add/${encodeURIComponent(methodId)}/begin`, { method: "POST" }),
  // OAuth 轮询由调用方按服务端给的间隔反复发起，单次请求不该用默认超时掐断。
  pluginOAuthPoll: (sessionId: string, signal?: AbortSignal) => request<PluginOAuthPoll>(`/plugins/oauth/${encodeURIComponent(sessionId)}/poll`, { method: "POST", signal, timeoutMs: null }),
  importPluginResources: (pluginId: string, resourceType: string, files: PluginImportFile[]) => request<PluginImportResult>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/import`, { method: "POST", body: JSON.stringify(files) }),
  refreshPluginResource: (pluginId: string, resourceType: string, resourceId: string) => request<void>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/${encodeURIComponent(resourceId)}/refresh`, { method: "POST" }),
  pluginResourceAction: (pluginId: string, resourceType: string, resourceId: string, actionId: string, input: unknown = {}) => request<PluginResourceActionResult>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/${encodeURIComponent(resourceId)}/actions/${encodeURIComponent(actionId)}`, { method: "POST", body: JSON.stringify(input) }),
  deletePluginResource: (pluginId: string, resourceType: string, resourceId: string) => request<void>(`/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/${encodeURIComponent(resourceId)}`, { method: "DELETE" }),
  syncPluginModels: (pluginId: string, providerId: string) => request<{ models: number }>(`/plugins/${encodeURIComponent(pluginId)}/providers/${encodeURIComponent(providerId)}/models/sync`, { method: "POST" }),
  setPluginModelEnabled: (pluginId: string, providerId: string, modelId: string, enabled: boolean) => request<void>(`/plugins/${encodeURIComponent(pluginId)}/providers/${encodeURIComponent(providerId)}/models/enabled`, { method: "PUT", body: JSON.stringify({ modelId, enabled }) }),
  /**
   * 导出地址必须留在页面真正的 origin 上（`/__byok-api__/` 与页面同源）。
   *
   * 不能用已保存的 `service_port`：那是下次启动的期望端口，改完还没重启时，
   * 浏览器会拿着一个没人监听的端口去导出。
   */
  pluginResourceExportUrl: (pluginId: string, resourceType: string) => `${window.location.origin}${API_ROOT}/plugins/${encodeURIComponent(pluginId)}/resources/${encodeURIComponent(resourceType)}/export`,
  removePluginConfiguration: (pluginId: string) => request<void>(`/plugins/${encodeURIComponent(pluginId)}`, { method: "DELETE" }),
  pluginRuntime: (signal?: AbortSignal) => request<PluginRuntimeStatus>("/plugins/runtime", { signal }),
  initializePluginRuntime: () => request<PluginRuntimeStatus>("/plugins/runtime", { method: "POST" }),
  cancelPluginRuntimeInitialization: () => request<PluginRuntimeStatus>("/plugins/runtime", { method: "DELETE" }),
  openCursorCaInstallTerminal: async () => {
    if (!packagedDesktop) throw new Error(t("请在桌面应用中打开终端安装 CA"));
    const { invoke } = await import("@tauri-apps/api/core");
    await invoke("open_cursor_ca_install_terminal");
  },
  copyCursorText: async (text: string) => {
    if (packagedDesktop) {
      const { writeText } = await import("@tauri-apps/plugin-clipboard-manager");
      await writeText(text);
      return;
    }
    // 详情页也可能在系统浏览器里打开；那里没有 Tauri，只能走浏览器剪贴板。
    const clipboard = globalThis.navigator?.clipboard;
    if (typeof clipboard?.writeText !== "function") {
      throw new Error(t("当前环境不支持写入剪贴板"));
    }
    await clipboard.writeText(text);
  },
  /**
   * 打开日志目录（`<数据目录>\logs`）。
   *
   * 走一个只认这一个路径的窄命令：`tauri-plugin-opener` 的路径权限没有开，
   * 而它的通用 `openPath` 会把"打开文件系统任意路径"的能力交给 webview。
   */
  openLogDirectory: async () => {
    if (!packagedDesktop) throw new Error(t("请在桌面应用中打开日志目录"));
    const { invoke } = await import("@tauri-apps/api/core");
    await invoke("open_log_directory");
  },
  setCursorMode: (mode: CursorMode, force = false) => request<CursorHarnessStatus>("/harness/cursor/mode", { method: "PUT", body: JSON.stringify({ mode, force }) }),
  calls: (signal?: AbortSignal) => request<unknown>("/llm-calls?limit=200", { signal }).then(rows => usableRows<LlmCall>(rows, "call_id", "调用记录").map(normalizeLlmCall)),
  /** 服务端筛选 + 分页：返回当页行、全匹配集统计与模型下拉项。 */
  callsPage: (query: CallPageQuery, signal?: AbortSignal) => {
    const params = new URLSearchParams();
    for (const [key, value] of Object.entries(query)) {
      if (typeof value === "undefined" || value === "" || value === false) continue;
      params.set(key, String(value));
    }
    const search = params.toString();
    return request<unknown>(search ? `/llm-calls/page?${search}` : "/llm-calls/page", { signal }).then(usableCallPage);
  },
  harnessCalls: (signal?: AbortSignal) => request<unknown>("/llm-calls?limit=200&per_client=true", { signal }).then(rows => usableRows<LlmCall>(rows, "call_id", "调用记录").map(normalizeLlmCall)),
  /**
   * 一次调用的完整记录。
   *
   * 详情是独立窗口里的整页内容：少一个字段（比如没有 response_chunks）以前会在渲染
   * 时抛错，把窗口变成空白。这里在边界上把形状补齐/校验，页面只需要处理正常数据。
   */
  call: (id: string) => request<CallDetail>(`/llm-calls/${encodeURIComponent(id)}`).then(detail => {
    const call = detail?.call;
    if (typeof call !== "object" || call === null || typeof call.call_id !== "string") {
      throw unusableRead("调用详情");
    }
    return { ...detail, call: normalizeLlmCall(call), response_chunks: Array.isArray(detail.response_chunks) ? detail.response_chunks : [] };
  }),
  openCallDetails: async (id: string) => {
    const hash = `#/calls/${encodeURIComponent(id)}`;
    const url = new URL(window.location.href);
    url.hash = hash.slice(1);
    try {
      await request<void>("/desktop/open-external-url", { method: "POST", body: JSON.stringify({ url: url.toString() }) });
    } catch (cause) {
      // Web 托管/开发态没有桌面桥接路由，回退为当前窗口路由跳转，保证详情页可达。
      if (cause instanceof HttpStatusError && cause.status === 404) {
        window.location.hash = hash;
        return;
      }
      throw cause;
    }
  },
  openExternalUrl: async (url: string) => {
    try {
      await request<void>("/desktop/open-external-url", { method: "POST", body: JSON.stringify({ url }) });
    } catch (cause) {
      if (cause instanceof HttpStatusError && cause.status === 404) {
        if (typeof window !== "undefined" && typeof window.open === "function") {
          window.open(url, "_blank", "noopener,noreferrer");
        }
        return;
      }
      throw cause;
    }
  },
  /** Windows NSIS 更新安装器会直接结束旧进程，安装前先写优雅退出标记以免收尾助手误判为崩溃。 */
  prepareUpdateExit: () => request<void>("/app/prepare-update-exit", { method: "POST" }),
  observability: (signal?: AbortSignal) => request<{ detailed: boolean }>("/settings/observability", { signal }),
  setObservability: (detailed: boolean) => request<{ detailed: boolean }>("/settings/observability", { method: "PUT", body: JSON.stringify({ detailed }) }),
  ports: (signal?: AbortSignal) => request<PortSettings>("/settings/ports", { signal }),
  setPorts: (settings: PortSettings) => request<PortSettings>("/settings/ports", { method: "PUT", body: JSON.stringify(settings) }),
  statisticsStorage: () => request<StatisticsStorage>("/settings/storage/statistics"),
  clearStatisticsStorage: (scope: StatisticsStorageScope) => request<StatisticsStorage>("/settings/storage/statistics", { method: "DELETE", body: JSON.stringify({ scope }) }),
  /** 请求整库压缩；服务端只在没有活跃 Agent 请求时执行。 */
  compactStatisticsStorage: () => request<StatisticsStorage>("/settings/storage/compact", { method: "POST" }),
  proxySettings: () => request<ProxySettings>("/settings/proxy"),
  setProxySettings: (settings: ProxySettingsInput) => request<ProxySettings>("/settings/proxy", { method: "PUT", body: JSON.stringify(settings) }),
  outboundStatus: () => request<OutboundStatus>("/settings/outbound"),
  tabSettings: () => request<TabSettings>("/settings/tab"),
  setTabSettings: (settings: TabSettings) => request<TabSettings>("/settings/tab", { method: "PUT", body: JSON.stringify(settings) }),
  desktopSettings: (signal?: AbortSignal) => request<DesktopSettings>("/settings/desktop", { signal }),
  setDesktopSettings: (patch: DesktopSettingsPatch) => request<DesktopSettings>("/settings/desktop", { method: "PUT", body: JSON.stringify(patch) }),
  commitSettings: (locale: Locale) => request<CommitSettingsView>("/settings/commit", { headers: { "accept-language": locale } }),
  setCommitSettings: (settings: CommitSettings, locale?: Locale) => request<CommitSettingsView>("/settings/commit", {
    method: "PUT",
    body: JSON.stringify(settings),
    ...(locale ? { headers: { "accept-language": locale } } : {}),
  }),
  compactionSettings: () => request<CompactionSettings>("/settings/compaction"),
  setCompactionSettings: (settings: CompactionSettings) => request<CompactionSettings>("/settings/compaction", { method: "PUT", body: JSON.stringify(settings) }),
  visionSettings: (signal?: AbortSignal) => request<VisionSettings>("/settings/vision", { signal }),
  setVisionSettings: (settings: VisionSettings) => request<VisionSettings>("/settings/vision", { method: "PUT", body: JSON.stringify(settings) }),
  externalApiSettings: (signal?: AbortSignal) => request<ExternalApiSettings>("/settings/external-api", { signal }),
  setExternalApiSettings: (settings: ExternalApiSettings) => request<ExternalApiSettings>("/settings/external-api", { method: "PUT", body: JSON.stringify(settings) }),
  webSearchSettings: (signal?: AbortSignal) => request<WebSearchSettingsView>("/settings/web-search", { signal }),
  setWebSearchSettings: (settings: WebSearchSettingsInput) => request<WebSearchSettingsView>("/settings/web-search", { method: "PUT", body: JSON.stringify(settings) }),
  testWebSearchProvider: (id: string, key?: string, customProvider?: CustomSearchProvider) => {
    const payload: { id: string; key?: string; custom_provider?: CustomSearchProvider } = { id };
    if (key !== undefined) payload.key = key;
    if (customProvider !== undefined) payload.custom_provider = customProvider;
    return request<WebSearchTestResult>("/settings/web-search/test", { method: "POST", body: JSON.stringify(payload) });
  },
  pricingSettings: (signal?: AbortSignal) => request<TokenPricingSettings>("/settings/pricing", { signal }).then(usablePricing),
  setModelPricing: (modelHash: string, pricing: ModelTokenPricing) => request<TokenPricingSettings>(`/settings/pricing/${encodeURIComponent(modelHash)}`, { method: "PUT", body: JSON.stringify(pricing) }).then(usablePricing),
  removeModelPricing: (modelHash: string) => request<TokenPricingSettings>(`/settings/pricing/${encodeURIComponent(modelHash)}`, { method: "DELETE" }).then(usablePricing),
};
