import { useEffect, useRef, useState } from "react";
import type { ModelFamily, ModelInput, ModelType } from "../../shared/api";
import { defaultCustomHeadersText } from "../../shared/utils/modelDefaults";
import { inferModelFamily, modelFamilyOptions } from "../../shared/utils/modelFamily";
import { modelPresets, presetEndpoint, trimTrailingSlash, type ModelPreset } from "../../shared/utils/modelPresets";
import { Button } from "../../shared/ui/Button";
import { Checkbox } from "../../shared/ui/Checkbox";
import { FormField, SecretTextInput, TextInput } from "../../shared/ui/FormControls";
import { Icon } from "../../shared/ui/Icon";
import { JsonEditor } from "../../shared/ui/JsonEditor";
import { Combobox, Select, type ComboboxHandle } from "../../shared/ui/Select";
import { Switch } from "../../shared/ui/Switch";
import { claudeIcon, chevronRightIcon, openAiIcon } from "../../shared/ui/icons";
import { CursorPresetChips } from "./CursorPresetChips";
import { numberFieldValue } from "./modelNumberInput";
import styles from "./CursorSettings.module.scss";

export type CursorModelDraft = {
  providerId: string;
  familySource: "auto" | "manual";
  model: ModelInput;
  openAIExtraParamsText: string;
  customHeadersText: string;
  anthropicExtraParamsText: string;
};

export const emptyCursorModelDraft = (): CursorModelDraft => ({
  providerId: "builtin/openai",
  familySource: "auto",
  model: {
    sort_order: 0,
    display_name: "",
    group_name: null,
    type: "openai",
    model_family: "default",
    base_url: "",
    use_full_url: false,
    api_key: "",
    tooltip_data: "",
    model_id: "",
    reasoning_effort: null,
    openai_endpoint: "/v1/responses",
    openai_extra_params_enabled: false,
    openai_extra_params: {},
    custom_headers_enabled: false,
    custom_headers: {},
    anthropic_extra_params_enabled: false,
    anthropic_extra_params: {},
    context_window_tokens: null,
    max_completion_tokens: null,
    anthropic_max_tokens: null,
    anthropic_thinking_effort: "xhigh",
    thinking_budget_tokens: null,
  },
  openAIExtraParamsText: "{}",
  customHeadersText: defaultCustomHeadersText,
  anthropicExtraParamsText: "{}",
});

export type ModelDraftErrorField =
  | "base_url"
  | "api_key"
  | "model_id"
  | "display_name"
  | "context_window_tokens"
  | "max_output_tokens"
  | "thinking_budget_tokens"
  | "custom_headers"
  | "extra_params";

export type ModelDraftErrors = Partial<Record<ModelDraftErrorField, string>>;

