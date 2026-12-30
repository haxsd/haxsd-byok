import { useState } from "react";
import {
  api,
  type CustomSearchMethod,
  type CustomSearchProvider,
  type WebSearchProvider,
  type WebSearchTestResult,
} from "../../shared/api";
import { Button } from "../../shared/ui/Button";
import { FormField, SecretTextInput, TextInput } from "../../shared/ui/FormControls";
import { Modal } from "../../shared/ui/Modal";
import { Segmented } from "../../shared/ui/Segmented";
import {
  createCustomProviderPreset,
  normalizeCustomProvider,
  slugifyCustomId,
  validateCustomProviderDraft,
  type CustomProviderValidationError,
  type CustomSearchPresetId,
} from "./webSearchView";
import styles from "./CustomSearchProviderModal.module.scss";

export type CustomSearchModalState =
  | { kind: "create"; preset?: CustomSearchPresetId }
  | { kind: "edit"; provider: WebSearchProvider; config: CustomSearchProvider };

function validationMessage(error: CustomProviderValidationError): string {
  switch (error.code) {
    case "id_prefix": return t("自定义搜索源 ID 必须以 custom: 开头。");
    case "id_suffix": return t("自定义搜索源 ID 后缀只能包含 48 位以内的小写字母、数字、下划线或连字符。");
    case "id_duplicate": return t("已存在相同 ID 的自定义搜索源。");
    case "name": return t("显示名称长度必须为 1–64 个字符。");
    case "url": return t("接口地址必须是有效的 http 或 https URL。");
    case "get_missing_query": return t("GET 请求地址必须包含 {token} 占位符", { token: "{query}" });
    case "header_invalid": return t("认证 Header 名称格式无效。");
    case "header_reserved": return t("认证 Header 不能使用保留请求头：{header}", { header: error.header });
    case "prefix_invalid": return t("认证前缀不能超过 32 个可见 ASCII 字符，也不能包含换行。");
    case "post_body_empty": return t("POST 请求必须填写 JSON 请求体模板。");
    case "post_body_oversized": return t("JSON 请求体模板不能超过 16 KiB。");
    case "post_body_json": return t("请求体模板不是合法的 JSON。");
    case "post_body_object": return t("请求体模板必须是 JSON 对象。");
    case "post_body_missing_query": return t("JSON 模板必须在字符串值中包含 {token}", { token: "{{query}}" });
    case "items_path": return t("结果数组路径必须以 / 开头（JSON Pointer）。");
    case "link_path": return t("链接字段路径必须以 / 开头（JSON Pointer）。");
    case "title_path": return t("标题字段路径必须留空或以 / 开头。");
    case "snippet_path": return t("摘要字段路径必须留空或以 / 开头。");
  }
}

