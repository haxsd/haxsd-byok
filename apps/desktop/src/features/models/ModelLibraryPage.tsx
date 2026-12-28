import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate, useSearchParams } from "react-router-dom";
import { api, configuredPluginModels, type Model, type ModelInput } from "../../shared/api";
import { clientErrorText } from "../harness/harnessErrorText";
import { CursorModelCards, cursorModelGroups, type CursorModelGroup, type CursorModelGrouping } from "./CursorModelCards";
import { CursorModelEditor, emptyCursorModelDraft, type CursorModelDraft, type ModelDraftErrorField, type ModelDraftErrors } from "./CursorModelEditor";
import { CursorModelTestResult, type CursorModelTestState } from "./CursorModelTestResult";
import { ModelCapabilityProbeModal, type CapabilityProbeState } from "./ModelCapabilityProbeModal";
import { classifyModelTestFailure } from "./modelTestOutcome";
import { LegacyModelImport } from "./LegacyModelImport";
import { modelLibraryFacts } from "./modelLibraryFacts";
import { ModelDiscoveryPicker } from "./ModelDiscoveryPicker";
import { bulkModelInputs, discoveryCandidates, existingDiscoveryIds } from "./modelBulkAdd";
import { inferModelFamily, modelFamilyLabel } from "../../shared/utils/modelFamily";
import { modelPresets, presetEndpoint, trimTrailingSlash } from "../../shared/utils/modelPresets";
import styles from "./CursorSettings.module.scss";
import { PageContent } from "../../shell/layout/PageContent";
import { PageActions } from "../../shell/PageActions";
import { Card } from "../../shared/ui/Card";
import { ActionMenu } from "../../shared/ui/ActionMenu";
import { ConfirmDialog } from "../../shared/ui/ConfirmDialog";
import { EmptyState } from "../../shared/ui/EmptyState";
import { FormField, SecretTextInput, TextInput } from "../../shared/ui/FormControls";
import controls from "../../shared/ui/Controls.module.scss";
import { Icon } from "../../shared/ui/Icon";
import { Modal } from "../../shared/ui/Modal";
import { PageTitle } from "../../shared/ui/PageTitle";
import { SearchInput } from "../../shared/ui/SearchInput";
import { Segmented } from "../../shared/ui/Segmented";
import { ServiceOfflineState } from "../../shared/ui/ServiceOfflineState";
import { addIcon, playIcon, providerIcon } from "../../shared/ui/icons";
import { useMessage } from "../../shared/ui/message";
import { appStore, useAppStore } from "../../shared/store/appStore";
import { runBatchedWrites } from "../../shared/utils/batchWrite";
import { runModelTestBatch } from "./batchTestRunner";
import toolbar from "../../shared/ui/Toolbar.module.scss";

function discoverErrorText(cause: unknown): string {
  const text = cause instanceof Error ? cause.message : String(cause ?? "");
  if (/401|403|unauthori[sz]ed|invalid api key/i.test(text)) {
    return t("鉴权失败（401/403），请检查 API Key 是否正确或与当前套餐匹配。");
  }
  if (/\b404\b/.test(text)) {
    return t("该服务商不支持自动拉取模型列表（404），请直接手动输入模型名称。");
  }
  if (/http error|error sending request|timed out|dns|connection refused|\b50[024]\b/i.test(text)) {
    return t("连接模型服务失败，请检查服务器地址、网络或出网代理设置。");
  }
  return clientErrorText(cause);
}

/**
 * The model library every harness draws from.
 *
 * It deliberately sits outside the Cursor takeover gate: a model is a shared
 * resource, so adding, editing or testing one must not require a trusted CA or an
 * active takeover. Cursor and Devin are parallel modules that meet here and in
 * the call statistics, nowhere else.
 */