export function CursorModelEditor({ draft, modelOptions, discovering, hasStoredKey, errors, forceAdvancedOpenKey = 0, onChange, onClearError, onDiscover }: {
  draft: CursorModelDraft;
  modelOptions: string[];
  discovering: boolean;
  /** 编辑已有模型：key 栏留空表示不修改，服务端沿用已保存的凭据。 */
  hasStoredKey: boolean;
  errors?: ModelDraftErrors;
  /** 校验发现错误位于高级区时递增此计数，自动展开高级折叠分组。 */
  forceAdvancedOpenKey?: number;
  onChange: (draft: CursorModelDraft) => void;
  onClearError?: (field: ModelDraftErrorField) => void;
  onDiscover: () => Promise<"single" | "multiple" | false>;
}) {
  const modelCombobox = useRef<ComboboxHandle>(null);
  // 高级分组默认折叠，只有一件事能改变初始状态：草稿里已经有非默认的高级值
  // （编辑已有模型）→ 直接展开，否则用户会以为上下文窗口这些配置丢了。
  const advancedCount = advancedValueCount(draft);
  const [advancedOpen, setAdvancedOpen] = useState(() => advancedCount > 0);
  useEffect(() => {
    if (forceAdvancedOpenKey > 0) setAdvancedOpen(true);
  }, [forceAdvancedOpenKey]);
  // 只有用户手动在表单里调整过系列（或编辑时原本就是非推断系列）时保持手动选择，其余情况跟随预设/模型 ID/地址自动推导。
  const setModel = (patch: Partial<ModelInput>) => onChange({ ...draft, model: { ...draft.model, ...patch } });
  const inferredFamily = (modelId: string, baseUrl: string, current?: ModelFamily): ModelFamily =>
    draft.familySource === "manual" ? (current ?? "default") : inferModelFamily(modelId, baseUrl);
  const setType = (type: ModelType) => {
    // 切换协议类型时，若当前地址命中某预设的另一协议端点，自动换到该预设对应协议的端点，
    // 避免出现「类型是 Anthropic、URL 却是 OpenAI chat/completions」的错配
    const other: ModelType = type === "anthropic" ? "openai" : "anthropic";
    const preset = modelPresets.find((candidate) => trimTrailingSlash(presetEndpoint(candidate, other).baseUrl) === trimTrailingSlash(draft.model.base_url.trim()));
    const endpoint = preset ? presetEndpoint(preset, type) : null;
    const nextBaseUrl = endpoint ? endpoint.baseUrl : draft.model.base_url;
    onChange({
      ...draft,
      providerId: `builtin/${type}`,
      model: {
        ...draft.model,
        type,
        ...(endpoint ? {
          base_url: endpoint.baseUrl,
          use_full_url: endpoint.useFullUrl,
          custom_headers_enabled: endpoint.customHeaders !== null,
          custom_headers: endpoint.customHeaders ? { ...endpoint.customHeaders } : {},
        } : {}),
        model_family: inferredFamily(draft.model.model_id, nextBaseUrl, draft.model.model_family),
        openai_endpoint: type === "openai" ? (endpoint?.openaiEndpoint || draft.model.openai_endpoint || "/v1/responses") : "",
        anthropic_thinking_effort: type === "anthropic" ? draft.model.anthropic_thinking_effort || "xhigh" : null,
      },
      customHeadersText: endpoint?.customHeaders ? JSON.stringify(endpoint.customHeaders, null, 2) : draft.customHeadersText,
    });
  };
  // 非有限值当作"没填"：NaN 进草稿会让输入框看着是空的、保存却报"必须是大于 0 的整数"。
  const numberValue = numberFieldValue;
  const canDiscover = Boolean(draft.model.base_url.trim() && (draft.model.api_key.trim() || hasStoredKey));
  // 选中预设后，把该服务商已知的模型 id 并入下拉，方便直接选（仍可用「获取模型」发现）
  const presetModelOptions = modelPresets
    .filter((preset) => trimTrailingSlash(presetEndpoint(preset, draft.model.type).baseUrl) === trimTrailingSlash(draft.model.base_url.trim()))
    .flatMap((preset) => preset.models.map((item) => item.model_id));
  const combinedOptions = [...new Set([...modelOptions, ...presetModelOptions])].map((value) => ({ value }));
  const discoverModels = async () => {
    if (await onDiscover() === "single") modelCombobox.current?.openAll();
  };
  const applyPreset = (preset: ModelPreset) => {
    const endpoint = presetEndpoint(preset, draft.model.type);
    const first = preset.models[0];
    // 切到别家服务商时清空 API Key（不同家的 Key 不能串用）；同一家内切换协议则保留
    const currentBase = trimTrailingSlash(draft.model.base_url.trim());
    const sameProvider = [preset.endpoints.anthropic, preset.endpoints.openai]
      .some((candidate) => trimTrailingSlash(candidate.baseUrl) === currentBase);
    const nextModelId = first?.model_id ?? draft.model.model_id;
    onChange({
      ...draft,
      model: {
        ...draft.model,
        base_url: endpoint.baseUrl,
        use_full_url: endpoint.useFullUrl,
        openai_endpoint: draft.model.type === "openai" ? endpoint.openaiEndpoint : draft.model.openai_endpoint,
        custom_headers_enabled: endpoint.customHeaders !== null,
        custom_headers: endpoint.customHeaders ? { ...endpoint.customHeaders } : {},
        api_key: sameProvider ? draft.model.api_key : "",
        model_id: nextModelId,
        model_family: inferredFamily(nextModelId, endpoint.baseUrl, draft.model.model_family),
        display_name: first?.display_name ?? draft.model.display_name,
        tooltip_data: !draft.model.tooltip_data.trim() || draft.model.tooltip_data === t("备注") ? preset.name() : draft.model.tooltip_data,
        context_window_tokens: first?.context_window_tokens ?? draft.model.context_window_tokens,
        ...(draft.model.type === "openai"
          ? { max_completion_tokens: first?.max_output_tokens ?? draft.model.max_completion_tokens }
          : { anthropic_max_tokens: first?.max_output_tokens ?? draft.model.anthropic_max_tokens }),
      },
      customHeadersText: endpoint.customHeaders ? JSON.stringify(endpoint.customHeaders, null, 2) : draft.customHeadersText,
    });
  };
  const requestUrlPlaceholder = draft.model.use_full_url
    ? draft.model.type === "anthropic"
      ? "https://api.anthropic.com/v1/messages"
      : draft.model.openai_endpoint === "/v1/chat/completions"
        ? "https://api.openai.com/v1/chat/completions"
        : "https://api.openai.com/v1/responses"
    : draft.model.type === "anthropic"
      ? "https://api.anthropic.com"
      : "https://api.openai.com";

  const providerOptions = [
    { value: "builtin/openai", label: "OpenAI", icon: openAiIcon },
    { value: "builtin/anthropic", label: "Anthropic", icon: claudeIcon },
  ];
  const setProvider = (providerId: string) => {
    if (providerId === "builtin/openai") setType("openai");
    if (providerId === "builtin/anthropic") setType("anthropic");
  };

  return <div className={styles.editor}>
    <CursorPresetChips type={draft.model.type} baseUrl={draft.model.base_url} onPick={(preset) => { onClearError?.("base_url"); onClearError?.("model_id"); onClearError?.("display_name"); applyPreset(preset); }} collapsible={hasStoredKey} defaultOpen={!hasStoredKey} />
    <div className={styles.grid}>
      <FormField label={t("模型类型")}><Select ariaLabel={t("模型类型")} value={draft.providerId} options={providerOptions} onChange={setProvider} /></FormField>
      <FormField label={t("模型系列")} hint={t("标识底层模型家族，便于按系列做协议与客户端优化；未知模型可保持默认。")}><Select ariaLabel={t("模型系列")} value={draft.model.model_family ?? "default"} options={modelFamilyOptions()} onChange={(value) => onChange({ ...draft, familySource: "manual", model: { ...draft.model, model_family: value as ModelFamily } })} /></FormField>

      <div className={`${styles.fullWidth} ${styles.urlField}`}>
        <FormField label={draft.model.use_full_url ? t("完整请求 URL") : t("服务器地址")} required error={errors?.base_url} hint={draft.model.use_full_url ? t("系统会原样使用此地址，不追加或修改请求路径。") : t("系统会根据请求协议自动追加标准端点路径。")}> <TextInput data-field="base_url" aria-invalid={errors?.base_url ? true : undefined} placeholder={requestUrlPlaceholder} value={draft.model.base_url} onChange={(event) => { const base_url = event.target.value; onClearError?.("base_url"); setModel({ base_url, model_family: inferredFamily(draft.model.model_id, base_url, draft.model.model_family) }); }} /></FormField>
        <Checkbox checked={draft.model.use_full_url} label={t("使用完整请求地址")} onChange={(use_full_url) => setModel({ use_full_url })} />
      </div>

      {draft.model.type === "openai" ? <>
        <FormField label={t("请求协议")} hint={t("只决定请求与响应的格式，不会改变请求地址。")}> <Select ariaLabel={t("请求协议")} value={draft.model.openai_endpoint} options={[
          { value: "/v1/responses", label: "Responses API" },
          { value: "/v1/chat/completions", label: "Chat Completions API" },
        ]} onChange={(openai_endpoint) => setModel({ openai_endpoint })} /></FormField>
        <FormField label="API Key" required={!hasStoredKey} error={errors?.api_key} hint={hasStoredKey ? t("已保存密钥；留空表示不修改。") : t("访问模型服务所需的密钥。")}> <SecretTextInput data-field="api_key" aria-invalid={errors?.api_key ? true : undefined} placeholder={hasStoredKey ? t("留空保持不变") : "sk-xxxxxx"} autoComplete="off" value={draft.model.api_key} onChange={(event) => { onClearError?.("api_key"); setModel({ api_key: event.target.value }); }} /></FormField>
      </> : <FormField className={styles.fullWidth} label="API Key" required={!hasStoredKey} error={errors?.api_key} hint={hasStoredKey ? t("已保存密钥；留空表示不修改。") : t("访问模型服务所需的密钥。")}> <SecretTextInput data-field="api_key" aria-invalid={errors?.api_key ? true : undefined} placeholder={hasStoredKey ? t("留空保持不变") : "sk-xxxxxx"} autoComplete="off" value={draft.model.api_key} onChange={(event) => { onClearError?.("api_key"); setModel({ api_key: event.target.value }); }} /></FormField>}

      <FormField label={t("模型名称")} required error={errors?.model_id} hint={t("可以直接输入模型标识，也可以读取接口返回的模型列表。")}><div data-field="model_id"><Combobox ref={modelCombobox} ariaInvalid={Boolean(errors?.model_id)} value={draft.model.model_id} options={combinedOptions} placeholder="gpt-5" append={<Button className={styles.discoverButton} disabled={discovering || !canDiscover} onClick={() => void discoverModels()}>{discovering ? t("获取中…") : t("获取模型")}</Button>} onChange={(model_id) => { onClearError?.("model_id"); if (!draft.model.display_name) onClearError?.("display_name"); setModel({ model_id, display_name: draft.model.display_name || model_id, model_family: inferredFamily(model_id, draft.model.base_url, draft.model.model_family) }); }} /></div></FormField>
      <FormField label={t("显示名称")} required error={errors?.display_name} hint={t("仅用于界面展示，不会改变发送给模型服务的模型名称。")}> <TextInput data-field="display_name" aria-invalid={errors?.display_name ? true : undefined} placeholder={t("例如：主力模型")} value={draft.model.display_name} onChange={(event) => { onClearError?.("display_name"); setModel({ display_name: event.target.value }); }} /></FormField>
      <FormField className={styles.fullWidth} label={t("备注（选填）")} hint={t("显示在 Grok Build 模型说明中，也会用于 Devin 的模型选择器；留空默认使用显示名称。")}> <TextInput placeholder={t("留空默认使用显示名称")} value={draft.model.tooltip_data} onChange={(event) => setModel({ tooltip_data: event.target.value })} /></FormField>

      <div className={`${styles.fullWidth} ${styles.advanced}`}>
        <button type="button" className={styles.advancedToggle} aria-expanded={advancedOpen} onClick={() => setAdvancedOpen((current) => !current)}>
          <span className={styles.advancedChevron} data-open={advancedOpen} aria-hidden="true"><Icon icon={chevronRightIcon} size="1em" /></span>
          {t("高级")}
          {!advancedOpen && advancedCount > 0 && <span className={styles.advancedCount}>{t("已设置 {count} 项", { count: advancedCount })}</span>}
        </button>
        {advancedOpen && <div className={styles.grid}>
          <div className={`${styles.fullWidth} ${styles.checkboxCell}`}>
            <Checkbox checked={draft.model.supports_images !== false} label={t("支持图片输入")} onChange={(supports_images) => setModel({ supports_images })} />
          </div>
          <FormField label={t("上下文窗口 Token")} error={errors?.context_window_tokens} hint={t("Grok Build 可留空；Codex 网关必须填写模型文档中的真实上限。")}> <TextInput data-field="context_window_tokens" aria-invalid={errors?.context_window_tokens ? true : undefined} type="number" min={1} step={1} placeholder={t("留空使用默认值")} value={draft.model.context_window_tokens ?? ""} onChange={(event) => { onClearError?.("context_window_tokens"); setModel({ context_window_tokens: numberValue(event.target.value) }); }} /></FormField>
          {draft.model.type === "openai" ? <>
            <FormField label={t("最大输出 Token")} error={errors?.max_output_tokens} hint={t("留空时使用默认值。")}> <TextInput data-field="max_output_tokens" aria-invalid={errors?.max_output_tokens ? true : undefined} type="number" min={1} step={1} placeholder={t("留空使用默认值")} value={draft.model.max_completion_tokens ?? ""} onChange={(event) => { onClearError?.("max_output_tokens"); setModel({ max_completion_tokens: numberValue(event.target.value) }); }} /></FormField>
            <FormField className={styles.fullWidth} label={t("推理强度")}> <Select ariaLabel={t("推理强度")} value={draft.model.reasoning_effort ?? ""} options={effortOptions(true)} onChange={(value) => setModel({ reasoning_effort: value || null })} /></FormField>
          </> : <>
            <FormField label={t("最大输出 Token")} error={errors?.max_output_tokens} hint={t("留空时使用默认值。")}> <TextInput data-field="max_output_tokens" aria-invalid={errors?.max_output_tokens ? true : undefined} type="number" min={1} step={1} placeholder={t("留空使用默认值")} value={draft.model.anthropic_max_tokens ?? ""} onChange={(event) => { onClearError?.("max_output_tokens"); setModel({ anthropic_max_tokens: numberValue(event.target.value) }); }} /></FormField>
            <FormField label={t("思考强度")}> <Select ariaLabel={t("思考强度")} value={draft.model.anthropic_thinking_effort ?? "xhigh"} options={effortOptions(false)} onChange={(anthropic_thinking_effort) => setModel({ anthropic_thinking_effort })} /></FormField>
            <FormField label={t("思考预算 Token")} error={errors?.thinking_budget_tokens} hint={t("留空时使用 adaptive thinking。")}> <TextInput data-field="thinking_budget_tokens" aria-invalid={errors?.thinking_budget_tokens ? true : undefined} type="number" min={1} step={1} placeholder={t("留空使用 adaptive thinking")} value={draft.model.thinking_budget_tokens ?? ""} onChange={(event) => { onClearError?.("thinking_budget_tokens"); setModel({ thinking_budget_tokens: numberValue(event.target.value) }); }} /></FormField>
          </>}

          <ToggleJsonField
            field="custom_headers"
            label={t("自定义 Headers")}
            enabled={draft.model.custom_headers_enabled}
            text={draft.customHeadersText}
            error={errors?.custom_headers}
            onEnabledChange={(custom_headers_enabled) => { onClearError?.("custom_headers"); setModel({ custom_headers_enabled }); }}
            onTextChange={(customHeadersText) => { onClearError?.("custom_headers"); onChange({ ...draft, customHeadersText }); }}
          />
          {draft.model.type === "openai" ? <ToggleJsonField
            field="extra_params"
            label={t("OpenAI 额外参数")}
            enabled={draft.model.openai_extra_params_enabled}
            text={draft.openAIExtraParamsText}
            error={errors?.extra_params}
            onEnabledChange={(openai_extra_params_enabled) => { onClearError?.("extra_params"); setModel({ openai_extra_params_enabled }); }}
            onTextChange={(openAIExtraParamsText) => { onClearError?.("extra_params"); onChange({ ...draft, openAIExtraParamsText }); }}
          /> : <ToggleJsonField
            field="extra_params"
            label={t("Anthropic 额外参数")}
            enabled={draft.model.anthropic_extra_params_enabled}
            text={draft.anthropicExtraParamsText}
            error={errors?.extra_params}
            onEnabledChange={(anthropic_extra_params_enabled) => { onClearError?.("extra_params"); setModel({ anthropic_extra_params_enabled }); }}
            onTextChange={(anthropicExtraParamsText) => { onClearError?.("extra_params"); onChange({ ...draft, anthropicExtraParamsText }); }}
          />}
        </div>}
      </div>
    </div>
  </div>;
}

