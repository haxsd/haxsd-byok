use std::cmp::Ordering;
use std::collections::HashMap;

use crate::{model::ModelFamily as ConfiguredModelFamily, Result};

use super::{
    catalog::client_model_uid,
    directory::is_native_model_uid,
    wire::{self, Field, FieldValue},
};

/// 安全透传给非 SWE/Kimi 模型的 `ModelFeatures` 位号：
/// 8 zero_shot_capable, 12 supports_tool_calls, 15 supports_thinking,
/// 21 supports_parallel_tool_calls, 24 interleave_thinking。
/// 明确屏蔽 Kimi/SWE 专用位（25 preserve_thinking, 31 summarize_thinking,
/// 32 rewrite_tool_call_ids_to_kimi_native, 33 tag_tool_call_ids 等）。
const SAFE_MODEL_FEATURES: [u32; 5] = [8, 12, 15, 21, 24];
const FEATURE_ZERO_SHOT: u32 = 8;
const FEATURE_IMAGES: u32 = 11;
const FEATURE_TOOL_CALLS: u32 = 12;
const FEATURE_THINKING: u32 = 15;
const FEATURE_INTERLEAVE_THINKING: u32 = 24;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum HarnessFamily {
    DeepSeek,
    Codex,
    Gemini,
    Swe,
    #[default]
    Generic,
}

impl HarnessFamily {
    fn resolve(configured: ConfiguredModelFamily, model_id: &str) -> Self {
        match configured {
            ConfiguredModelFamily::DeepSeek => Self::DeepSeek,
            ConfiguredModelFamily::OpenAi => Self::Codex,
            ConfiguredModelFamily::Gemini => Self::Gemini,
            ConfiguredModelFamily::Claude
            | ConfiguredModelFamily::Grok
            | ConfiguredModelFamily::Kimi
            | ConfiguredModelFamily::Glm
            | ConfiguredModelFamily::Qwen
            | ConfiguredModelFamily::MiniMax => Self::Generic,
            ConfiguredModelFamily::Default => Self::from_model_id(model_id),
        }
    }

    fn from_model_id(model_id: &str) -> Self {
        let lower = model_id.trim().to_ascii_lowercase();
        if lower.contains("deepseek") {
            Self::DeepSeek
        } else if lower.contains("gpt-5")
            || lower.contains("gpt-6")
            || lower.contains("gpt5")
            || lower.contains("gpt6")
            || lower.contains("codex")
            || lower.contains("o3")
            || lower.contains("o4")
        {
            Self::Codex
        } else if lower.contains("gemini") {
            Self::Gemini
        } else if lower.starts_with("swe-")
            || lower.starts_with("swe1")
            || lower.starts_with("swe2")
            || lower.contains("-swe-")
        {
            Self::Swe
        } else {
            Self::Generic
        }
    }
}

/// 官方目录里一个模型条目携带的 agent 配置。
///
/// 只保存会随 harness 走的字段：提示词模板、工具格式、harness UID 与压缩阈值。
/// 模型 UID、推理地址、上下文长度和图片能力仍由本地条目自己决定。
#[derive(Clone, Default)]
struct ModelProfile {
    harnesses: Vec<String>,
    prompt_templater: Option<Field>,
    tool_formatter: Option<Field>,
    /// `ModelInfo.model_features` (field 6): thinking/tool capability bits.
    /// The client uses these, not only the harness UID, to decide whether to
    /// preserve reasoning across turns.
    model_features: Option<Field>,
    compaction: Option<Field>,
    /// Context window the official model's compaction thresholds were sized for.
    /// Thresholds are absolute token counts, so they cannot be copied unchanged
    /// to a local model with a different context window.
    context_window_tokens: Option<u64>,
    max_output_tokens: Option<u64>,
    default: bool,
    model_uid: String,
    /// 官方条目所属家族，用于判断显式 family 与同名官方条目是否真的冲突。
    family: HarnessFamily,
    /// 官方条目的厂商家族（Claude/Kimi/Grok/...）。`HarnessFamily` 把非
    /// DeepSeek/Codex/Gemini/SWE 都归到 Generic；显式 family 的精确匹配必须再比这一层，
    /// 否则 Kimi 模型会拿到同名 Claude 官方条目的 harness。
    vendor: ConfiguredModelFamily,
    /// `swe-2.1` 这类模型版本；只用于选择最新的自研 SWE 系列配置。
    swe_version: Option<Vec<u64>>,
}

#[derive(Default)]
pub(super) struct HarnessCatalog {
    models: HashMap<String, Vec<ModelProfile>>,
    deepseek_default: Option<ModelProfile>,
    generic_fallback: Option<ModelProfile>,
    codex_fallback: Option<ModelProfile>,
    gemini_fallback: Option<ModelProfile>,
    /// 仅用于显式 SWE 模型，或在目录里连 `strawberry-pancake` 都没有的极简测试 fixture 兜底。
    swe_fallback: Option<ModelProfile>,
}

