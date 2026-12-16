import { useSyncExternalStore } from "react";
import { api, ServiceUnreachableError, type AntigravityStatus, type ModelTokenPricing, type ClaudeStatus, type ClaudeTakeover, type CodexStatus, type CursorHarnessStatus, type CursorMode, type DevinHostStatus, type DevinStatus, type LlmCall, type Model, type ModelInput, type Overview, type PluginDescriptor, type PluginRuntimeStatus, type PortSettings, type TokenPricingSettings } from "../api";
import { applyTheme, defaultThemeId, type ThemeId } from "../theme/theme";
import { getUiPreferences, saveUiPreferences } from "./uiPreferences";

/** Missing rules are unpriced; no supplier's rates become a global default. */
export const DEFAULT_TOKEN_PRICING: TokenPricingSettings = { models: {} };

export type AppSnapshot = {
  models: Model[];
  /** 第一次模型请求是否已经成功返回；区分“还没加载”与“确实没有模型”。 */
  modelsLoaded: boolean;
  calls: LlmCall[];
  overview: Overview;
  detailed: boolean;
  /** 开发者模式：界面显示内部标识与协议字段。默认关，存在 server 的 desktop 设置里。 */
  developerMode: boolean;
  ports: PortSettings;
  pricing: TokenPricingSettings;
  busy: boolean;
  error: string | null;
  /** 本地管理服务连不上时为 true；界面据此持续重试并明确说明状态。 */
  offline: boolean;
  theme: ThemeId;
  cursorHarness: CursorHarnessStatus | null;
  /** Gateway state for the Devin module, refreshed with everything else. */
  devinStatus: DevinStatus | null;
  devinHostStatus: DevinHostStatus | null;
  codexStatus: CodexStatus | null;
  antigravityStatus: AntigravityStatus | null;
  /** Antigravity 状态读取失败的原始错误；null 表示最近一次读取正常。 */
  antigravityError: unknown;
  /** Claude 网关的运行状态；与 Claude 接管结果一起刷新。 */
  claudeStatus: ClaudeStatus | null;
  claudeTakeover: ClaudeTakeover | null;
  cursorBusy: boolean;
  pluginRuntime: PluginRuntimeStatus | null;
  plugins: PluginDescriptor[];
  /** 每次发起整库刷新时递增：CallsPage 等独立分页视图据此响应右上角全局刷新。 */
  refreshSeq: number;
};

/**
 * 主题不再从 `localStorage` 读。
 *
 * 那份值绑在管理端口 origin 上：端口一变（产品明说的行为）就再也读不到，主题悄悄回到默认。
 * 现在服务端是唯一权威（`uiPreferences.ts`），启动时异步读回来再 `applyThemePreference`；
 * 在那之前先用默认主题渲染。
 */
let snapshot: AppSnapshot = {
  models: [],
  modelsLoaded: false,
  calls: [],
  overview: {
    metrics: {
      llm_calls: 0,
      successful_calls: 0,
      failed_calls: 0,
      token_usage: 0,
      prompt_tokens: 0,
      input_tokens: 0,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      output_tokens: 0,
    },
    token_usage_granularity: "day",
    token_usage_series: [],
  },
  detailed: false,
  developerMode: false,
  ports: { proxy_port: 0, service_port: 0 },
  pricing: DEFAULT_TOKEN_PRICING,
  busy: false,
  error: null,
  offline: false,
  theme: defaultThemeId,
  cursorHarness: null,
  devinStatus: null,
  devinHostStatus: null,
  codexStatus: null,
  antigravityStatus: null,
  antigravityError: null,
  claudeStatus: null,
  claudeTakeover: null,
  cursorBusy: false,
  pluginRuntime: null,
  plugins: [],
  refreshSeq: 0,
};

const listeners = new Set<() => void>();

function update(patch: Partial<AppSnapshot>) {
  snapshot = { ...snapshot, ...patch };
  listeners.forEach((listener) => listener());
}

let activePerformCount = 0;

async function perform(task: () => Promise<void>) {
  if (activePerformCount === 0) update({ error: null });
  activePerformCount += 1;
  try {
    await task();
    if (snapshot.offline) update({ offline: false });
  } catch (cause) {
    if (cause instanceof ServiceUnreachableError) update({ offline: true, error: null });
    else update({ error: cause instanceof Error ? cause.message : String(cause) });
  } finally {
    activePerformCount = Math.max(0, activePerformCount - 1);
  }
}

