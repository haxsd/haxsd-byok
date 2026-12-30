import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  api,
  type CustomSearchProvider,
  type SearchStrategy,
  type WebSearchProvider,
  type WebSearchSettingsView,
  type WebSearchTestResult,
} from "../../shared/api";
import { Button } from "../../shared/ui/Button";
import { ConfirmDialog } from "../../shared/ui/ConfirmDialog";
import { Segmented } from "../../shared/ui/Segmented";
import { Select } from "../../shared/ui/Select";
import { Switch } from "../../shared/ui/Switch";
import { TitledCard } from "../../shared/ui/TitledCard";
import { useMessage } from "../../shared/ui/message";
import { CustomSearchProviderModal, type CustomSearchModalState } from "./CustomSearchProviderModal";
import {
  buildSettingsInput,
  draftFromSaved,
  groupProviders,
  isDraftDirty,
  keyBadgeKey,
  providerDisplayName,
  singleCandidates,
  type ProviderGroup,
  type WebSearchDraft,
} from "./webSearchView";
import styles from "./WebSearchSettingsCard.module.scss";

/**
 * 本机 WebSearch 工具的设置面板。
 *
 * 开关/策略/优先引擎是同一份草稿，按「保存」整份 PUT；每个可填 Key 的行各自有
 * 小输入框和「测试」按钮：测试直接用未保存的 Key 或已保存的 Key 发一次真实最小搜索，
 * 不改变已保存设置。第 4 组「自定义搜索 API」支持弹窗新增/编辑/删除及未保存预览测试。
 *
 * 卡片的所有文案都强调同一件事：这里只控制本机内置搜索；MCP 搜索工具和模型服务商
 * 自带的联网搜索走的是别的路径，不受这里的开关影响。
 */
/**
 * 分组文案表。调用处给出静态的字面量 `t()`，静态本地化扫描器（plugins/static-i18n-plugin.ts）
 * 才能提取词条；`webSearchView.ts` 只负责分组与源文案键。
 */
function groupLabel(group: ProviderGroup): string {
  switch (group) {
    case "general": return t("通用网页搜索");
    case "structured": return t("结构化与垂直来源");
    case "commercial": return t("商业搜索 API");
    case "custom": return t("自定义搜索 API");
  }
}

function groupDescription(group: ProviderGroup): string {
  switch (group) {
    case "general": return t("直接抓取搜索引擎结果页；部分站点会返回人机校验，被跳过时不算失败。");
    case "structured": return t("JSON API 或专门的站点，稳定但只覆盖对应领域（百科、代码、软件包、论文）。");
    case "commercial": return t("需要自备 API Key 的主流商业搜索服务。测试按钮会发起一次真实搜索，按其计费规则可能收费。");
    case "custom": return t("对接任意 JSON REST 搜索接口或自建 SearXNG，支持 GET/POST、自定义认证 Header 与 JSON Pointer 映射。");
  }
}

function keyBadgeLabel(key: string): string {
  switch (key) {
    case "无需 Key": return t("无需 Key");
    case "Key 已保存": return t("Key 已保存");
    case "需要 API Key": return t("需要 API Key");
    case "可匿名使用": return t("可匿名使用");
    default: return key;
  }
}