export function ModelLibraryPage() {
  const { models, cursorBusy, plugins, offline, claudeStatus } = useAppStore();
  const navigate = useNavigate();
  const message = useMessage();
  const [draft, setDraft] = useState<CursorModelDraft | null>(null);
  const [editing, setEditing] = useState<Model | null>(null);
  const [fieldErrors, setFieldErrors] = useState<ModelDraftErrors>({});
  const [forceAdvancedOpenKey, setForceAdvancedOpenKey] = useState(0);
  const [modelOptions, setModelOptions] = useState<string[]>([]);
  const [discoveryModels, setDiscoveryModels] = useState<string[]>([]);
  const [discovering, setDiscovering] = useState(false);
  const [bulkAdding, setBulkAdding] = useState(false);
  const [deleting, setDeleting] = useState<Model | null>(null);
  const [testingModelHashes, setTestingModelHashes] = useState<Set<string>>(() => new Set());
  const [modelTestResults, setModelTestResults] = useState<Map<string, CursorModelTestState>>(() => new Map());
  const [savingAndTesting, setSavingAndTesting] = useState(false);
  const [batchTesting, setBatchTesting] = useState(false);
  const [batchProgress, setBatchProgress] = useState<{ done: number; total: number } | null>(null);
  const [grouping, setGrouping] = useState<CursorModelGrouping>("flat");
  const [searchParams, setSearchParams] = useSearchParams();
  const querySearch = searchParams.get("q") ?? "";
  const [search, setSearch] = useState(querySearch);
  const updateSearch = useCallback((next: string) => {
    setSearch(next);
    if (searchParams.has("q")) {
      const params = new URLSearchParams(searchParams);
      params.delete("q");
      setSearchParams(params, { replace: true });
    }
  }, [searchParams, setSearchParams]);
  const [settingsGroup, setSettingsGroup] = useState<CursorModelGroup | null>(null);
  const [groupNameDraft, setGroupNameDraft] = useState("");
  const [groupBaseUrlDraft, setGroupBaseUrlDraft] = useState("");
  const [groupApiKeyDraft, setGroupApiKeyDraft] = useState("");
  const [groupSettingsBusy, setGroupSettingsBusy] = useState(false);
  const [probeTarget, setProbeTarget] = useState<{ model_hash: string; display_name: string } | null>(null);
  const [probeState, setProbeState] = useState<CapabilityProbeState>({ status: "loading" });
  const activeProbe = useRef<{ modelHash: string; testId: string; controller: AbortController } | null>(null);
  const activeModelTests = useRef(new Map<string, { testId: string; controller: AbortController; cancelling: boolean }>());
  /** 正在跑的批量测试：取消时先置 `cancelled`，worker 据此不再派发新目标。 */
  const batchRun = useRef<{ cancelled: boolean } | null>(null);

  const pluginModels = configuredPluginModels(plugins);
  const hasLibraryItems = models.length > 0 || pluginModels.length > 0;
  /** 同一个 hash 只留一次:插件模型与会话模型共用一个列表,重复目标会把真实调用翻倍。 */
  const testTargets = (() => {
    const seen = new Set<string>();
    const targets: Array<{ model_hash: string; display_name: string }> = [];
    for (const model of models) {
      if (seen.has(model.model_hash)) continue;
      seen.add(model.model_hash);
      targets.push({ model_hash: model.model_hash, display_name: model.display_name });
    }
    for (const model of pluginModels) {
      if (seen.has(model.id)) continue;
      seen.add(model.id);
      targets.push({ model_hash: model.id, display_name: model.displayName });
    }
    return targets;
  })();
  const providerGroups = cursorModelGroups(models, "provider");
  const typeGroups = cursorModelGroups(models, "type");
  const canGroupByProvider = providerGroups.length > 1;
  const canGroupByType = typeGroups.length > 1;

  /** 搜索只作用于展示；拖拽排序依然按完整列表提交，所以筛选时关掉拖拽。 */
  const query = search.trim().toLowerCase();
  const visibleModels = useMemo(() => query
    ? models.filter((model) => [model.display_name, model.model_id, model.base_url, model.group_name ?? "", model.model_family, modelFamilyLabel(model.model_family)]
      .some((field) => String(field ?? "").toLowerCase().includes(query)))
    : models, [models, query]);
  const visiblePluginModels = useMemo(() => query
    ? pluginModels.filter((model) => [model.displayName, model.modelId, model.providerId]
      .some((field) => String(field ?? "").toLowerCase().includes(query)))
    : pluginModels, [pluginModels, query]);

  const testedOk = [...modelTestResults.values()].filter((state) => state.status === "success").length;
  const testedFailed = [...modelTestResults.values()].filter((state) => state.status === "error").length;
  const facts = modelLibraryFacts({
    modelCount: models.length,
    providerCount: providerGroups.length,
    pluginModelCount: pluginModels.length,
    testedOk,
    testedFailed,
  });

  useEffect(() => {
    setSearch(querySearch);
  }, [querySearch]);

  useEffect(() => {
    if ((grouping === "provider" && !canGroupByProvider) || (grouping === "type" && !canGroupByType)) {
      setGrouping("flat");
    }
  }, [canGroupByProvider, canGroupByType, grouping]);

  useEffect(() => () => {
    const active = activeProbe.current;
    if (active) {
      active.controller.abort();
      void api.cancelModelTest(active.modelHash, active.testId).catch((cause) => { console.warn("failed to cancel model probe", cause); });
      activeProbe.current = null;
    }
  }, []);

  const openNew = () => {
    const next = emptyCursorModelDraft();
    next.model.sort_order = models.length + 1;
    setEditing(null);
    setFieldErrors({});
    setForceAdvancedOpenKey(0);
    setModelOptions([]);
    setDiscoveryModels([]);
    message.clear();
    setDraft(next);
  };
  const openEdit = (model: Model) => {
    setEditing(model);
    setFieldErrors({});
    setForceAdvancedOpenKey(0);
    setModelOptions([model.model_id]);
    setDiscoveryModels([]);
    message.clear();
    setDraft({
      providerId: `builtin/${model.type}`,
      familySource: model.model_family === inferModelFamily(model.model_id, model.base_url) ? "auto" : "manual",
      model: modelInput(model),
      openAIExtraParamsText: JSON.stringify(model.openai_extra_params, null, 2),
      customHeadersText: JSON.stringify(model.custom_headers, null, 2),
      anthropicExtraParamsText: JSON.stringify(model.anthropic_extra_params, null, 2),
    });
  };
  const discover = async (): Promise<"single" | "multiple" | false> => {
    if (!draft) return false;
    setDiscovering(true);
    try {
      const custom_headers = parseHeaders(draft.customHeadersText);
      const api_key = draft.model.api_key.trim();
      const result = await api.discoverModels({
        type: draft.model.type,
        base_url: draft.model.base_url.trim(),
        api_key,
        // 编辑已有模型时表单不回填明文 key：留空即让服务端用已保存的那一份。
        model_hash: api_key ? undefined : editing?.model_hash,
        custom_headers_enabled: draft.model.custom_headers_enabled,
        custom_headers,
      });
      const candidates = discoveryCandidates(result.models);
      setModelOptions(candidates);
      if (editing) {
        setDiscoveryModels([]);
        return "single";
      }
      if (candidates.length === 1) {
        const onlyId = candidates[0];
        setDraft((current) => current ? {
          ...current,
          model: {
            ...current.model,
            model_id: onlyId,
            model_family: current.familySource !== "manual"
              ? inferModelFamily(onlyId, current.model.base_url)
              : current.model.model_family,
            display_name: current.model.display_name.trim() || onlyId,
          },
        } : current);
        setDiscoveryModels([]);
        return "single";
      }
      if (candidates.length > 1) {
        setDiscoveryModels(candidates);
        return "multiple";
      }
      message(t("没有发现可添加的模型"));
      return false;
    } catch (cause) {
      message.error(discoverErrorText(cause));
      return false;
    } finally {
      setDiscovering(false);
    }
  };
  const clearFieldError = useCallback((field: ModelDraftErrorField) => {
    setFieldErrors((current) => {
      if (!current[field]) return current;
      const next = { ...current };
      delete next[field];
      return next;
    });
  }, []);
  const focusInvalidField = (field: ModelDraftErrorField) => {
    window.requestAnimationFrame(() => {
      const container = document.getElementById("model-editor-modal");
      const target = container?.querySelector<HTMLElement>(`[data-field="${field}"]`);
      const focusable = target?.matches("input,button,select,textarea")
        ? target
        : target?.querySelector<HTMLElement>("input,button,select,textarea");
      (focusable ?? target)?.scrollIntoView({ block: "nearest" });
      (focusable ?? target)?.focus();
    });
  };
  const persist = async (): Promise<Model | null> => {
    if (!draft) return null;
    const validation = validateModelDraft(draft, editing !== null);
    if (validation.firstField) {
      setFieldErrors(validation.errors);
      if (validation.hasAdvancedError) setForceAdvancedOpenKey((key) => key + 1);
      focusInvalidField(validation.firstField);
      return null;
    }
    setFieldErrors({});
    const input = draftInput(draft, editing !== null);
    if (editing) return appStore.updateCursorModel(editing.model_hash, input);
    return (await appStore.createModels([input]))?.[0] ?? null;
  };
  const addDiscoveredModels = async (modelIds: string[]) => {
    if (!draft || modelIds.length === 0) return;
    if (modelIds.length === 1) {
      const picked = modelIds[0];
      setDraft((current) => current ? {
        ...current,
        model: {
          ...current.model,
          model_id: picked,
          model_family: current.familySource !== "manual"
            ? inferModelFamily(picked, current.model.base_url)
            : current.model.model_family,
          display_name: current.model.display_name.trim() || picked,
        },
      } : current);
      setDiscoveryModels([]);
      return;
    }
    setBulkAdding(true);
    try {
      const base = draftProviderInput(draft, false);
      const alreadyConfigured = existingDiscoveryIds(models, base);
      const selected = modelIds.filter((modelId) => !alreadyConfigured.has(modelId));
      if (selected.length === 0) {
        message.error(t("所选模型都已存在"));
        return;
      }
      const created = await appStore.createModels(bulkModelInputs(
        base,
        selected,
        draft.model.sort_order || models.length + 1,
        modelProviderLabel(draft),
        draft.familySource,
      ));
      if (!created) {
        const error = appStore.getSnapshot().error;
        if (error) message.error(error);
        return;
      }
      message(t("已添加 {count} 个模型", { count: created.length }));
      setDraft(null);
      setEditing(null);
      setDiscoveryModels([]);
    } catch (cause) {
      message.error(cause);
    } finally {
      setBulkAdding(false);
    }
  };
  const save = async () => {
    try {
      const wasEditing = editing !== null;
      if (await persist()) {
        setDraft(null);
        setEditing(null);
        setFieldErrors({});
        setDiscoveryModels([]);
        message(wasEditing ? t("模型已保存") : t("模型已添加"));
      }
    } catch (cause) {
      message.error(cause);
    }
  };
  const cancelModelTest = async (modelHash: string) => {
    const active = activeModelTests.current.get(modelHash);
    if (!active || active.cancelling) return;
    active.cancelling = true;
    active.controller.abort();
    try {
      await api.cancelModelTest(modelHash, active.testId);
    } catch (cause) {
      message.error(t("取消测试失败：{error}", { error: errorText(cause) }));
    }
  };
  const cancelAllModelTests = async () => {
    // 先停派发再 abort：worker 每轮派发前会检查这个标志，否则取消只中断在跑的几条，
    // 剩下的模型会被继续一条条发出去——"取消全部"停不住，还在烧真实上游调用。
    if (batchRun.current) batchRun.current.cancelled = true;
    await Promise.all([...activeModelTests.current.keys()].map((modelHash) => cancelModelTest(modelHash)));
  };
  const testModel = async (model: { model_hash: string; display_name: string }, notify = true): Promise<"success" | "failure" | "cancelled"> => {
    if (activeModelTests.current.has(model.model_hash)) {
      await cancelModelTest(model.model_hash);
      return "cancelled";
    }
    const active = { testId: crypto.randomUUID(), controller: new AbortController(), cancelling: false };
    activeModelTests.current.set(model.model_hash, active);
    setTestingModelHashes((current) => new Set(current).add(model.model_hash));
    try {
      const result = await api.testModel(model.model_hash, active.testId, active.controller.signal);
      setModelTestResults((current) => new Map(current).set(model.model_hash, { status: "success", result }));
      if (notify) message(t("模型 {model} 连通性测试成功（{duration} ms）", { model: model.display_name, duration: result.duration_ms }));
      return "success";
    } catch (cause) {
      if (active.cancelling || active.controller.signal.aborted) {
        setModelTestResults((current) => new Map(current).set(model.model_hash, { status: "cancelled" }));
        return "cancelled";
      }
      // 服务端超时后会立刻收尾并把它算作取消（11/P3-2）：界面上说"已取消"，超时上限进详情。
      const end = classifyModelTestFailure(
        cause,
        (failure) => model.model_hash.startsWith("plugin:") ? clientErrorText(failure) : errorText(failure),
      );
      if (end.status === "cancelled") {
        setModelTestResults((current) => new Map(current).set(model.model_hash, { status: "cancelled", reason: end.reason }));
        if (notify) message(t("连通性测试已取消：{reason}", { reason: end.reason ?? t("测试已取消") }), { duration: 5000 });
        return "cancelled";
      }
      const error = end.reason;
      setModelTestResults((current) => new Map(current).set(model.model_hash, { status: "error", error }));
      if (notify) message.error(t("连通性测试失败：{error}", { error }), { duration: 5000 });
      return "failure";
    } finally {
      if (activeModelTests.current.get(model.model_hash) === active) activeModelTests.current.delete(model.model_hash);
      setTestingModelHashes((current) => {
        const next = new Set(current);
        next.delete(model.model_hash);
        return next;
      });
    }
  };
  const runProbe = async (target: { model_hash: string; display_name: string }) => {
    const previous = activeProbe.current;
    if (previous) {
      previous.controller.abort();
      void api.cancelModelTest(previous.modelHash, previous.testId).catch((cause) => { console.warn("failed to cancel previous model probe", cause); });
    }
    const active = { modelHash: target.model_hash, testId: crypto.randomUUID(), controller: new AbortController() };
    activeProbe.current = active;
    setProbeState({ status: "loading" });
    try {
      const result = await api.probeModel(target.model_hash, active.testId, active.controller.signal);
      if (activeProbe.current !== active) return;
      setProbeState({ status: "success", result });
    } catch (cause) {
      if (activeProbe.current !== active) return;
      const text = errorText(cause);
      const lower = text.toLowerCase();
      if (
        active.controller.signal.aborted
        || lower.includes("run was cancelled")
        || lower.includes("byok-cancelled")
        || lower.includes("model capability probe timed out")
        || lower.includes("capability probe timed out")
      ) {
        setProbeState({ status: "cancelled" });
        return;
      }
      setProbeState({ status: "error", error: text });
    } finally {
      if (activeProbe.current === active) activeProbe.current = null;
    }
  };
  const openProbe = (model: Model) => {
    const target = { model_hash: model.model_hash, display_name: model.display_name };
    setProbeTarget(target);
    void runProbe(target);
  };
  const cancelProbe = () => {
    const active = activeProbe.current;
    if (!active) return;
    activeProbe.current = null;
    active.controller.abort();
    setProbeState({ status: "cancelled" });
    void api.cancelModelTest(active.modelHash, active.testId).catch((cause) => { console.warn("failed to cancel model probe", cause); });
  };
  const closeProbe = () => {
    const active = activeProbe.current;
    if (active) {
      activeProbe.current = null;
      active.controller.abort();
      void api.cancelModelTest(active.modelHash, active.testId).catch((cause) => { console.warn("failed to cancel model probe", cause); });
    }
    setProbeTarget(null);
  };

  const saveAndTest = async () => {
    setSavingAndTesting(true);
    let saved: Model | null = null;
    try {
      saved = await persist();
    } catch (cause) {
      message.error(cause);
    } finally {
      setSavingAndTesting(false);
    }
    if (!saved) return;
    setEditing(saved);
    await testModel(saved);
    await appStore.refreshModels();
  };
  const testAllModels = async () => {
    if (!testTargets.length || batchTesting) return;
    setBatchTesting(true);
    setBatchProgress({ done: 0, total: testTargets.length });
    const controls = { cancelled: false };
    batchRun.current = controls;
    try {
      const { results, skipped } = await runModelTestBatch({
        targets: testTargets,
        cancelled: () => controls.cancelled,
        run: (target) => testModel(target, false),
        onProgress: (done, total) => setBatchProgress({ done, total }),
      });
      // 取消后来不及开始的目标也标成已取消：不然它们永远停在"未测试"，用户无从知道这批已取消。
      if (skipped.length) {
        setModelTestResults((current) => {
          const next = new Map(current);
          for (const target of skipped) next.set(target.model_hash, { status: "cancelled" });
          return next;
        });
      }
      const successful = results.filter((result) => result === "success").length;
      const failed = results.filter((result) => result === "failure").length;
      const cancelled = results.filter((result) => result === "cancelled").length + skipped.length;
      const summaryText = cancelled > 0
        ? t("连通性测试已取消：成功 {successful}，失败 {failed}，未开始 {skipped}", { successful, failed, skipped: skipped.length })
        : failed === 0
          ? t("全部 {count} 个模型连通性测试成功", { count: testTargets.length })
          : t("连通性测试完成：成功 {successful}，失败 {failed}", { successful, failed });
      if (failed > 0) message.error(summaryText, { duration: 5000 });
      else message(summaryText, { duration: cancelled > 0 ? 5000 : 2400 });
    } finally {
      batchRun.current = null;
      setBatchTesting(false);
      setBatchProgress(null);
    }
  };
  const duplicateModel = async (model: Model) => {
    const names = new Set(models.map((item) => item.display_name));
    const baseName = t("{name} 副本", { name: model.display_name });
    let displayName = baseName;
    let suffix = 2;
    while (names.has(displayName)) {
      displayName = `${baseName} ${suffix}`;
      suffix += 1;
    }
    if (await appStore.duplicateModel(model.model_hash, displayName)) message(t("模型已复制"));
  };
  const openGroupSettings = (group: CursorModelGroup) => {
    setGroupNameDraft(group.models.find((model) => model.group_name?.trim())?.group_name?.trim() ?? "");
    setGroupBaseUrlDraft(sharedValue(group.models.map((model) => model.base_url)) ?? "");
    // 凭据不回传前端：这一栏永远从空白开始，留空即保持各模型现有配置。
    setGroupApiKeyDraft("");
    setSettingsGroup(group);
  };
  const saveGroupSettings = async () => {
    if (!settingsGroup) return;
    const group_name = groupNameDraft.trim() || null;
    const base_url = groupBaseUrlDraft.trim();
    const api_key = groupApiKeyDraft.trim();
    // 三处都没改的模型不提交；凭据留空表示不修改，不能拿它和明文比。
    const targets = settingsGroup.models.filter((model) => {
      const input: ModelInput = {
        ...modelInput(model),
        group_name,
        ...(base_url ? { base_url } : {}),
        ...(api_key ? { api_key } : {}),
      };
      return input.group_name !== (model.group_name ?? null) || input.base_url !== model.base_url || Boolean(api_key);
    });
    setGroupSettingsBusy(true);
    try {
      // 逐条 PUT 改成有限并发 + 全部尝试：串行时 N 个模型要一个个等，中间一条失败还会把
      // 后面的全丢掉，界面只弹一条通用错误。失败项要带名字报出来，成功的项照常生效。
      const failures = await runBatchedWrites(targets, (model) => api.updateModel(model.model_hash, {
        ...modelInput(model),
        group_name,
        ...(base_url ? { base_url } : {}),
        ...(api_key ? { api_key } : {}),
      }));
      await appStore.refresh();
      if (failures.length > 0) {
        message.error(t("已保存 {saved} 个模型，{failed} 个失败：{models}", {
          saved: targets.length - failures.length,
          failed: failures.length,
          models: failures.map((failure) => failure.item.display_name).join("、"),
        }), { duration: 8_000 });
        return;
      }
      message(t("分组设置已保存"));
      setSettingsGroup(null);
    } catch (cause) {
      message.error(cause);
    } finally {
      setGroupSettingsBusy(false);
    }
  };
  const reorderModels = useCallback(async (modelHashes: string[]) => {
    if (!await appStore.reorderCursorModels(modelHashes)) {
      // 失败原因已写入 appStore.error 并由 AppLayout 统一提示，仅在无全局错误时兜底。
      if (!appStore.getSnapshot().error) message.error(t("排序失败"));
    }
  }, [message]);

  const confirmDeleteModel = async () => {
    if (!deleting) return;
    const deletedHash = deleting.model_hash;
    setDeleting(null);
    if (activeModelTests.current.has(deletedHash)) {
      await cancelModelTest(deletedHash);
    }
    setModelTestResults((current) => {
      if (!current.has(deletedHash)) return current;
      const next = new Map(current);
      next.delete(deletedHash);
      return next;
    });
    await appStore.deleteModel(deletedHash);
    if (appStore.getSnapshot().error === null) message(t("模型已删除"));
  };

  const estimatedListViewport = grouping === "flat" ? Math.ceil(models.length / 3) * 210 + 260 : 420;

  // 旧版模型配置的导入入口只有一个实例：页面动作区按钮和确认对话框都来自它。
  // 模型库已经装了模型时这条入口同样可用——旧配置里常有几个只在旧版里存在的地址。
  return <LegacyModelImport>{({ busy: importingLegacyModels, previewing, open }) => {
    const list = offline && models.length === 0
      ? <ServiceOfflineState />
      : query && visibleModels.length === 0 && visiblePluginModels.length === 0
      ? <EmptyState
        icon={providerIcon}
        title={t("没有匹配的模型")}
        description={t("换个关键词，或清除搜索框。")}
        actions={<button type="button" className={controls.secondary} onClick={() => updateSearch("")}>{t("清除筛选")}</button>}
      />
      : models.length === 0 && pluginModels.length === 0
        ? <EmptyState
          icon={providerIcon}
          title={t("模型库还是空的")}
          description={t("添加一个模型后，Grok Build、Devin、Codex 和 Claude 都能用它；也可以从本机旧版配置里导入。")}
          steps={[
            { title: t("填服务器地址与 API Key"), detail: t("任何 OpenAI 兼容或 Anthropic 兼容的接口都可以。") },
            { title: t("点「获取模型」拉取模型 ID"), detail: t("也可以手动填写模型 ID。") },
            { title: t("保存并测试连通性"), detail: t("测试通过后，模型立刻可以给所有接入模块使用。") },
          ]}
          actions={<>
            <button type="button" className={controls.primary} disabled={cursorBusy || importingLegacyModels} onClick={openNew}>{t("添加模型")}</button>
            <button type="button" className={controls.secondary} onClick={() => void navigate("/tutorial")}>{t("先看使用教程")}</button>
          </>}
        />
        : <CursorModelCards
          models={visibleModels}
          pluginModels={visiblePluginModels}
          grouping={grouping}
          disabled={cursorBusy || importingLegacyModels}
          allowReorder={query === ""}
          searchActive={query !== ""}
          testingModelHashes={testingModelHashes}
          testResults={modelTestResults}
          onTest={(model) => void testModel(model)}
          onProbe={openProbe}
          onEdit={openEdit}
          onDuplicate={(model) => void duplicateModel(model)}
          onDelete={setDeleting}
          onTestPluginModel={(model) => void testModel({ model_hash: model.id, display_name: model.displayName })}
          onPluginSettings={() => void navigate("/plugins")}
          onReorder={reorderModels}
          onGroupSettings={openGroupSettings}
        />;

    const content = <div className={styles.page}>
      {hasLibraryItems && <Card className={styles.libraryToolbar}>
        {facts.length > 0 && <div className={styles.libraryFacts}>
          <div className={`${toolbar.facts} ${styles.facts}`}>
            {facts.map((kind) => kind === "models"
              ? <Fact key={kind} label={t("模型")} value={String(models.length)} />
              : kind === "providers"
                ? <Fact key={kind} label={t("供应商")} value={String(providerGroups.length)} />
                : kind === "pluginModels"
                  ? <Fact key={kind} label={t("插件模型")} value={String(pluginModels.length)} />
                  : kind === "testsPassed"
                    ? <Fact key={kind} label={t("测试通过")} value={String(testedOk)} tone={testedOk > 0 ? "ok" : "none"} />
                    : <Fact key={kind} label={t("测试失败")} value={String(testedFailed)} tone={testedFailed > 0 ? "bad" : "none"} />)}
          </div>
        </div>}
        <div className={styles.modelToolbar}>
          <SearchInput
            className={styles.modelSearch}
            value={search}
            onValueChange={updateSearch}
            ariaLabel={t("搜索模型")}
            placeholder={t("搜模型名称、ID 或地址…")}
          />
          {(canGroupByProvider || canGroupByType) && <Segmented
            ariaLabel={t("模型分组方式")}
            value={grouping}
            options={[
              { value: "flat", label: t("默认平铺") },
              ...(canGroupByProvider ? [{ value: "provider" as CursorModelGrouping, label: t("按供应商") }] : []),
              ...(canGroupByType ? [{ value: "type" as CursorModelGrouping, label: t("按类型") }] : []),
            ]}
            onChange={setGrouping}
          />}
          <span className={toolbar.spacer} />
          <button
            type="button"
            className={styles.batchTest}
            disabled={cursorBusy || testTargets.length === 0 || (!batchTesting && testingModelHashes.size > 0)}
            onClick={() => void (batchTesting ? cancelAllModelTests() : testAllModels())}
          >
            <Icon icon={playIcon} size="1.05em" />
            {batchTesting
              ? (batchProgress
                ? t("取消全部测试（{done}/{total}）", { done: batchProgress.done, total: batchProgress.total })
                : t("取消全部测试"))
              : t("一键测试")}
          </button>
          <ActionMenu
            label={t("更多操作")}
            disabled={cursorBusy || importingLegacyModels}
            items={[{
              id: "import-legacy",
              label: previewing ? t("读取中…") : t("导入旧版配置"),
              disabled: importingLegacyModels,
              onSelect: open,
            }]}
          />
        </div>
      </Card>}
      {list}
    </div>;

    return <>
      <PageActions>
        {!hasLibraryItems && <button type="button" className={styles.importLegacy} disabled={cursorBusy || importingLegacyModels} onClick={open}>
          {previewing ? t("读取中…") : t("导入旧版配置")}
        </button>}
        <button type="button" className={styles.addModel} disabled={cursorBusy} onClick={openNew}>
          <Icon icon={addIcon} size="1.05em" />{t("添加模型")}
        </button>
      </PageActions>
      <PageContent
        title={<PageTitle
          title={t("模型库")}
          meta={t("接入模块共用同一份模型配置")}
        />}
        sections={[{ key: "model-library", estimatedHeight: Math.max(360, estimatedListViewport), content }]}
      />
      <Modal id="model-editor-modal" open={draft !== null} title={editing ? t("编辑模型") : t("添加模型")} banner={draft && (editorTesting(editing, testingModelHashes) || (editing && modelTestResults.get(editing.model_hash))) ? <CursorModelTestResult state={editing ? modelTestResults.get(editing.model_hash) : undefined} testing={editorTesting(editing, testingModelHashes)} /> : undefined} busy={cursorBusy || savingAndTesting || bulkAdding} onClose={() => { if (editing && editorTesting(editing, testingModelHashes)) void cancelModelTest(editing.model_hash); setDraft(null); setEditing(null); setFieldErrors({}); setDiscoveryModels([]); message.clear(); }} onSubmit={() => void save()} submitLabel={t("保存")} submitDisabled={discoveryModels.length > 1} secondaryAction={<button type="button" className={controls.secondary} disabled={cursorBusy || savingAndTesting || bulkAdding || discoveryModels.length > 1} onClick={() => void (editing && editorTesting(editing, testingModelHashes) ? cancelModelTest(editing.model_hash) : saveAndTest())}>{savingAndTesting ? t("处理中…") : editing && editorTesting(editing, testingModelHashes) ? t("取消测试") : t("保存并测试")}</button>}>
        {draft && <CursorModelEditor key={editing?.model_hash ?? "new"} draft={draft} modelOptions={modelOptions} discovering={discovering} hasStoredKey={editing !== null} errors={fieldErrors} forceAdvancedOpenKey={forceAdvancedOpenKey} onChange={(next) => { setDraft(next); setDiscoveryModels([]); }} onClearError={clearFieldError} onDiscover={discover} />}
        {draft && !editing && discoveryModels.length > 1 && <ModelDiscoveryPicker
          models={discoveryModels}
          existing={existingDiscoveryIds(models, draft.model)}
          busy={bulkAdding || cursorBusy}
          onClose={() => setDiscoveryModels([])}
          onConfirm={(modelIds) => void addDiscoveredModels(modelIds)}
        />}
      </Modal>
      <Modal open={settingsGroup !== null} title={t("分组设置")} busy={groupSettingsBusy || cursorBusy} onClose={() => setSettingsGroup(null)} onSubmit={() => void saveGroupSettings()} submitLabel={t("保存")}>
        {settingsGroup && <div className={styles.editor}>
          <FormField label={t("分组名称")} hint={t("应用于该分组下的全部模型，并作为模型选择器中的徽章标签；清空则恢复显示服务器域名。")}>
            <TextInput placeholder={settingsGroup.key} value={groupNameDraft} onChange={(event) => setGroupNameDraft(event.target.value)} />
          </FormField>
          <FormField label={t("服务器地址")} hint={t("修改后应用于该分组下的全部模型；留空保持各模型现有配置不变。")}>
            <TextInput placeholder={t("留空保持不变")} value={groupBaseUrlDraft} onChange={(event) => setGroupBaseUrlDraft(event.target.value)} />
          </FormField>
          <FormField label="API Key" hint={t("修改后应用于该分组下的全部模型；留空保持各模型现有配置不变。")}>
            <SecretTextInput placeholder={t("留空保持不变")} autoComplete="off" value={groupApiKeyDraft} onChange={(event) => setGroupApiKeyDraft(event.target.value)} />
          </FormField>
        </div>}
      </Modal>
      <ConfirmDialog open={deleting !== null} destructive title={t("删除模型")} cancelLabel={t("取消")} confirmLabel={t("删除")} onCancel={() => setDeleting(null)} onConfirm={() => void confirmDeleteModel()}>
        <div className={styles.confirmDelete}>
          <p>{t("确定删除模型「{name}」吗？", { name: deleting?.display_name ?? "" })}</p>
          {claudeStatus?.enabled && claudeStatus.default_model_hash === deleting?.model_hash && (
            <small>{t("Claude 网关当前正将「{name}」设为默认模型；删除后需要重新选择默认模型。", { name: deleting?.display_name ?? "" })}</small>
          )}
          <small>{t("删除后，正在使用该模型的接入客户端需要重新选择模型。")}</small>
        </div>
      </ConfirmDialog>
      <ModelCapabilityProbeModal
        open={probeTarget !== null}
        modelName={probeTarget?.display_name ?? ""}
        state={probeState}
        onRetry={() => { if (probeTarget) void runProbe(probeTarget); }}
        onCancel={cancelProbe}
        onClose={closeProbe}
      />
    </>;
  }}</LegacyModelImport>;
}