/**
 * 刷新代际。挂载时的刷新、手动点刷新、改完设置后的刷新会重叠，没有这个守卫时
 * 先发起的请求晚返回就会把新数据覆盖回旧值（"刚改完又显示旧的"）。
 */
let refreshGeneration = 0;

/** 当前在跑的刷新。发起新刷新或做数据变更前先中止它，避免旧结果回填。 */
let refreshController: AbortController | null = null;
let callsRefreshing = false;

/**
 * 已成功写入的服务端设置字段各自的代际。
 *
 * 设置类写入就地更新快照、不再整批刷新，但一个刷新批次可能在写入落库之前就读到旧值，
 * 晚提交时会把刚保存的值盖回去——包括"写入进行中又发起的新刷新"。批次开始时记下这四个
 * 字段的代际，提交时只对「批次开始后又被写过」的字段弃权：其余字段照常更新，一次开关
 * 保存不会把整批首页数据丢掉。
 */
const settingsWrites = { detailed: 0, ports: 0, pricing: 0, developerMode: 0 };
type SettingsField = keyof typeof settingsWrites;

/** 记下一个设置字段已经落库：早于此刻开始的刷新批次对该字段弃权。 */
function markSettingsWritten(field: SettingsField) {
  settingsWrites[field] += 1;
}

/**
 * 作废在途的刷新：只递增代际并中止它的请求，不发起新的一次。
 *
 * 变更类操作在动手前先调用，保证旧刷新晚返回时不会把刚写入的状态覆盖回去；
 * 之后再按需调用 refresh() 拉取权威数据。
 */
function invalidateRefresh() {
  refreshGeneration += 1;
  refreshController?.abort();
  refreshController = null;
}

const pricingWrites = new Map<string, number>();

function commitPricingWrite(modelHash: string, saved: TokenPricingSettings, started: Map<string, number>) {
  const models = { ...saved.models };
  for (const [key, generation] of pricingWrites) {
    if (key === modelHash || generation === (started.get(key) ?? 0)) continue;
    if (Object.hasOwn(snapshot.pricing.models, key)) models[key] = snapshot.pricing.models[key];
    else delete models[key];
  }
  pricingWrites.set(modelHash, (pricingWrites.get(modelHash) ?? 0) + 1);
  markSettingsWritten("pricing");
  update({ pricing: { models } });
}

async function readDevinStatus(signal?: AbortSignal) {
  const devinStatus = await api.devinStatus(signal);
  const preferences = getUiPreferences();
  const devinHostStatus = devinStatus.enabled && devinStatus.ready
    ? await api.devinHostStatus(preferences.devinHostPath ?? undefined, preferences.devinInstallRoot ?? undefined, signal).catch(() => null)
    : null;
  return { devinStatus, devinHostStatus };
}