impl HarnessCatalog {
    pub fn from_fields(fields: &[Field]) -> Result<Self> {
        let mut catalog = Self::default();
        for field in wire::all_fields(fields, 1) {
            let Some(uid) = client_model_uid(field) else {
                continue;
            };
            if is_native_model_uid(&uid) {
                continue;
            }
            let model = nested(field)?;
            let info = message(&model, 23)?;
            let harnesses = strings(&info, 20);
            let prompt_templater = wire::first_field(&info, 14).cloned();
            let tool_formatter = wire::first_field(&info, 15).cloned();
            let model_features = wire::first_field(&info, 6).cloned();
            let compaction = wire::first_field(&info, 26).cloned();
            let context_window_tokens = varint(&info, 4).filter(|tokens| *tokens > 0);
            let max_output_tokens = varint(&info, 13).filter(|tokens| *tokens > 0);
            if harnesses.is_empty()
                && prompt_templater.is_none()
                && tool_formatter.is_none()
                && model_features.is_none()
                && compaction.is_none()
            {
                continue;
            }
            // 跳过 fusion 多模型组合，避免它们污染单模型家族默认选择。
            let is_fusion = harnesses.iter().any(|harness| harness == "fusion");
            let metadata = message(&model, 30)?;
            let default = boolean(&model, 31) || boolean(&metadata, 3);
            let model_name = strings(&info, 8).into_iter().next().unwrap_or_default();
            let family = match HarnessFamily::from_model_id(&uid) {
                HarnessFamily::Generic => harnesses
                    .first()
                    .map(|harness| HarnessFamily::from_model_id(harness))
                    .unwrap_or(HarnessFamily::Generic),
                family => family,
            };
            let profile = ModelProfile {
                harnesses,
                prompt_templater,
                tool_formatter,
                model_features,
                compaction,
                context_window_tokens,
                max_output_tokens,
                default,
                model_uid: uid.clone(),
                family,
                vendor: ConfiguredModelFamily::infer_from_hints(&uid, ""),
                swe_version: swe_version(&uid, &model_name),
            };
            let mut identities = vec![uid.clone()];
            identities.extend(strings(&info, 23));
            identities.extend(strings(&metadata, 1));
            identities.sort();
            identities.dedup();
            for identity in identities {
                catalog
                    .models
                    .entry(normalize(&identity))
                    .or_default()
                    .push(profile.clone());
            }
            if is_fusion {
                continue;
            }
            let lower_uid = uid.to_ascii_lowercase();
            let lower_name = model_name.to_ascii_lowercase();
            if (lower_uid.contains("deepseek") || lower_name.contains("deepseek"))
                && better_family_profile(&profile, catalog.deepseek_default.as_ref())
            {
                catalog.deepseek_default = Some(profile.clone());
            }
            if profile
                .harnesses
                .iter()
                .any(|harness| harness == "strawberry-pancake")
                && profile.harnesses.len() == 1
                && better_family_profile(&profile, catalog.generic_fallback.as_ref())
            {
                catalog.generic_fallback = Some(profile.clone());
            }
            if profile
                .harnesses
                .iter()
                .any(|harness| harness == "gpt-5p6-codex")
                && better_family_profile(&profile, catalog.codex_fallback.as_ref())
            {
                catalog.codex_fallback = Some(profile.clone());
            }
            if profile
                .harnesses
                .iter()
                .any(|harness| harness == "gemini-3-pro")
                && better_family_profile(&profile, catalog.gemini_fallback.as_ref())
            {
                catalog.gemini_fallback = Some(profile.clone());
            }
            if profile.swe_version.is_some()
                && catalog
                    .swe_fallback
                    .as_ref()
                    .is_none_or(|current| better_swe_profile(&profile, current))
            {
                catalog.swe_fallback = Some(profile);
            }
        }
        Ok(catalog)
    }