function Fact({ label, value, tone = "none" }: { label: string; value: string; tone?: "none" | "ok" | "warn" | "bad" }) {
  return <div className={toolbar.fact}>
    <span className={toolbar.factLabel}>{label}</span>
    <span className={toolbar.factValue} data-tone={tone}>{value}</span>
  </div>;
}

function editorTesting(editing: Model | null, testing: Set<string>) {
  return Boolean(editing && testing.has(editing.model_hash));
}

function modelInput(model: Model): ModelInput {
  const { model_hash: _hash, api_key_configured: _configured, created_at_ms: _created, updated_at_ms: _updated, ...input } = model;
  // 明文 key 不在这里：编辑时留空表示沿用已保存的凭据。
  return { ...input, api_key: "" };
}

/** 组内所有模型取值一致时返回该值，否则返回 null（表单留空表示保持不变）。 */
function sharedValue(values: string[]): string | null {
  const [first, ...rest] = values;
  if (first === undefined) return null;
  return rest.every((value) => value === first) ? first : null;
}

const ADVANCED_ERROR_FIELDS: ReadonlySet<ModelDraftErrorField> = new Set([
  "context_window_tokens",
  "max_output_tokens",
  "thinking_budget_tokens",
  "custom_headers",
  "extra_params",
]);