export const appStore = {
  subscribe(listener: () => void) {
    listeners.add(listener);
    return () => listeners.delete(listener);
  },
  getSnapshot: () => snapshot,

  /**
   * 每个接口分别落库：一个次要接口（比如插件运行时）失败时，其余数据照常更新，
   * 只有失败项保留旧值。以前整批走 `Promise.all`，任一接口抛错就把已经拿到的数据
   * 全部丢掉，界面上表现为"数据停在刚才"。
   *
   * 返回这一批有没有把模型列表写进快照（`false` = 模型接口失败，或这一批已被更新的
   * 一批取代）。乐观改动的回滚要用它判断"权威数据到底拿没拿到"。
   */
  async refresh(): Promise<boolean> {
    const generation = ++refreshGeneration;
    // 这一批请求读到的设置字段：提交时和写入代际比对，避免把刚保存的值盖回去。
    const settingsWritesAtStart = { ...settingsWrites };
    const writtenSince = (field: SettingsField) => settingsWritesAtStart[field] !== settingsWrites[field];
    // 中止上一次还没落库的刷新，避免它晚返回时把新数据覆盖回旧值。
    refreshController?.abort();
    const controller = new AbortController();
    refreshController = controller;
    const { signal } = controller;
    update({ busy: true, error: null, refreshSeq: snapshot.refreshSeq + 1 });
    const results = await Promise.allSettled([
      api.models(signal),
      api.calls(signal),
      api.overview(undefined, signal),
      api.observability(signal),
      api.ports(signal),
      api.pricingSettings(signal),
      api.cursorHarness(signal),
      readDevinStatus(signal),
      api.pluginRuntime(signal),
      api.plugins(signal),
      api.desktopSettings(signal),
      api.codexStatus(signal),
      api.antigravityStatus(signal),
      api.claudeStatus(signal),
      api.claudeTakeover(signal),
    ]);
    // 已经有更新的一批在跑：这一批整批丢弃，busy 交给新的一批收尾。
    // 若是变更操作只作废、没有新开刷新（refreshController 已清空），这里要自己把 busy 清掉，
    // 否则界面会一直转圈。
    if (generation !== refreshGeneration) {
      if (refreshController === null) update({ busy: false });
      return false;
    }
    if (refreshController === controller) refreshController = null;
    const labels = [
      t("模型库"), t("调用记录"), t("概览统计"), t("调用观测"), t("端口设置"),
      t("Token 定价"), t("Grok Build 接管状态"), t("Devin 网关状态"), t("插件运行时"),
      t("插件列表"), t("应用设置"), t("Codex 接管状态"), t("Antigravity 接入状态"), t("Claude 网关状态"), t("Claude 接管状态"),
    ];
    const [models, calls, overview, observability, ports, pricing, cursorHarness, devinStatus, pluginRuntime, plugins, desktop, codexStatus, antigravityStatus, claudeStatus, claudeTakeover] = results;
    const patch: Partial<AppSnapshot> = {};
    if (models.status === "fulfilled") {
      patch.models = models.value;
      patch.modelsLoaded = true;
    }
    if (calls.status === "fulfilled") patch.calls = calls.value;
    if (overview.status === "fulfilled") patch.overview = overview.value;
    if (observability.status === "fulfilled" && !writtenSince("detailed")) patch.detailed = observability.value.detailed;
    if (ports.status === "fulfilled" && !writtenSince("ports")) patch.ports = ports.value;
    if (pricing.status === "fulfilled" && !writtenSince("pricing")) patch.pricing = pricing.value;
    if (cursorHarness.status === "fulfilled") patch.cursorHarness = cursorHarness.value;
    if (devinStatus.status === "fulfilled") Object.assign(patch, devinStatus.value);
    else patch.devinHostStatus = null;
    if (codexStatus.status === "fulfilled") patch.codexStatus = codexStatus.value;
    if (antigravityStatus.status === "fulfilled") {
      patch.antigravityStatus = antigravityStatus.value;
      patch.antigravityError = null;
    } else if (!(antigravityStatus.reason instanceof ServiceUnreachableError)) {
      patch.antigravityError = antigravityStatus.reason;
    }
    if (claudeStatus.status === "fulfilled") patch.claudeStatus = claudeStatus.value;
    if (claudeTakeover.status === "fulfilled") patch.claudeTakeover = claudeTakeover.value;
    if (pluginRuntime.status === "fulfilled") patch.pluginRuntime = pluginRuntime.value;
    if (plugins.status === "fulfilled") patch.plugins = plugins.value;
    if (desktop.status === "fulfilled" && !writtenSince("developerMode")) patch.developerMode = desktop.value.developer_mode;
    const failures = results.filter((result): result is PromiseRejectedResult => result.status === "rejected");
    // 只有「服务连不上」才算离线；超时是 RequestTimeoutError，不算离线。
    const unreachable = failures.some((failure) => failure.reason instanceof ServiceUnreachableError);
    // offline 的语义不变：只要有接口报"连不上"就是离线；只要有接口答了话，就不算离线。
    if (unreachable) patch.offline = true;
    else if (failures.length < results.length) patch.offline = false;
    const failedLabels = results.flatMap((result, index) => result.status === "rejected" && !(result.reason instanceof ServiceUnreachableError) ? [labels[index]] : []);
    if (failedLabels.length > 0) {
      patch.error = t("部分数据刷新失败：{items}。其余数据已更新，失败项保留上一次的值。", { items: failedLabels.join("、") });
    }
    update({ ...patch, busy: false });
    return patch.models !== undefined;
  },

  async deleteModel(modelHash: string) {
    const previous = snapshot.models;
    await perform(async () => {
      // 变更前先作废在途刷新，并乐观移除，界面立刻反映删除。
      invalidateRefresh();
      update({ models: previous.filter((model) => model.model_hash !== modelHash) });
      try {
        await api.deleteModel(modelHash);
      } catch (cause) {
        // 删除没落库（4xx/5xx、服务不可达，或超时但服务端其实已经删了）：先拉一次权威
        // 数据来定谁对，而不是把乐观结果当结论留在界面上。
        const refreshed = await appStore.refresh();
        // 连模型列表都没取到（或这一批已被取代）时才退回删除前的数组：宁可多显示一条
        // 服务端已删的模型，也不能让界面继续声称那条模型不存在。
        if (!refreshed) update({ models: previous });
        throw cause;
      }
      await appStore.refresh();
    });
  },

  async initializeCursorCa() {
    update({ cursorBusy: true, error: null });
    try {
      const status = await api.initializeCursorCa();
      update({ cursorHarness: status });
      return status;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    } finally { update({ cursorBusy: false }); }
  },
  async initializePluginRuntime() {
    update({ error: null });
    try {
      const pluginRuntime = await api.initializePluginRuntime();
      update({ pluginRuntime });
      return pluginRuntime;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    }
  },
  async refreshPluginRuntime() {
    try {
      const wasReady = snapshot.pluginRuntime?.state === "ready";
      const pluginRuntime = await api.pluginRuntime();
      update({ pluginRuntime });
      if (!wasReady && pluginRuntime.state === "ready") {
        const plugins = await api.plugins();
        update({ plugins });
      }
      return pluginRuntime;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    }
  },
  async cancelPluginRuntimeInitialization() {
    try {
      const pluginRuntime = await api.cancelPluginRuntimeInitialization();
      update({ pluginRuntime });
      return pluginRuntime;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    }
  },
  async refreshPlugins() {
    try {
      update({ plugins: await api.plugins() });
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
    }
  },
  async removePluginConfiguration(pluginId: string) {
    await perform(async () => {
      await api.removePluginConfiguration(pluginId);
      update({ plugins: await api.plugins() });
    });
  },
  async setCursorMode(mode: CursorMode, force = false) {
    update({ cursorBusy: true, error: null });
    try { update({ cursorHarness: await api.setCursorMode(mode, force) }); }
    catch (cause) { update({ error: cause instanceof Error ? cause.message : String(cause) }); }
    finally { update({ cursorBusy: false }); }
  },
  /**
   * 由本应用带着本机代理环境变量启动（或重启）Cursor，返回是否成功。
   *
   * 错误既要进全局 `error` 条，也要回给调用方：按钮那一步在失败时要保持对话框关闭、让用户自己决定重试。
   */
  async launchCursor(restart = true) {
    update({ cursorBusy: true, error: null });
    try {
      update({ cursorHarness: await api.launchCursor(restart) });
      return true;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return false;
    } finally { update({ cursorBusy: false }); }
  },
  async createModels(models: ModelInput[]) {
    update({ cursorBusy: true, error: null });
    try {
      // 变更前先作废在途刷新：否则旧 GET 晚返回会盖掉刚建的模型。
      invalidateRefresh();
      const created = await api.createModels(models);
      // 先把新建结果并进快照，界面不必等刷新完成就能看到变化。
      if (created.length > 0) {
        const byHash = new Map(snapshot.models.map((model) => [model.model_hash, model] as const));
        for (const model of created) byHash.set(model.model_hash, model);
        update({ models: [...byHash.values()].sort((a, b) => a.sort_order - b.sort_order) });
      }
      await appStore.refreshModels();
      return created;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    } finally { update({ cursorBusy: false }); }
  },
  /** 复制模型连同它的凭据：凭据不回传前端，所以由服务端从源模型读回。 */
  async duplicateModel(hash: string, displayName: string) {
    update({ cursorBusy: true, error: null });
    try {
      invalidateRefresh();
      const created = await api.duplicateModel(hash, displayName);
      if (created) {
        const byHash = new Map(snapshot.models.map((model) => [model.model_hash, model] as const));
        byHash.set(created.model_hash, created);
        update({ models: [...byHash.values()].sort((a, b) => a.sort_order - b.sort_order) });
      }
      await appStore.refreshModels();
      return created;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    } finally { update({ cursorBusy: false }); }
  },
  async importV0049Models() {
    update({ cursorBusy: true, error: null });
    try {
      invalidateRefresh();
      const result = await api.importV0049Models();
      await appStore.refreshModels();
      return result;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    } finally { update({ cursorBusy: false }); }
  },
  async updateCursorModel(hash: string, model: ModelInput) {
    update({ cursorBusy: true, error: null });
    try {
      invalidateRefresh();
      const updated = await api.updateModel(hash, model);
      // 立刻反映这一条模型的改动，其余字段交给紧随其后的刷新。
      if (updated) {
        update({ models: snapshot.models.map((item) => item.model_hash === updated.model_hash ? updated : item) });
      }
      await appStore.refreshModels();
      return updated;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    } finally { update({ cursorBusy: false }); }
  },
  async reorderCursorModels(modelHashes: string[]) {
    // 作废在途刷新，避免它晚返回时用旧顺序覆盖这次重排。
    invalidateRefresh();
    const previous = snapshot.models;
    const byHash = new Map(previous.map((model) => [model.model_hash, model]));
    if (modelHashes.length !== previous.length || new Set(modelHashes).size !== previous.length) {
      update({ error: t("模型配置已发生变化，请刷新后重试") });
      return false;
    }
    const reordered: Model[] = [];
    for (const [index, hash] of modelHashes.entries()) {
      const model = byHash.get(hash);
      if (!model) {
        update({ error: t("模型配置已发生变化，请刷新后重试") });
        return false;
      }
      reordered.push({ ...model, sort_order: index + 1 });
    }
    update({ models: reordered, cursorBusy: true, error: null });
    try {
      update({ models: await api.reorderModels(modelHashes) });
      return true;
    } catch (cause) {
      update({
        models: previous,
        error: cause instanceof Error ? cause.message : String(cause),
      });
      return false;
    } finally {
      update({ cursorBusy: false });
    }
  },

  async refreshModels() {
    try {
      update({ models: await api.models(), offline: false });
    } catch (cause) {
      if (cause instanceof ServiceUnreachableError) update({ offline: true });
      else update({ error: cause instanceof Error ? cause.message : String(cause) });
    }
  },

  async refreshCalls() {
    if (callsRefreshing) return;
    callsRefreshing = true;
    try {
      update({ calls: await api.calls(), offline: false });
    } catch (cause) {
      if (cause instanceof ServiceUnreachableError) update({ offline: true });
      else update({ error: cause instanceof Error ? cause.message : String(cause) });
    } finally {
      callsRefreshing = false;
    }
  },

  /** Refresh the overview without pulling every unrelated desktop endpoint. */
  async refreshOverview() {
    try {
      update({ overview: await api.overview(), offline: false });
    } catch (cause) {
      if (cause instanceof ServiceUnreachableError) update({ offline: true });
      else update({ error: cause instanceof Error ? cause.message : String(cause) });
    }
  },

  /** Refresh Devin readiness without pulling every unrelated dashboard endpoint. */
  async refreshDevinStatus() {
    try {
      update({ ...await readDevinStatus(), offline: false });
    } catch (cause) {
      update({ devinHostStatus: null });
      if (cause instanceof ServiceUnreachableError) update({ offline: true });
      else update({ error: cause instanceof Error ? cause.message : String(cause) });
    }
  },

  /** 只读 Antigravity 接入状态，供接入页单独刷新。 */
  async refreshAntigravityStatus() {
    try {
      const antigravityStatus = await api.antigravityStatus();
      update({ antigravityStatus, antigravityError: null, offline: false });
      return antigravityStatus;
    } catch (cause) {
      if (cause instanceof ServiceUnreachableError) update({ offline: true });
      else update({ antigravityError: cause, error: cause instanceof Error ? cause.message : String(cause) });
      return null;
    }
  },
  setAntigravityStatus(antigravityStatus: AntigravityStatus | null) {
    update({ antigravityStatus, antigravityError: null });
  },

  /**
   * 只重读 Cursor 接管状态。
   *
   * 等 CA 装好时每 2 秒问一次，整批 `refresh()` 会顺带把其它接口各拉一遍；等待
   * 期间要看的只有这一个字段，所以给它一条单独的窄通道。
   */
  async refreshCursorHarness() {
    try {
      update({ cursorHarness: await api.cursorHarness() });
    } catch {
      // 轮询失败不写全局 error：下一拍还会再问，弹一条只活两秒的红条反而像出事了。
    }
  },

  async openCallDetails(callId: string) {
    await perform(() => api.openCallDetails(callId));
  },
  async updateDetailed(detailed: boolean) {
    await perform(async () => {
      const saved = await api.setObservability(detailed);
      markSettingsWritten("detailed");
      update({ detailed: saved.detailed });
    });
  },
  /**
   * 开发者模式：只提交这一个字段，服务端在写锁内合并。
   *
   * 原来先 GET 整份桌面设置再整份 PUT：与静默启动、Dock 图标各自保存时会用同一份
   * 旧快照互相撤销，界面却都显示成功。
   */
  async updateDeveloperMode(enabled: boolean) {
    update({ error: null });
    try {
      const saved = await api.setDesktopSettings({ developer_mode: enabled });
      markSettingsWritten("developerMode");
      update({ developerMode: saved.developer_mode });
      return true;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return false;
    }
  },
  async updatePorts(ports: PortSettings) {
    try {
      update({ error: null });
      const saved = await api.setPorts(ports);
      markSettingsWritten("ports");
      update({ ports: saved });
      return true;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return false;
    }
  },
  async updatePricingSettings(modelHash: string, pricing: ModelTokenPricing) {
    const started = new Map(pricingWrites);
    try {
      update({ error: null });
      const saved = await api.setModelPricing(modelHash, pricing);
      commitPricingWrite(modelHash, saved, started);
      return true;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return false;
    }
  },
  async removePricingSettings(modelHash: string) {
    const started = new Map(pricingWrites);
    try {
      update({ error: null });
      const saved = await api.removeModelPricing(modelHash);
      commitPricingWrite(modelHash, saved, started);
      return true;
    } catch (cause) {
      update({ error: cause instanceof Error ? cause.message : String(cause) });
      return false;
    }
  },
  selectTheme(theme: ThemeId) {
    applyTheme(theme);
    update({ theme });
    // 落到服务端（不再写 localStorage：那份值绑在管理端口 origin 上，端口一变就丢）。
    // 写失败要说出来：否则用户下次启动发现主题变回去了，却不知道为什么。
    void saveUiPreferences({ theme }).then((saved) => {
      if (!saved) update({ error: t("主题没能保存到服务端：下次启动会回到默认主题。") });
    });
  },
};

