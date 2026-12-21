import { pluginText, type Model, type PluginDescriptor } from "../../../shared/api";
import type { ModelSelectOption } from "../../../shared/ui/ModelSelect";
import { claudeIcon, flatColorOrganizationIcon, openAiIcon } from "../../../shared/ui/icons";
import { modelProviderName } from "../../../shared/utils/modelProvider";

/**
 * Orchestrator++ 执行模型下拉选项：复用共享模型库与已配置且启用的插件模型。
 * 采用统一 `ModelSelect`，不另建 BaseURL/API Key 表单。
 */
export function buildOrchestratorModelOptions(
  models: Model[],
  plugins: PluginDescriptor[],
  locale: string,
  selectedModelId = "",
): ModelSelectOption[] {
  const options: ModelSelectOption[] = [];
  const seen = new Set<string>();

  for (const model of models) {
    seen.add(model.model_hash);
    const label = model.display_name && model.display_name !== model.model_id
      ? `${model.display_name}（${model.model_id}）`
      : model.display_name || model.model_id;
    options.push({
      value: model.model_hash,
      label,
      group: modelProviderName(model),
      icon: model.type === "anthropic" ? claudeIcon : openAiIcon,
    });
  }

  for (const plugin of plugins) {
    for (const provider of plugin.providers) {
      if (!provider.configured) continue;
      const group = pluginText(provider.displayName, locale) || plugin.name;
      for (const model of provider.models) {
        if (!model.enabled) continue;
        seen.add(model.id);
        options.push({
          value: model.id,
          label: model.displayName,
          group,
          iconSrc: model.icon || undefined,
          icon: model.icon ? undefined : flatColorOrganizationIcon,
        });
      }
    }
  }

  const trimmed = selectedModelId.trim();
  if (trimmed && !seen.has(trimmed)) {
    options.push({
      value: trimmed,
      label: trimmed,
      group: t("模型库里已不存在"),
      icon: flatColorOrganizationIcon,
    });
  }

  return options;
}