function validateModelDraft(draft: CursorModelDraft, keepStoredKey: boolean): {
  errors: ModelDraftErrors;
  firstField: ModelDraftErrorField | null;
  hasAdvancedError: boolean;
} {
  const errors: ModelDraftErrors = {};
  const model = draft.model;
  if (!model.base_url.trim()) {
    errors.base_url = model.use_full_url ? t("请填写完整请求 URL") : t("请填写服务器地址");
  }
  if (!keepStoredKey && !model.api_key.trim()) {
    errors.api_key = t("请填写 API Key");
  }
  if (!model.model_id.trim()) {
    errors.model_id = t("请填写模型名称");
  }
  if (!model.display_name.trim()) {
    errors.display_name = t("请填写显示名称");
  }
  const checks: Array<[ModelDraftErrorField, string, number | null]> = [
    ["context_window_tokens", t("上下文窗口 Token"), model.context_window_tokens],
    ["max_output_tokens", t("最大输出 Token"), model.type === "openai" ? model.max_completion_tokens : model.anthropic_max_tokens],
    ["thinking_budget_tokens", t("思考预算 Token"), model.thinking_budget_tokens],
  ];
  for (const [field, label, value] of checks) {
    if (value !== null && (!Number.isSafeInteger(value) || value <= 0)) {
      errors[field] = t("{label} 必须是大于 0 的整数", { label });
    }
  }
  try {
    parseHeaders(draft.customHeadersText);
  } catch (cause) {
    errors.custom_headers = errorText(cause);
  }
  try {
    if (model.type === "openai") parseObject(draft.openAIExtraParamsText, t("OpenAI 额外参数"));
    else parseObject(draft.anthropicExtraParamsText, t("Anthropic 额外参数"));
  } catch (cause) {
    errors.extra_params = errorText(cause);
  }
  const order: ModelDraftErrorField[] = [
    "base_url",
    "api_key",
    "model_id",
    "display_name",
    "context_window_tokens",
    "max_output_tokens",
    "thinking_budget_tokens",
    "custom_headers",
    "extra_params",
  ];
  const firstField = order.find((field) => Boolean(errors[field])) ?? null;
  const hasAdvancedError = order.some((field) => Boolean(errors[field]) && ADVANCED_ERROR_FIELDS.has(field));
  return { errors, firstField, hasAdvancedError };
}