    pub fn attach(&self, field: &Field, configured_family: ConfiguredModelFamily) -> Result<Field> {
        if !client_model_uid(field).is_some_and(|uid| is_native_model_uid(&uid)) {
            return Ok(field.clone());
        }
        let mut model = nested(field)?;
        let supports_images = wire::first_field(&model, 5)
            .and_then(|field| match field.value {
                FieldValue::Varint(value) => Some(value != 0),
                _ => None,
            })
            .unwrap_or(true);
        let Some(info_field) = model.iter_mut().find(|field| field.number == 23) else {
            return Ok(field.clone());
        };
        let mut info = nested(info_field)?;
        let model_id = strings(&info, 8).into_iter().next().unwrap_or_default();
        let key = normalize(&model_id);
        let local_context = varint(&info, 4).filter(|tokens| *tokens > 0);
        let family = HarnessFamily::resolve(configured_family, &model_id);
        // 显式指定模型家族时优先走家族分派；但同名官方条目若属于同一家族，
        // 仍应使用官方精确 harness（否则本地 gpt/claude 会被通用兜底降级）。
        let explicit_family = configured_family != ConfiguredModelFamily::Default;
        let matched_exact = self.resolve(&key).filter(|profile| {
            !explicit_family
                || (profile.family == family
                    && (profile.vendor == ConfiguredModelFamily::Default
                        || profile.vendor == configured_family))
        });
        let exact_match = matched_exact.is_some();
        let profile = matched_exact.or_else(|| match family {
            HarnessFamily::DeepSeek => self
                .deepseek_default
                .as_ref()
                .or(self.generic_fallback.as_ref())
                .or(self.swe_fallback.as_ref()),
            HarnessFamily::Codex => self
                .codex_fallback
                .as_ref()
                .or(self.generic_fallback.as_ref())
                .or(self.swe_fallback.as_ref()),
            HarnessFamily::Gemini => self
                .gemini_fallback
                .as_ref()
                .or(self.generic_fallback.as_ref())
                .or(self.swe_fallback.as_ref()),
            HarnessFamily::Swe => self
                .swe_fallback
                .as_ref()
                .or(self.generic_fallback.as_ref()),
            HarnessFamily::Generic => self
                .generic_fallback
                .as_ref()
                .or(self.swe_fallback.as_ref()),
        });
        // 本地目录以前可能带过自造的 harness UID；无论这次有没有官方 profile，
        // 都要先清掉这些字段，避免旧值继续冒充官方配置。
        info.retain(|field| !matches!(field.number, 6 | 14 | 15 | 20 | 26));
        if let Some(profile) = profile {
            apply_profile(
                &mut info,
                profile,
                local_context,
                family,
                configured_family,
                exact_match,
                supports_images,
            )?;
        }
        info_field.value = FieldValue::Bytes(wire::serialize_fields(&info)?);
        Ok(Field::bytes(1, wire::serialize_fields(&model)?))
    }

    fn resolve(&self, key: &str) -> Option<&ModelProfile> {
        let profiles = self.models.get(key)?;
        let defaults = profiles
            .iter()
            .filter(|profile| profile.default)
            .collect::<Vec<_>>();
        let candidates = if defaults.is_empty() {
            profiles.iter().collect::<Vec<_>>()
        } else {
            defaults
        };
        let first = candidates.first()?;
        if candidates
            .iter()
            .any(|profile| profile.harnesses != first.harnesses)
        {
            return None;
        }
        Some(first)
    }
}

/// 非精确同名且非 DeepSeek 家族留空最大输出时的保守上限。
///
/// 常见模型的最低输出上限远低于 65K（GPT-4o 16K、Claude 3 Opus 4K/32K）；
/// 用户在模型库显式填写 `max_completion_tokens` 时不会被这个值覆盖。
const CONSERVATIVE_MAX_OUTPUT_TOKENS: u64 = 16_384;

/// 把选中的官方 harness 字段搬到本地模型。保留本地模型自己的 UID、推理地址、
/// 上下文和模型名称；只替换会改变 agent 行为的配置。
fn apply_profile(
    info: &mut Vec<Field>,
    profile: &ModelProfile,
    local_context: Option<u64>,
    family: HarnessFamily,
    configured_family: ConfiguredModelFamily,
    exact_match: bool,
    supports_images: bool,
) -> Result<()> {
    if let Some(field) = &profile.prompt_templater {
        info.push(field.clone());
    }
    if let Some(field) = &profile.tool_formatter {
        info.push(field.clone());
    }
    if let Some(field) = filtered_model_features(
        profile.model_features.as_ref(),
        family,
        configured_family,
        exact_match,
        supports_images,
    )? {
        info.push(field);
    }
    for harness in &profile.harnesses {
        info.push(Field::bytes(20, harness));
    }
    // 只有本地模型没有显式声明 max_output_tokens 时才兜底补齐 field 13：
    // 精确同名官方模型与 DeepSeek 家族沿用匹配 profile 上限（受 local_context 约束），
    // 其余未配置家族使用保守上限 16,384（且不超过本地上下文一半），防止跨家族 384K/1M 过声明。
    if varint(info, 13).is_none() {
        let max_output = if exact_match || family == HarnessFamily::DeepSeek {
            profile
                .max_output_tokens
                .map(|limit| local_context.map_or(limit, |ctx| limit.min(ctx)))
                .or_else(|| local_context.map(|ctx| ctx.min(128_000)))
        } else {
            Some(match local_context {
                Some(ctx) => CONSERVATIVE_MAX_OUTPUT_TOKENS.min((ctx / 2).max(1)),
                None => CONSERVATIVE_MAX_OUTPUT_TOKENS,
            })
        };
        if let Some(limit) = max_output.filter(|value| *value > 0) {
            info.push(Field::varint(13, limit));
        }
    }
    if let Some(field) = &profile.compaction {
        if let Some(scaled) =
            scaled_compaction(field, profile.context_window_tokens, local_context)?
        {
            info.push(scaled);
        }
    }
    Ok(())
}

