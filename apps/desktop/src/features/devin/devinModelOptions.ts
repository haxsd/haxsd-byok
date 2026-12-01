import type { Model } from "../../shared/api";
import type { ModelSelectOption } from "../../shared/ui/ModelSelect";
import { modelProviderName } from "../../shared/utils/modelProvider";

export function devinModelOptionLabel(model: Pick<Model, "display_name" | "tooltip_data" | "model_id" | "model_hash">): string {
  const displayName = model.display_name.trim();
  const remark = model.tooltip_data.trim();
  const normalizedRemark = remark.toLocaleLowerCase();
  const normalizedName = displayName.toLocaleLowerCase();
  if (remark && displayName && !normalizedName.includes(normalizedRemark) && !normalizedRemark.includes(normalizedName)) {
    return `${remark} · ${displayName}`;
  }
  return displayName || remark || model.model_id.trim() || model.model_hash;
}

export function devinModelOptions(models: Model[]): ModelSelectOption[] {
  return models.map((model) => ({
    value: model.model_hash,
    label: devinModelOptionLabel(model),
    group: modelProviderName(model),
  }));
}