/** 只校验整批模型共用的 provider 配置；批量新增时每项身份由模型 ID 单独写入。 */
function draftProviderInput(draft: CursorModelDraft, keepStoredKey: boolean): ModelInput {
  const model = {
    ...draft.model,
    display_name: draft.model.display_name.trim(),
    base_url: draft.model.base_url.trim(),
    api_key: draft.model.api_key.trim(),
    tooltip_data: draft.model.tooltip_data.trim(),
    model_id: draft.model.model_id.trim(),
    openai_extra_params: draft.model.type === "openai"
      ? parseObject(draft.openAIExtraParamsText, t("OpenAI 额外参数"))
      : safeParseObject(draft.openAIExtraParamsText, draft.model.openai_extra_params),
    custom_headers: parseHeaders(draft.customHeadersText),
    anthropic_extra_params: draft.model.type === "anthropic"
      ? parseObject(draft.anthropicExtraParamsText, t("Anthropic 额外参数"))
      : safeParseObject(draft.anthropicExtraParamsText, draft.model.anthropic_extra_params),
  };
  if (!model.base_url || (!keepStoredKey && !model.api_key)) throw new Error(t("服务器地址或完整请求 URL 和 API Key 不能为空"));
  for (const [label, value] of [[t("上下文窗口 Token"), model.context_window_tokens], [t("最大输出 Token"), model.type === "openai" ? model.max_completion_tokens : model.anthropic_max_tokens], [t("思考预算 Token"), model.thinking_budget_tokens]] as const) {
    if (value !== null && (!Number.isSafeInteger(value) || value <= 0)) throw new Error(t("{label} 必须是大于 0 的整数", { label }));
  }
  return model;
}