fn filtered_model_features(
    source: Option<&Field>,
    family: HarnessFamily,
    configured_family: ConfiguredModelFamily,
    exact_match: bool,
    supports_images: bool,
) -> Result<Option<Field>> {
    if family == HarnessFamily::Swe || exact_match {
        return Ok(source.cloned());
    }
    let mut enabled_bits = std::collections::BTreeSet::new();
    let has_source_features = source.is_some();
    if let Some(Field {
        value: FieldValue::Bytes(bytes),
        ..
    }) = source
    {
        for field in wire::parse_fields(bytes)? {
            if matches!(field.value, FieldValue::Varint(v) if v != 0)
                && SAFE_MODEL_FEATURES.contains(&field.number)
            {
                enabled_bits.insert(field.number);
            }
        }
    }
    enabled_bits.insert(FEATURE_ZERO_SHOT);
    enabled_bits.insert(FEATURE_TOOL_CALLS);
    enabled_bits.insert(FEATURE_THINKING);
    if family == HarnessFamily::DeepSeek || !has_source_features {
        enabled_bits.insert(FEATURE_INTERLEAVE_THINKING);
    }
    if configured_family == ConfiguredModelFamily::Claude || !has_source_features {
        enabled_bits.insert(21);
    }
    if matches!(
        configured_family,
        ConfiguredModelFamily::Kimi | ConfiguredModelFamily::Glm
    ) {
        enabled_bits.insert(25);
    }
    if configured_family == ConfiguredModelFamily::Kimi {
        enabled_bits.insert(32);
        enabled_bits.insert(33);
    }
    if supports_images {
        enabled_bits.insert(FEATURE_IMAGES);
    }
    let fields = enabled_bits
        .into_iter()
        .map(|bit| Field::varint(bit, 1))
        .collect::<Vec<_>>();
    Ok(Some(Field::bytes(6, wire::serialize_fields(&fields)?)))
}

fn better_family_profile(candidate: &ModelProfile, current: Option<&ModelProfile>) -> bool {
    let Some(current) = current else {
        return true;
    };
    let candidate_max = candidate.max_output_tokens.unwrap_or(0);
    let current_max = current.max_output_tokens.unwrap_or(0);
    if candidate_max != current_max {
        return candidate_max > current_max;
    }
    if candidate.default != current.default {
        return candidate.default;
    }
    let candidate_compaction = candidate.compaction.is_some();
    let current_compaction = current.compaction.is_some();
    if candidate_compaction != current_compaction {
        return candidate_compaction;
    }
    candidate.model_uid < current.model_uid
}

/// Cursor 的自动压缩大约发生在窗口的 84%；Devin 官方 SWE 档位保留的比例
/// 只有 70%，在 512K/600K 下会明显提前。本地模型统一使用 82%，给输出和
/// 工具结果留出余量，同时把“选多大窗口”真正用起来。
const COMPACTION_TRIGGER_PERCENT: u64 = 82;

/// Compaction thresholds are absolute token counts. The official SWE ratios
/// are too conservative for the local model's selected context, so use a
/// stable local percentage instead of copying the official 70% trigger.
fn scaled_compaction(
    field: &Field,
    source_context: Option<u64>,
    local_context: Option<u64>,
) -> Result<Option<Field>> {
    let (Some(_source), Some(local)) = (source_context, local_context) else {
        return Ok(local_context.is_none().then(|| field.clone()));
    };
    if local == 0 {
        return Ok(Some(field.clone()));
    }
    let FieldValue::Bytes(bytes) = &field.value else {
        return Ok(Some(field.clone()));
    };
    let trigger = local
        .saturating_mul(COMPACTION_TRIGGER_PERCENT)
        .saturating_div(100);
    let mut nested = wire::parse_fields(bytes)?;
    for nested_field in &mut nested {
        let FieldValue::Varint(value) = &mut nested_field.value else {
            continue;
        };
        *value = match nested_field.number {
            1 | 2 => trigger,
            3 => local,
            _ => *value,
        };
    }
    Ok(Some(Field::bytes(
        field.number,
        wire::serialize_fields(&nested)?,
    )))
}

fn better_swe_profile(candidate: &ModelProfile, current: &ModelProfile) -> bool {
    match candidate.swe_version.cmp(&current.swe_version) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => {
            if candidate.default != current.default {
                return candidate.default;
            }
            if candidate.harnesses.len() != current.harnesses.len() {
                return candidate.harnesses.len() > current.harnesses.len();
            }
            candidate.model_uid.len() < current.model_uid.len()
                || (candidate.model_uid.len() == current.model_uid.len()
                    && candidate.model_uid < current.model_uid)
        }
    }
}

/// `swe-2-high` → `[2]`；`swe-2.1` → `[2, 1]`；`swe-1-6-slow` → `[1, 6]`。
/// 只从 SWE 前缀后提取数字，避免把模型变体名里的数字当成版本。
fn swe_version(uid: &str, model_name: &str) -> Option<Vec<u64>> {
    [uid, model_name]
        .into_iter()
        .filter_map(version_after_swe)
        .max()
}