export function WebSearchSettingsCard({ visible }: { visible: boolean }) {
  const message = useMessage();
  const [saved, setSaved] = useState<WebSearchSettingsView | null>(null);
  const [draft, setDraft] = useState<WebSearchDraft | null>(null);
  const [loadError, setLoadError] = useState(false);
  const [reloadKey, setReloadKey] = useState(0);
  const [saving, setSaving] = useState(false);
  const [busyProvider, setBusyProvider] = useState<string | null>(null);
  const [testing, setTesting] = useState<string | null>(null);
  const [keyInputs, setKeyInputs] = useState<Record<string, string>>({});
  const [testResults, setTestResults] = useState<Record<string, WebSearchTestResult>>({});
  const [modalState, setModalState] = useState<CustomSearchModalState | null>(null);
  const [deletingCustom, setDeletingCustom] = useState<WebSearchProvider | null>(null);
  // `saved` 在 setState 里读不到最新值；用 ref 给草稿覆盖判断用。
  const savedRef = useRef<WebSearchSettingsView | null>(null);

  const load = useCallback(async (signal?: AbortSignal) => {
    setLoadError(false);
    try {
      const value = await api.webSearchSettings(signal);
      if (signal?.aborted) return;
      setSaved(value);
      setDraft(current => {
        // 用户已有未保存草稿时，后台重读不覆盖它（与其它设置卡片一致）。
        if (current && savedRef.current && isDraftDirty(savedRef.current, current)) return current;
        return draftFromSaved(value);
      });
      savedRef.current = value;
    } catch (cause) {
      if (signal?.aborted) return;
      setLoadError(true);
      message.error(cause);
    }
  }, [message]);

  useEffect(() => {
    if (!visible) return;
    const controller = new AbortController();
    void load(controller.signal);
    return () => controller.abort();
  }, [visible, load, reloadKey]);

  const groups = useMemo(() => groupProviders(saved?.providers ?? []), [saved]);
  const candidates = useMemo(() => (saved && draft ? singleCandidates(saved.providers, draft) : []), [saved, draft]);
  const writeBusy = saving || busyProvider !== null;

  const toggle = (id: string, enabled: boolean) => {
    if (writeBusy) return;
    setDraft(current => {
      if (!current) return current;
      const next = new Set(current.enabled);
      if (enabled) next.add(id); else next.delete(id);
      const enabledList = [...next];
      // 关掉当前优先引擎时清空偏好，避免留下指向未启用项的悬空值被服务端拒绝。
      const single = current.single_provider && !enabledList.includes(current.single_provider) ? null : current.single_provider;
      return { ...current, enabled: enabledList, single_provider: single };
    });
  };

  const setAll = (enabled: boolean) => {
    if (writeBusy) return;
    setDraft(current => {
      if (!current || !saved) return current;
      const ids = enabled
        ? saved.providers.filter(p => p.keyless_allowed || p.key_configured).map(p => p.id)
        : [];
      return { ...current, enabled: ids, single_provider: enabled ? current.single_provider : null };
    });
  };

  const save = async () => {
    if (!draft || writeBusy) return;
    setSaving(true);
    try {
      const value = await api.setWebSearchSettings(buildSettingsInput(draft));
      setSaved(value);
      savedRef.current = value;
      setDraft(draftFromSaved(value));
      message(t("Web 搜索设置已保存"));
    } catch (cause) {
      message.error(cause);
    } finally {
      setSaving(false);
    }
  };

  const reset = () => {
    if (!saved || writeBusy) return;
    setDraft(draftFromSaved(saved));
    message(t("已放弃未保存的修改"));
  };

  /** 保存单个提供方的 Key：走整份 PUT，enabled/strategy 用当前草稿（未保存的开关也一并生效）。 */
  const saveKey = async (provider: WebSearchProvider) => {
    const typed = keyInputs[provider.id]?.trim();
    if (!typed || writeBusy) return;
    setBusyProvider(provider.id);
    try {
      const current = draft ?? draftFromSaved(saved!);
      const input = buildSettingsInput({ ...current, keys: { [provider.id]: typed }, clear_keys: [] });
      const value = await api.setWebSearchSettings(input);
      setSaved(value);
      savedRef.current = value;
      setDraft(current => current ? { ...current, keys: {} } : draftFromSaved(value));
      setKeyInputs(current => ({ ...current, [provider.id]: "" }));
      setTestResults(current => { const next = { ...current }; delete next[provider.id]; return next; });
      message(t("已保存 {name} 的 API Key", { name: providerDisplayName(provider) }));
    } catch (cause) {
      message.error(cause);
    } finally {
      setBusyProvider(null);
    }
  };

  const clearKey = async (provider: WebSearchProvider) => {
    if (writeBusy) return;
    setBusyProvider(provider.id);
    try {
      const current = draft ?? draftFromSaved(saved!);
      const clearSingle = current.single_provider === provider.id && !provider.keyless_allowed;
      const input = buildSettingsInput({
        ...current,
        single_provider: clearSingle ? null : current.single_provider,
        keys: {},
        clear_keys: [provider.id],
      });
      const value = await api.setWebSearchSettings(input);
      setSaved(value);
      savedRef.current = value;
      setDraft(prev => prev
        ? {
            ...prev,
            keys: {},
            clear_keys: [],
            single_provider: prev.single_provider === provider.id && !provider.keyless_allowed
              ? null
              : prev.single_provider,
          }
        : draftFromSaved(value));
      setTestResults(current => { const next = { ...current }; delete next[provider.id]; return next; });
      message(t("已清除 {name} 的 API Key", { name: providerDisplayName(provider) }));
    } catch (cause) {
      message.error(cause);
    } finally {
      setBusyProvider(null);
    }
  };

  const test = async (provider: WebSearchProvider) => {
    if (writeBusy || testing !== null) return;
    setTesting(provider.id);
    setTestResults(current => { const next = { ...current }; delete next[provider.id]; return next; });
    try {
      const typed = keyInputs[provider.id]?.trim() || undefined;
      const result = await api.testWebSearchProvider(provider.id, typed);
      setTestResults(current => ({ ...current, [provider.id]: result }));
    } catch (cause) {
      setTestResults(current => ({
        ...current,
        [provider.id]: { ok: false, hits: 0, duration_ms: 0, first_title: null, error: cause instanceof Error ? cause.message : String(cause) },
      }));
    } finally {
      setTesting(null);
    }
  };

  const openEditCustom = (provider: WebSearchProvider) => {
    if (writeBusy || !saved) return;
    const config = saved.custom_providers.find(item => item.id === provider.id);
    if (!config) return;
    setModalState({ kind: "edit", provider, config });
  };

  const saveCustomProvider = async (config: CustomSearchProvider, typedKey: string | undefined): Promise<boolean> => {
    if (!saved || writeBusy) return false;
    setBusyProvider(config.id);
    try {
      const current = draft ?? draftFromSaved(saved);
      const existingCustom = [...saved.custom_providers];
      const editIndex = existingCustom.findIndex(item => item.id === config.id);
      const nextCustom = editIndex >= 0
        ? existingCustom.map((item, index) => (index === editIndex ? config : item))
        : [...existingCustom, config];
      const acceptsKey = config.auth_header.trim().length > 0;
      const hasKey = Boolean(typedKey) || Boolean(saved.providers.find(p => p.id === config.id)?.key_configured);
      const enabledSet = new Set(current.enabled);
      if (editIndex < 0 && (!acceptsKey || hasKey)) {
        enabledSet.add(config.id);
      }
      const single = current.single_provider === config.id && acceptsKey && !hasKey
        ? null
        : current.single_provider;
      const input = buildSettingsInput({
        ...current,
        enabled: [...enabledSet],
        single_provider: single,
        keys: typedKey ? { ...current.keys, [config.id]: typedKey } : current.keys,
        clear_keys: current.clear_keys.filter(id => id !== config.id),
        custom_providers: nextCustom,
      });
      const value = await api.setWebSearchSettings(input);
      setSaved(value);
      savedRef.current = value;
      setDraft(prev => prev
        ? {
            ...prev,
            enabled: [...value.enabled],
            single_provider: value.single_provider,
            keys: typedKey ? {} : prev.keys,
            clear_keys: prev.clear_keys.filter(id => id !== config.id),
          }
        : draftFromSaved(value));
      setKeyInputs(prev => ({ ...prev, [config.id]: "" }));
      setTestResults(prev => { const next = { ...prev }; delete next[config.id]; return next; });
      setModalState(null);
      message(t("自定义搜索源已保存"));
      return true;
    } catch (cause) {
      message.error(cause);
      return false;
    } finally {
      setBusyProvider(null);
    }
  };

  const deleteCustomProvider = async () => {
    const target = deletingCustom;
    if (!target || !saved || writeBusy) return;
    setBusyProvider(target.id);
    try {
      const current = draft ?? draftFromSaved(saved);
      const nextCustom = saved.custom_providers.filter(item => item.id !== target.id);
      const input = buildSettingsInput({
        ...current,
        enabled: current.enabled.filter(id => id !== target.id),
        single_provider: current.single_provider === target.id ? null : current.single_provider,
        keys: {},
        clear_keys: [target.id],
        custom_providers: nextCustom,
      });
      const value = await api.setWebSearchSettings(input);
      setSaved(value);
      savedRef.current = value;
      setDraft(prev => prev
        ? {
            ...prev,
            enabled: prev.enabled.filter(id => id !== target.id),
            single_provider: prev.single_provider === target.id ? null : prev.single_provider,
            clear_keys: prev.clear_keys.filter(id => id !== target.id),
          }
        : draftFromSaved(value));
      setKeyInputs(prev => { const next = { ...prev }; delete next[target.id]; return next; });
      setTestResults(prev => { const next = { ...prev }; delete next[target.id]; return next; });
      setDeletingCustom(null);
      message(t("已删除自定义搜索源 {name}", { name: providerDisplayName(target) }));
    } catch (cause) {
      message.error(cause);
    } finally {
      setBusyProvider(null);
    }
  };

  const dirty = saved !== null && draft !== null && isDraftDirty(saved, draft);
  const action = saved && draft ? (
    <div className={styles.actions}>
      <Button size="small" disabled={writeBusy || !dirty} onClick={reset}>{t("放弃修改")}</Button>
      <Button size="small" variant="primary" disabled={writeBusy || !dirty} onClick={() => void save()}>
        {saving ? t("保存中…") : t("保存")}
      </Button>
    </div>
  ) : undefined;

  return <>
    <TitledCard
      title={t("Web 搜索")}
      description={t("管理本机 WebSearch 工具使用的搜索引擎与 API Key。关闭全部只停用本机内置搜索；客户端提供的 MCP 搜索工具和模型服务商自带的联网搜索不受影响。")}
      action={action}
      actionWhenCollapsed={false}
      collapsible
      storageKey="settings-web-search"
    >
      <div className={styles.content}>
        {loadError && !saved ? <div className={styles.row}>
          <small>{t("读取 Web 搜索设置失败")}</small>
          <Button size="small" onClick={() => setReloadKey(key => key + 1)}>{t("重试")}</Button>
        </div> : saved && draft ? <>
          <div className={styles.strategyRow}>
            <div className={styles.strategyLabel}>
              <strong>{t("搜索策略")}</strong>
              <small>{draft.strategy === "single"
                ? t("只调用一个引擎（单引擎），失败会直接报错，便于判断哪个源可用。")
                : t("同时调用所有已开启且可用的引擎，按多源一致程度合并并排序（多引擎）。")}</small>
            </div>
            <Segmented
              value={draft.strategy}
              ariaLabel={t("搜索策略")}
              disabled={writeBusy}
              options={[
                { value: "multiple" as SearchStrategy, label: t("多引擎") },
                { value: "single" as SearchStrategy, label: t("单引擎") },
              ]}
              onChange={value => {
                if (writeBusy) return;
                setDraft(current => current ? { ...current, strategy: value } : current);
              }}
            />
          </div>

          {draft.strategy === "single" && <div className={styles.strategyRow}>
            <div className={styles.strategyLabel}>
              <strong>{t("优先引擎")}</strong>
              <small>{candidates.length === 0
                ? t("当前没有已开启且可用的引擎。请先启用或填写 Key。")
                : t("只从已开启且可用的引擎里选；未选时按列表顺序取第一个。")}</small>
            </div>
            {candidates.length > 0 && <Select
              ariaLabel={t("优先引擎")}
              value={draft.single_provider ?? ""}
              disabled={writeBusy}
              options={[
                { value: "", label: t("自动（列表第一个可用）") },
                ...candidates.map(candidate => ({ value: candidate.id, label: providerDisplayName(candidate) })),
              ]}
              onChange={value => {
                if (writeBusy) return;
                setDraft(current => current ? { ...current, single_provider: value || null } : current);
              }}
            />}
          </div>}

          <div className={styles.toolbar}>
            <span className={styles.count}>{t("已开启 {enabled} / {total} 个引擎", { enabled: draft.enabled.length, total: saved.providers.length })}</span>
            <div className={styles.toolbarActions}>
              <Button size="small" disabled={writeBusy} onClick={() => setAll(false)}>{t("全部关闭")}</Button>
              <Button size="small" disabled={writeBusy} onClick={() => setAll(true)}>{t("全部开启可用项")}</Button>
            </div>
          </div>
          {draft.enabled.length === 0 && <div className={styles.emptyHint} role="status">
            {t("已关闭全部本机搜索。保存后，WebSearch 工具不会发出任何搜索请求。")}
          </div>}
          {draft.enabled.length > 0 && candidates.length === 0 && <div className={styles.emptyHint} role="alert">
            {t("已开启的引擎都需要 API Key 或当前不可用，保存后搜索会提示缺少可用引擎。")}
          </div>}

          {groups.map(group => {
            const isCustom = group.id === "custom";
            return <section key={group.id} className={styles.group} aria-label={groupLabel(group.id)}>
              <div className={styles.groupHeader}>
                <div className={styles.groupHeading}>
                  <strong>{groupLabel(group.id)}</strong>
                  <small>{groupDescription(group.id)}</small>
                </div>
                {isCustom && <Button
                  size="small"
                  disabled={writeBusy || testing !== null}
                  onClick={() => setModalState({ kind: "create" })}
                >{t("添加自定义 API")}</Button>}
              </div>
              {isCustom && group.providers.length === 0 && <div className={styles.customEmpty}>
                <small>{t("尚未添加自定义搜索 API。可从预设模板快速开始或手动配置。")}</small>
                <div className={styles.toolbarActions}>
                  <Button
                    size="small"
                    disabled={writeBusy || testing !== null}
                    onClick={() => setModalState({ kind: "create", preset: "standard_post" })}
                  >{t("标准 POST 模板")}</Button>
                  <Button
                    size="small"
                    disabled={writeBusy || testing !== null}
                    onClick={() => setModalState({ kind: "create", preset: "searxng" })}
                  >{t("自建 SearXNG 模板")}</Button>
                </div>
              </div>}
              <ul className={styles.rows}>
                {group.providers.map(provider => {
                  const customConfig = isCustom ? saved.custom_providers.find(item => item.id === provider.id) : undefined;
                  const showArea = provider.accepts_key || isCustom;
                  const canTest = !provider.accepts_key || provider.keyless_allowed || provider.key_configured || Boolean((keyInputs[provider.id] ?? "").trim());
                  return <li key={provider.id} className={styles.provider} data-enabled={draft.enabled.includes(provider.id) || undefined}>
                    <div className={styles.providerHead}>
                      <Switch
                        checked={draft.enabled.includes(provider.id)}
                        disabled={writeBusy}
                        label={t("启用 {name}", { name: providerDisplayName(provider) })}
                        onChange={checked => toggle(provider.id, checked)}
                      />
                      <div className={styles.providerTitle}>
                        <strong>{providerDisplayName(provider)}</strong>
                        <small>
                          {isCustom && customConfig
                            ? `${customConfig.method} · ${keyBadgeLabel(keyBadgeKey(provider).text)}`
                            : `${provider.kind === "api" ? "API" : provider.kind === "json" ? t("JSON 接口") : t("网页抓取")} · ${keyBadgeLabel(keyBadgeKey(provider).text)}`}
                        </small>
                        {isCustom && customConfig && <span className={styles.providerUrl} title={customConfig.url}>{customConfig.url}</span>}
                      </div>
                      {showArea && <div className={styles.keyArea}>
                        <div className={styles.keyRow}>
                          {provider.accepts_key && <>
                            <input
                              className={styles.keyInput}
                              type="password"
                              autoComplete="off"
                              aria-label={t("{name} 的 API Key", { name: providerDisplayName(provider) })}
                              placeholder={provider.key_configured ? t("已保存 · 输入新 Key 以替换") : t("输入 API Key")}
                              value={keyInputs[provider.id] ?? ""}
                              disabled={writeBusy || testing !== null}
                              onChange={event => setKeyInputs(current => ({ ...current, [provider.id]: event.target.value }))}
                            />
                            <Button
                              size="small"
                              disabled={writeBusy || testing !== null || !(keyInputs[provider.id] ?? "").trim()}
                              onClick={() => void saveKey(provider)}
                            >{busyProvider === provider.id ? t("保存中…") : t("保存 Key")}</Button>
                            {provider.key_configured && <Button
                              size="small"
                              disabled={writeBusy || testing !== null}
                              onClick={() => void clearKey(provider)}
                            >{t("清除")}</Button>}
                          </>}
                          <Button
                            size="small"
                            disabled={writeBusy || testing !== null || !canTest}
                            onClick={() => void test(provider)}
                          >{testing === provider.id ? t("测试中…") : t("测试")}</Button>
                          {isCustom && <>
                            <Button
                              size="small"
                              disabled={writeBusy || testing !== null}
                              onClick={() => openEditCustom(provider)}
                            >{t("编辑")}</Button>
                            <Button
                              size="small"
                              disabled={writeBusy || testing !== null}
                              onClick={() => setDeletingCustom(provider)}
                            >{t("删除")}</Button>
                          </>}
                        </div>
                        {testResults[provider.id] && <div className={testResults[provider.id].ok ? styles.testOk : styles.testFail} role="status">
                          {testResults[provider.id].ok
                            ? t("可用：{hits} 条结果，耗时 {ms} ms{title}", { hits: testResults[provider.id].hits!, ms: testResults[provider.id].duration_ms!, title: testResults[provider.id].first_title ? t("，首条：{title}", { title: testResults[provider.id].first_title! }) : "" })
                            : t("测试失败：{error}", { error: testResults[provider.id].error ?? t("未知错误") })}
                        </div>}
                        {provider.accepts_key && !provider.key_configured && !provider.keyless_allowed && <small className={styles.keyNote}>{t("保存 Key 后才会生效；未填 Key 时该服务会被跳过。")}</small>}
                      </div>}
                      {!showArea && <div className={styles.noKeyCol} />}
                    </div>
                  </li>;
                })}
              </ul>
            </section>;
          })}

          <p className={styles.footnote}>{t("提示：关闭全部本机引擎后，可在同一会话里改用客户端接入的 MCP 搜索工具，或模型服务商自带的联网搜索（若该服务支持）。单引擎/多引擎策略只影响本机 WebSearch 的引擎选择。")}</p>
          <small className={styles.count}>{t("带 Key 的「测试」会发出一次真实搜索，可能按服务商的计费规则收费；测试不改变已保存的设置。")}</small>
        </> : <small>{t("正在读取 Web 搜索设置…")}</small>}
      </div>
    </TitledCard>

    {modalState && <CustomSearchProviderModal
      state={modalState}
      existingIds={saved?.custom_providers.map(item => item.id) ?? []}
      onClose={() => setModalState(null)}
      onSave={saveCustomProvider}
    />}

    <ConfirmDialog
      open={deletingCustom !== null}
      destructive
      title={t("删除自定义搜索 API")}
      busy={busyProvider !== null}
      cancelLabel={t("取消")}
      confirmLabel={t("删除")}
      onCancel={() => setDeletingCustom(null)}
      onConfirm={() => void deleteCustomProvider()}
    >
      {deletingCustom && <span>{t("确认删除「{name}」？其已保存的 API Key 也会一并清除。", { name: providerDisplayName(deletingCustom) })}</span>}
    </ConfirmDialog>
  </>;
}