/** 启动时采用服务端记下的主题：只应用，不写回（那是自己写给自己的 PUT）。 */
export function applyThemePreference(theme: ThemeId) {
  applyTheme(theme);
  update({ theme });
}

/**
 * 订阅整个快照。
 *
 * `update()` 一次写入会通知所有订阅者，所以任何一处写入都会让所有**活跃**订阅者重渲染
 * （隐藏的 keep-alive 页面会被 React 19 的 `<Activity mode="hidden">` 卸掉订阅，不受影响）。
 * 只需要一两个字段的组件用下面的 `useAppStoreSelector`，别为了省事订阅整份快照。
 */
export function useAppStore() {
  return useSyncExternalStore(appStore.subscribe, appStore.getSnapshot, appStore.getSnapshot);
}

/**
 * 只订阅快照里的一小块。
 *
 * `useSyncExternalStore` 用 `Object.is` 比较每次读到的值，值没变就不会重渲染——于是
 * 「这次写入动的是别的字段」不再惊动这些组件。**选择器必须返回原始值，或快照里本来就有的
 * 引用**（`snapshot.calls` 这种数组可以，`{calls: snapshot.calls}` 这种新对象不行：
 * 每次调用都是新引用，等于没省，还会让 React 报"getSnapshot 应该被缓存"）。
 */
export function useAppStoreSelector<T>(selector: (snapshot: AppSnapshot) => T): T {
  return useSyncExternalStore(appStore.subscribe, () => selector(appStore.getSnapshot()), () => selector(appStore.getSnapshot()));
}