fn version_after_swe(value: &str) -> Option<Vec<u64>> {
    let lower = value.to_ascii_lowercase();
    let start = lower.find("swe")?;
    let mut numbers = Vec::new();
    let mut digits = String::new();
    for character in lower[start + 3..].chars() {
        if character.is_ascii_digit() {
            digits.push(character);
        } else if !digits.is_empty() {
            numbers.push(digits.parse().ok()?);
            digits.clear();
        }
    }
    if !digits.is_empty() {
        numbers.push(digits.parse().ok()?);
    }
    (!numbers.is_empty()).then_some(numbers)
}

pub(super) fn local_assignments(
    payload: &[u8],
    user_status: bool,
) -> Result<HashMap<String, Vec<String>>> {
    let mut fields = wire::parse_fields(payload)?;
    if user_status {
        fields = message(&message(&fields, 1)?, 33)?;
    }
    let mut assignments = HashMap::new();
    for field in wire::all_fields(&fields, 1) {
        if let Some(uid) = client_model_uid(field).filter(|uid| is_native_model_uid(uid)) {
            assignments.insert(uid, strings(&message(&nested(field)?, 23)?, 20));
        }
    }
    Ok(assignments)
}

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn nested(field: &Field) -> Result<Vec<Field>> {
    match &field.value {
        FieldValue::Bytes(bytes) => wire::parse_fields(bytes),
        _ => Err(crate::Error::Protocol(
            "Devin model metadata must be a message".into(),
        )),
    }
}

fn message(fields: &[Field], number: u32) -> Result<Vec<Field>> {
    wire::first_field(fields, number)
        .map(nested)
        .transpose()
        .map(Option::unwrap_or_default)
}

fn strings(fields: &[Field], number: u32) -> Vec<String> {
    wire::all_fields(fields, number)
        .filter_map(|field| match &field.value {
            FieldValue::Bytes(bytes) => String::from_utf8(bytes.clone()).ok(),
            _ => None,
        })
        .collect()
}

fn boolean(fields: &[Field], number: u32) -> bool {
    wire::first_field(fields, number)
        .is_some_and(|field| matches!(field.value, FieldValue::Varint(value) if value != 0))
}