export function CustomSearchProviderModal({
  state,
  existingIds,
  onClose,
  onSave,
}: {
  state: CustomSearchModalState;
  existingIds: string[];
  onClose: () => void;
  onSave: (config: CustomSearchProvider, key: string | undefined) => Promise<boolean>;
}) {
  const editingId = state.kind === "edit" ? state.provider.id : null;
  const editingKeyConfigured = state.kind === "edit" && state.provider.key_configured;
  const reservedIds = existingIds.filter(id => id !== editingId);
  const [draft, setDraft] = useState<CustomSearchProvider>(() =>
    state.kind === "edit"
      ? normalizeCustomProvider(state.config)
      : createCustomProviderPreset(state.preset ?? "standard_post", existingIds),
  );
  const [idTouched, setIdTouched] = useState(state.kind === "edit");
  const [key, setKey] = useState("");
  const [attempted, setAttempted] = useState(false);
  const [testing, setTesting] = useState(false);
  const [saving, setSaving] = useState(false);
  const [testResult, setTestResult] = useState<WebSearchTestResult | null>(null);

  const validationError = validateCustomProviderDraft(draft, reservedIds, editingId);
  const validationText = validationError ? validationMessage(validationError) : null;
  const busy = testing || saving;
  const needsKey = draft.auth_header.trim().length > 0;

  const applyPreset = (preset: CustomSearchPresetId) => {
    const template = createCustomProviderPreset(preset, reservedIds);
    setDraft(current => ({
      ...template,
      id: editingId ?? template.id,
      name: editingId ? (current.name.trim() || template.name) : template.name,
    }));
    if (editingId === null) setIdTouched(false);
    setAttempted(false);
    setTestResult(null);
  };

  const updateField = <K extends keyof CustomSearchProvider>(field: K, value: CustomSearchProvider[K]) => {
    setDraft(current => ({ ...current, [field]: value }));
    setTestResult(null);
  };

  const handleNameChange = (value: string) => {
    setDraft(current => ({
      ...current,
      name: value,
      id: state.kind === "create" && !idTouched ? slugifyCustomId(value, reservedIds) : current.id,
    }));
    setTestResult(null);
  };

  const handleTest = async () => {
    setAttempted(true);
    if (validationError || busy) return;
    setTesting(true);
    setTestResult(null);
    try {
      const normalized = normalizeCustomProvider(draft);
      const typedKey = key.trim() || undefined;
      const result = await api.testWebSearchProvider(normalized.id, typedKey, normalized);
      setTestResult(result);
    } catch (cause) {
      setTestResult({
        ok: false,
        hits: 0,
        duration_ms: 0,
        first_title: null,
        error: cause instanceof Error ? cause.message : String(cause),
      });
    } finally {
      setTesting(false);
    }
  };

  const handleSave = async () => {
    setAttempted(true);
    if (validationError || busy) return;
    setSaving(true);
    try {
      const normalized = normalizeCustomProvider(draft);
      const typedKey = key.trim() || undefined;
      await onSave(normalized, typedKey);
    } finally {
      setSaving(false);
    }
  };

  const fieldError = (kinds: CustomProviderValidationError["code"][]): string | null =>
    attempted && validationError && kinds.includes(validationError.code) ? validationText : null;

  return <Modal
    open
    wide
    title={state.kind === "edit" ? t("编辑自定义搜索 API") : t("添加自定义搜索 API")}
    busy={busy}
    onClose={onClose}
    onSubmit={() => void handleSave()}
    submitLabel={t("保存")}
    secondaryAction={
      <Button size="small" disabled={busy} onClick={() => void handleTest()}>
        {testing ? t("测试中…") : t("预览测试")}
      </Button>
    }
  >
    <div className={styles.form}>
      <div className={styles.presetBar}>
        <span className={styles.presetLabel}>{t("一键预设模板")}</span>
        <div className={styles.presetActions}>
          <Button size="small" disabled={busy} onClick={() => applyPreset("standard_post")}>
            {t("标准 POST 模板")}
          </Button>
          <Button size="small" disabled={busy} onClick={() => applyPreset("searxng")}>
            {t("自建 SearXNG 模板")}
          </Button>
        </div>
      </div>

      <div className={styles.grid}>
        <FormField
          label={t("显示名称")}
          required
          error={fieldError(["name"])}
        >
          <TextInput
            value={draft.name}
            disabled={busy}
            placeholder={t("例如：自建 SearXNG")}
            onChange={event => handleNameChange(event.target.value)}
          />
        </FormField>

        <FormField
          label={t("标识 ID")}
          required
          hint={t("以 custom: 开头，仅含小写字母、数字、下划线或连字符；编辑时不可修改。")}
          error={fieldError(["id_prefix", "id_suffix", "id_duplicate"])}
        >
          <TextInput
            value={draft.id}
            disabled={busy || state.kind === "edit"}
            readOnly={state.kind === "edit"}
            placeholder="custom:my-search"
            onChange={event => {
              setIdTouched(true);
              updateField("id", event.target.value);
            }}
          />
        </FormField>
      </div>

      <div className={styles.row}>
        <span className={styles.rowLabel}>{t("请求方式")}</span>
        <Segmented
          value={draft.method}
          ariaLabel={t("请求方式")}
          disabled={busy}
          options={[
            { value: "POST" as CustomSearchMethod, label: t("POST（JSON 请求体）") },
            { value: "GET" as CustomSearchMethod, label: t("GET（查询参数）") },
          ]}
          onChange={value => updateField("method", value)}
        />
      </div>

      <FormField
        label={t("接口地址")}
        required
        hint={draft.method === "GET"
          ? t("GET 请求地址必须包含 {token} 占位符", { token: "{query}" })
          : t("POST 请求将向此地址发送 JSON 请求体。")}
        error={fieldError(["url", "get_missing_query"])}
      >
        <TextInput
          value={draft.url}
          disabled={busy}
          placeholder={draft.method === "GET"
            ? t("例如：{example}", { example: "http://127.0.0.1:8080/search?q={query}&format=json" })
            : t("例如：{example}", { example: "https://api.example.com/v1/search" })}
          onChange={event => updateField("url", event.target.value)}
        />
      </FormField>

      <div className={styles.grid}>
        <FormField
          label={t("认证 Header")}
          hint={t("留空表示无需认证（如自建 SearXNG）。")}
          error={fieldError(["header_invalid", "header_reserved"])}
        >
          <TextInput
            value={draft.auth_header}
            disabled={busy}
            placeholder="authorization / x-api-key"
            onChange={event => updateField("auth_header", event.target.value)}
          />
        </FormField>

        <FormField
          label={t("认证前缀")}
          hint={t("拼接在 API Key 前面；保留尾部空格（如 Bearer ）。")}
          error={fieldError(["prefix_invalid"])}
        >
          <TextInput
            value={draft.auth_prefix}
            disabled={busy || !needsKey}
            placeholder="Bearer "
            onChange={event => updateField("auth_prefix", event.target.value)}
          />
        </FormField>
      </div>

      {needsKey && <FormField
        label={t("API Key（密钥）")}
        hint={editingKeyConfigured ? t("已保存密钥；留空保持不变，填写新值可替换。") : t("仅保存在本机服务端，不回传到界面。")}
      >
        <SecretTextInput
          autoComplete="off"
          value={key}
          disabled={busy}
          placeholder={editingKeyConfigured ? t("已保存 · 留空保持不变") : t("输入 API Key")}
          onChange={event => {
            setKey(event.target.value);
            setTestResult(null);
          }}
        />
      </FormField>}

      {draft.method === "POST" && <FormField
        label={t("请求体 JSON 模板")}
        required
        hint={t("合法 JSON 对象，在字符串值中使用 {token} 替换为搜索词。", { token: "{{query}}" })}
        error={fieldError(["post_body_empty", "post_body_oversized", "post_body_json", "post_body_object", "post_body_missing_query"])}
      >
        <textarea
          className={styles.codeTextarea}
          rows={6}
          spellCheck={false}
          disabled={busy}
          aria-label={t("请求体 JSON 模板")}
          placeholder={'{\n  "query": "{{query}}",\n  "count": 10\n}'}
          value={draft.body_template}
          onChange={event => updateField("body_template", event.target.value)}
        />
      </FormField>}

      <div className={styles.grid}>
        <FormField
          label={t("结果数组路径")}
          required
          hint={t("指向响应 JSON 中的结果数组（以 / 开头）。")}
          error={fieldError(["items_path"])}
        >
          <TextInput
            value={draft.items_path}
            disabled={busy}
            placeholder="/results"
            onChange={event => updateField("items_path", event.target.value)}
          />
        </FormField>

        <FormField
          label={t("链接字段路径")}
          required
          hint={t("每条结果中指向结果链接的 JSON Pointer。")}
          error={fieldError(["link_path"])}
        >
          <TextInput
            value={draft.link_path}
            disabled={busy}
            placeholder="/url"
            onChange={event => updateField("link_path", event.target.value)}
          />
        </FormField>

        <FormField
          label={t("标题字段路径")}
          hint={t("可留空；留空时使用链接域名作为标题。")}
          error={fieldError(["title_path"])}
        >
          <TextInput
            value={draft.title_path}
            disabled={busy}
            placeholder="/title"
            onChange={event => updateField("title_path", event.target.value)}
          />
        </FormField>

        <FormField
          label={t("摘要字段路径")}
          hint={t("可留空；指向每条结果的摘要文本。")}
          error={fieldError(["snippet_path"])}
        >
          <TextInput
            value={draft.snippet_path}
            disabled={busy}
            placeholder="/snippet"
            onChange={event => updateField("snippet_path", event.target.value)}
          />
        </FormField>
      </div>

      {attempted && validationText && <div className={styles.testFail} role="alert">{validationText}</div>}

      {testResult && <div className={testResult.ok ? styles.testOk : styles.testFail} role="status">
        {testResult.ok
          ? t("可用：{hits} 条结果，耗时 {ms} ms{title}", {
              hits: testResult.hits,
              ms: testResult.duration_ms,
              title: testResult.first_title ? t("，首条：{title}", { title: testResult.first_title }) : "",
            })
          : t("测试失败：{error}", { error: testResult.error ?? t("未知错误") })}
      </div>}
    </div>
  </Modal>;
}