/** `keepStoredKey` 为真表示在编辑已有模型：凭据栏留空即"不修改"，服务端沿用已保存的 key。 */
function draftInput(draft: CursorModelDraft, keepStoredKey: boolean): ModelInput {
  const model = draftProviderInput(draft, keepStoredKey);
  if (!model.display_name || !model.model_id) throw new Error(t("模型名称和显示名称不能为空"));
  return {
    ...model,
    tooltip_data: model.tooltip_data || model.display_name,
  };
}

function modelProviderLabel(draft: CursorModelDraft) {
  const baseUrl = trimTrailingSlash(draft.model.base_url.trim());
  const preset = modelPresets.find((candidate) => trimTrailingSlash(presetEndpoint(candidate, draft.model.type).baseUrl) === baseUrl);
  if (preset) return preset.name();
  try { return new URL(draft.model.base_url).hostname; } catch { return ""; }
}

function parseHeaders(text: string): Record<string, string> {
  const parsed = parseObject(text, t("自定义 Headers"));
  if (Object.values(parsed).some((value) => typeof value !== "string")) throw new Error(t("自定义 Headers 的值必须都是字符串"));
  return parsed as Record<string, string>;
}

function parseObject(text: string, label: string): Record<string, unknown> {
  let parsed: unknown;
  try { parsed = JSON.parse(text || "{}"); } catch { throw new Error(t("{label} 必须是有效 JSON", { label })); }
  if (!parsed || Array.isArray(parsed) || typeof parsed !== "object") throw new Error(t("{label} 必须是 JSON 对象", { label }));
  return parsed as Record<string, unknown>;
}

function safeParseObject(text: string, fallback: Record<string, unknown>): Record<string, unknown> {
  try { return parseObject(text, ""); } catch { return fallback; }
}

function errorText(cause: unknown) {
  return cause instanceof Error ? cause.message : String(cause);
}