fn varint(fields: &[Field], number: u32) -> Option<u64> {
    wire::first_field(fields, number).and_then(|field| match field.value {
        FieldValue::Varint(value) => Some(value),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devin::wire::{first_field, serialize_fields};

    fn official_model(uid: &str, model_name: &str, harness: &str, prompt: u64, tool: u64) -> Field {
        official_model_with_context(uid, model_name, harness, prompt, tool, 200_000)
    }

    fn official_model_with_context(
        uid: &str,
        model_name: &str,
        harness: &str,
        prompt: u64,
        tool: u64,
        context: u64,
    ) -> Field {
        Field::bytes(
            1,
            serialize_fields(&[
                Field::bytes(1, model_name),
                Field::bytes(22, uid),
                Field::bytes(
                    23,
                    serialize_fields(&[
                        Field::bytes(8, uid),
                        Field::varint(4, context),
                        Field::bytes(
                            6,
                            serialize_fields(&[
                                Field::varint(15, 1),
                                Field::varint(25, 1),
                                Field::varint(34, 1),
                            ])
                            .unwrap(),
                        ),
                        Field::varint(14, prompt),
                        Field::varint(15, tool),
                        Field::bytes(20, harness),
                        Field::bytes(
                            26,
                            serialize_fields(&[
                                Field::varint(1, 100_000),
                                Field::varint(2, 150_000),
                                Field::varint(3, 200_000),
                            ])
                            .unwrap(),
                        ),
                    ])
                    .unwrap(),
                ),
            ])
            .unwrap(),
        )
    }

    fn local_model(model_name: &str) -> Field {
        Field::bytes(
            1,
            serialize_fields(&[
                Field::bytes(1, "Local"),
                Field::bytes(22, "haxsd-byok:local"),
                Field::bytes(
                    23,
                    serialize_fields(&[Field::bytes(8, model_name)]).unwrap(),
                ),
            ])
            .unwrap(),
        )
    }

    fn local_model_with_context(model_name: &str, context: u64) -> Field {
        Field::bytes(
            1,
            serialize_fields(&[
                Field::bytes(1, "Local"),
                Field::bytes(22, "haxsd-byok:local"),
                Field::bytes(
                    23,
                    serialize_fields(&[Field::bytes(8, model_name), Field::varint(4, context)])
                        .unwrap(),
                ),
            ])
            .unwrap(),
        )
    }

    fn compaction_values(info: &[Field]) -> Vec<u64> {
        let compaction = first_field(info, 26).unwrap();
        let fields = nested(compaction).unwrap();
        [1, 2, 3]
            .into_iter()
            .filter_map(|number| version(&fields, number))
            .collect()
    }

    fn info(field: &Field) -> Vec<Field> {
        let model = nested(field).unwrap();
        nested(first_field(&model, 23).unwrap()).unwrap()
    }

    fn version(info: &[Field], number: u32) -> Option<u64> {
        first_field(info, number).and_then(|field| match field.value {
            FieldValue::Varint(value) => Some(value),
            _ => None,
        })
    }

    #[test]
    fn an_unmatched_local_model_uses_the_latest_swe_harness_config() {
        let old = official_model("swe-1-6-slow", "SWE-1.6", "old-harness", 1, 2);
        let latest = official_model("swe-2-high", "SWE-2.1", "new-harness", 14, 15);
        let payload = serialize_fields(&[old, latest]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(
                &local_model("deepseek-flash"),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        let info = info(&attached);
        assert_eq!(version(&info, 14), Some(14));
        assert_eq!(version(&info, 15), Some(15));
        assert_eq!(
            strings(&info, 20),
            vec!["new-harness".to_string()],
            "应该选择最新 SWE 系列的 harness"
        );
        assert!(
            first_field(&info, 6).is_some(),
            "模型能力位也要跟随 harness"
        );
        assert!(first_field(&info, 26).is_some(), "压缩阈值也要跟随 harness");
    }

    #[test]
    fn compaction_thresholds_scale_to_the_selected_context_window() {
        let official = official_model("swe-2-high", "SWE-2.1", "new-harness", 14, 15);
        let payload = serialize_fields(&[official]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(
                &local_model_with_context("deepseek-flash", 600_000),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        assert_eq!(
            compaction_values(&info(&attached)),
            vec![492_000, 492_000, 600_000],
            "本地模型应在窗口的 82% 触发压缩，而不是照搬官方 70%"
        );
    }

    #[test]
    fn compaction_thresholds_follow_the_selected_512k_window() {
        let official = official_model("swe-2-high", "SWE-2.1", "new-harness", 14, 15);
        let payload = serialize_fields(&[official]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(
                &local_model_with_context("deepseek-flash", 512_000),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        assert_eq!(
            compaction_values(&info(&attached)),
            vec![419_840, 419_840, 512_000]
        );
    }

    #[test]
    fn compaction_thresholds_stay_unchanged_without_a_selected_context() {
        let official = official_model("swe-2-high", "SWE-2.1", "new-harness", 14, 15);
        let payload = serialize_fields(&[official]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(
                &local_model("deepseek-flash"),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        assert_eq!(
            compaction_values(&info(&attached)),
            vec![100_000, 150_000, 200_000]
        );
    }

    #[test]
    fn compaction_is_omitted_when_the_source_context_is_unknown() {
        let official =
            official_model_with_context("swe-2-high", "SWE-2.1", "new-harness", 14, 15, 0);
        let payload = serialize_fields(&[official]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(
                &local_model_with_context("deepseek-flash", 600_000),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        assert!(first_field(&info(&attached), 26).is_none());
    }

    #[test]
    fn an_exact_official_model_match_wins_over_the_swe_fallback() {
        let exact = official_model("deepseek-flash", "DeepSeek Flash", "exact-harness", 7, 8);
        let swe = official_model("swe-2-high", "SWE-2.1", "swe-harness", 14, 15);
        let payload = serialize_fields(&[exact, swe]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(
                &local_model("deepseek-flash"),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        let info = info(&attached);
        assert_eq!(strings(&info, 20), vec!["exact-harness".to_string()]);
        assert_eq!(version(&info, 14), Some(7));
    }

    #[test]
    fn deepseek_and_unknown_models_prefer_strawberry_pancake_without_kimi_bits() {
        let swe = official_model("swe-2-1-medium", "SWE-2.1", "swe-1p6-exec", 14, 15);
        let deepseek = Field::bytes(
            1,
            serialize_fields(&[
                Field::bytes(1, "DeepSeek V4.1 Flash Max"),
                Field::bytes(22, "deepseek-v4-1-flash-1017-max"),
                Field::bytes(
                    23,
                    serialize_fields(&[
                        Field::bytes(8, "deepseek-v4-1-flash-1017-max"),
                        Field::varint(4, 1_048_576),
                        Field::varint(13, 384_000),
                        Field::bytes(
                            6,
                            serialize_fields(&[
                                Field::varint(8, 1),
                                Field::varint(11, 1),
                                Field::varint(12, 1),
                                Field::varint(15, 1),
                                Field::varint(24, 1),
                            ])
                            .unwrap(),
                        ),
                        Field::bytes(20, "strawberry-pancake"),
                    ])
                    .unwrap(),
                ),
            ])
            .unwrap(),
        );
        let codex = official_model("gpt-6-2-astra-medium", "GPT-6.2", "gpt-5p6-codex", 1, 2);
        let gemini = official_model("gemini-4-carbon-medium", "Gemini 4", "gemini-3-pro", 1, 2);
        let payload = serialize_fields(&[swe, deepseek, codex, gemini]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let ds_attached = catalog
            .attach(
                &local_model_with_context("deepseek-flash", 600_000),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        let ds_info = info(&ds_attached);
        assert_eq!(
            strings(&ds_info, 20),
            vec!["strawberry-pancake".to_string()]
        );
        assert_eq!(version(&ds_info, 13), Some(384_000));
        let ds_features = nested(first_field(&ds_info, 6).unwrap()).unwrap();
        assert!(
            first_field(&ds_features, 32).is_none(),
            "must not copy Kimi rewrite bit"
        );
        assert!(
            first_field(&ds_features, 33).is_none(),
            "must not copy Kimi tag bit"
        );
        assert!(
            first_field(&ds_features, 25).is_none(),
            "must not copy preserve_thinking bit"
        );
        assert!(first_field(&ds_features, 15).is_some());
        assert!(first_field(&ds_features, 24).is_some());

        let unknown_attached = catalog
            .attach(
                &local_model("my-custom-model"),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        assert_eq!(
            strings(&info(&unknown_attached), 20),
            vec!["strawberry-pancake".to_string()]
        );

        let gpt_attached = catalog
            .attach(&local_model("gpt-6-custom"), ConfiguredModelFamily::Default)
            .unwrap();
        assert_eq!(
            strings(&info(&gpt_attached), 20),
            vec!["gpt-5p6-codex".to_string()]
        );

        let gem_attached = catalog
            .attach(
                &local_model("gemini-3.5-pro"),
                ConfiguredModelFamily::Default,
            )
            .unwrap();
        assert_eq!(
            strings(&info(&gem_attached), 20),
            vec!["gemini-3-pro".to_string()]
        );

        let swe_attached = catalog
            .attach(&local_model("swe-2-custom"), ConfiguredModelFamily::Default)
            .unwrap();
        assert_eq!(
            strings(&info(&swe_attached), 20),
            vec!["swe-1p6-exec".to_string()]
        );

        // 中转站匿名模型 ID 配合显式模型系列应精准命中对应家族的官方 harness。
        let relay_openai = catalog
            .attach(
                &local_model("relay-alias-01"),
                ConfiguredModelFamily::OpenAi,
            )
            .unwrap();
        assert_eq!(
            strings(&info(&relay_openai), 20),
            vec!["gpt-5p6-codex".to_string()]
        );

        let relay_gemini = catalog
            .attach(
                &local_model("relay-alias-02"),
                ConfiguredModelFamily::Gemini,
            )
            .unwrap();
        assert_eq!(
            strings(&info(&relay_gemini), 20),
            vec!["gemini-3-pro".to_string()]
        );

        let relay_deepseek = catalog
            .attach(
                &local_model("relay-alias-03"),
                ConfiguredModelFamily::DeepSeek,
            )
            .unwrap();
        assert_eq!(
            strings(&info(&relay_deepseek), 20),
            vec!["strawberry-pancake".to_string()]
        );
        assert_eq!(version(&info(&relay_deepseek), 13), Some(384_000));

        // 1. P1-3: 非 DeepSeek 且非精确同名模型，留空 max_output 时应使用保守上限 16_384（且不超过本地上下文一半）。
        let relay_gemini_full = catalog
            .attach(
                &local_model_with_context("gemini-custom-relay", 1_000_000),
                ConfiguredModelFamily::Gemini,
            )
            .unwrap();
        assert_eq!(version(&info(&relay_gemini_full), 13), Some(16_384));
        let relay_gemini_small = catalog
            .attach(
                &local_model_with_context("gemini-custom-small", 64_000),
                ConfiguredModelFamily::Gemini,
            )
            .unwrap();
        assert_eq!(version(&info(&relay_gemini_small), 13), Some(16_384));

        // 2. P2-25: 显式指定模型家族优先于同名官方条目。
        let explicit_gpt = catalog
            .attach(
                &local_model("gemini-4-carbon-medium"),
                ConfiguredModelFamily::OpenAi,
            )
            .unwrap();
        assert_eq!(
            strings(&info(&explicit_gpt), 20),
            vec!["gpt-5p6-codex".to_string()]
        );
        assert_eq!(version(&info(&explicit_gpt), 13), Some(16_384));

        // 3. P2-12: Claude 显式家族保留平行工具调用位(21)；Kimi/GLM 保留 25；Kimi 保留 32/33；非 DeepSeek 不强行塞 24。
        let claude_attached = catalog
            .attach(
                &local_model("claude-opus-relay"),
                ConfiguredModelFamily::Claude,
            )
            .unwrap();
        let claude_features = nested(first_field(&info(&claude_attached), 6).unwrap()).unwrap();
        assert!(first_field(&claude_features, 21).is_some());
        assert!(first_field(&claude_features, 25).is_none());

        let kimi_attached = catalog
            .attach(&local_model("kimi-k2"), ConfiguredModelFamily::Kimi)
            .unwrap();
        let kimi_features = nested(first_field(&info(&kimi_attached), 6).unwrap()).unwrap();
        assert!(first_field(&kimi_features, 25).is_some());
        assert!(first_field(&kimi_features, 32).is_some());
        assert!(first_field(&kimi_features, 33).is_some());

        // 4. P2-11: exact_match 存在多 harness 冲突导致 resolve 返回 None 时，回落到家族默认档而非留空 harness。
        let ambig_a = official_model("ambig-model", "Ambig", "gpt-5p6-codex", 1, 2);
        let ambig_b = official_model("ambig-model", "Ambig", "gemini-3-pro", 1, 2);
        let ambig_fallback =
            official_model("gpt-6-2-astra-medium", "GPT-6.2", "gpt-5p6-codex", 1, 2);
        let ambig_fields =
            wire::parse_fields(&serialize_fields(&[ambig_a, ambig_b, ambig_fallback]).unwrap())
                .unwrap();
        let ambig_catalog = HarnessCatalog::from_fields(&ambig_fields).unwrap();
        let mut ambig_local = local_model("ambig-model");
        if let FieldValue::Bytes(mut m) = ambig_local.value {
            let mut m_fields = wire::parse_fields(&m).unwrap();
            let info_field = m_fields.iter_mut().find(|f| f.number == 23).unwrap();
            info_field.value =
                FieldValue::Bytes(serialize_fields(&[Field::bytes(8, "ambig-model")]).unwrap());
            m = serialize_fields(&m_fields).unwrap();
            ambig_local = Field::bytes(1, m);
        }
        let attached_ambig = ambig_catalog
            .attach(&ambig_local, ConfiguredModelFamily::OpenAi)
            .unwrap();
        assert_eq!(
            strings(&info(&attached_ambig), 20),
            vec!["gpt-5p6-codex".to_string()]
        );
    }

    #[test]
    fn explicit_family_does_not_take_another_generic_vendors_exact_harness() {
        // 两个条目都属于 HarnessFamily::Generic；只比 HarnessFamily 会把 Claude 条目
        // 当成 Kimi 的精确匹配。vendor 层必须把两者分开。
        let claude = official_model(
            "zzz-claude-sonnet-4-5",
            "Claude Sonnet",
            "claude-harness",
            7,
            8,
        );
        let kimi = official_model("aaa-kimi-k2", "Kimi K2", "strawberry-pancake", 1, 2);
        let payload = serialize_fields(&[claude, kimi]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(
                &local_model("zzz-claude-sonnet-4-5"),
                ConfiguredModelFamily::Kimi,
            )
            .unwrap();
        let info = info(&attached);
        assert_eq!(
            strings(&info, 20),
            vec!["strawberry-pancake".to_string()],
            "显式 Kimi 家族不得套用同名 Claude 官方条目的 harness"
        );
        assert_eq!(
            version(&info, 14),
            Some(1),
            "应回落到通用条目，而不是 Claude 条目"
        );
        let features = nested(first_field(&info, 6).unwrap()).unwrap();
        assert!(first_field(&features, 25).is_some());
        assert!(first_field(&features, 32).is_some());
        assert!(first_field(&features, 33).is_some());
    }

    #[test]
    fn non_deepseek_local_model_without_a_configured_limit_gets_the_conservative_cap() {
        let gemini = Field::bytes(
            1,
            serialize_fields(&[
                Field::bytes(1, "Gemini 4"),
                Field::bytes(22, "gemini-4-carbon-medium"),
                Field::bytes(
                    23,
                    serialize_fields(&[
                        Field::bytes(8, "gemini-4-carbon-medium"),
                        Field::varint(4, 1_000_000),
                        Field::varint(13, 1_000_000),
                        Field::bytes(6, serialize_fields(&[Field::varint(15, 1)]).unwrap()),
                        Field::varint(14, 1),
                        Field::varint(15, 2),
                        Field::bytes(20, "gemini-3-pro"),
                    ])
                    .unwrap(),
                ),
            ])
            .unwrap(),
        );
        let fields = wire::parse_fields(&serialize_fields(&[gemini]).unwrap()).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(
                &local_model_with_context("local-gemini", 600_000),
                ConfiguredModelFamily::Gemini,
            )
            .unwrap();
        assert_eq!(
            version(&info(&attached), 13),
            Some(16_384),
            "非 DeepSeek 家族不得继承官方 Gemini 的 1M 输出上限"
        );
    }

    #[test]
    fn explicit_same_family_keeps_the_exact_official_harness() {
        let exact = official_model("gpt-6.2", "GPT-6.2", "custom-harness", 7, 8);
        let fallback = official_model("gpt-6.2-codex", "GPT-6.2", "gpt-5p6-codex", 1, 2);
        let payload = serialize_fields(&[exact, fallback]).unwrap();
        let fields = wire::parse_fields(&payload).unwrap();
        let catalog = HarnessCatalog::from_fields(&fields).unwrap();

        let attached = catalog
            .attach(&local_model("gpt-6.2"), ConfiguredModelFamily::OpenAi)
            .unwrap();
        let info = info(&attached);
        assert_eq!(
            strings(&info, 20),
            vec!["custom-harness".to_string()],
            "显式 family 与同名官方条目同家族时，不应被家族兜底降级"
        );
        assert_eq!(version(&info, 14), Some(7));
    }
}