/**
 * 高级分组里已经设置了多少项。
 *
 * 两个用途：编辑已有模型时据此默认展开；折叠着的时候把这个数字写在标题旁边，
 * 让用户知道里面还有东西——尤其是「点预设」或「切模型类型」会就地写入上下文窗口、
 * 输出上限和伪装 Headers 的时候。
 *
 * 「默认值」就是 `emptyCursorModelDraft` 的那一份：四个数字留空、强度未设置、
 * 各类开关关闭、额外参数为空。自定义 Headers 的文本不算——它默认带着一份预设
 * Headers，只有开关打开才代表用户真的在用。
 */
export function advancedValueCount(draft: CursorModelDraft) {
  const model = draft.model;
  return [
    model.context_window_tokens !== null,
    model.max_completion_tokens !== null,
    model.anthropic_max_tokens !== null,
    model.thinking_budget_tokens !== null,
    model.supports_images === false,
    model.reasoning_effort !== null,
    Boolean(model.anthropic_thinking_effort && model.anthropic_thinking_effort !== "xhigh"),
    model.custom_headers_enabled,
    model.openai_extra_params_enabled,
    model.anthropic_extra_params_enabled,
    Object.keys(model.openai_extra_params).length > 0,
    Object.keys(model.anthropic_extra_params).length > 0,
  ].filter(Boolean).length;
}

function ToggleJsonField({ field, label, enabled, text, error, onEnabledChange, onTextChange }: {
  field: ModelDraftErrorField;
  label: string;
  enabled: boolean;
  text: string;
  error?: string;
  onEnabledChange: (enabled: boolean) => void;
  onTextChange: (text: string) => void;
}) {
  return <div className={`${styles.fullWidth} ${styles.jsonOption}`} data-field={field}>
    <label><span>{label}</span><Switch label={label} checked={enabled} onChange={onEnabledChange} /></label>
    {enabled && <JsonEditor ariaLabel={label} value={text} onChange={onTextChange} />}
    {error && <span className={styles.fieldError} role="alert">{error}</span>}
  </div>;
}

function effortOptions(optional: boolean) {
  return [
    ...(optional ? [{ value: "", label: t("不设置") }] : []),
    { value: "low", label: "Low" },
    { value: "medium", label: "Medium" },
    { value: "high", label: "High" },
    { value: "xhigh", label: "Extra High" },
    { value: "max", label: "Max" },
  ];
}
