//! `fetchAvailableModels` 目录注入。

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::model::{AntigravityModel, LevelDefinition};
use super::slots::{slot_name, used_slots, SlotAllocator};

/// 目录条目里 `maxTokens` 给输出预留的保守下限。
///
/// 官方语义尚未证实（见 `open-questions.md`）；这里沿用既有产品的取值，只影响目录
/// 展示与客户端预算估算，不改变真实请求。模型没配置输出上限时只按这个下限预留
/// （`maxOutputTokens` 也取同一值），不再编造 65,536；配置了上限的模型仍按
/// `context + max(max_output, 下限)` 计算。
const HOST_OUTPUT_RESERVE: u64 = 40_000;

const ORCHESTRATOR_PLACEHOLDER_KEY: &str = "gemini-pro-orchestrator";

/// 把宿主模型注入 `fetchAvailableModels` 响应，返回新增的目录键。
///
/// 原生条目原样保留；槽位耗尽时跳过该模型，不覆盖已有目录。
pub fn inject_models(
    doc: &mut Value,
    models: &[AntigravityModel],
    slots: &mut SlotAllocator,
) -> Vec<String> {
    let Some(root) = doc.as_object_mut() else {
        return Vec::new();
    };
    let mut live = HashSet::new();
    let mut added = Vec::new();
    if !models
        .iter()
        .any(|model| !model.wire_id.trim().is_empty() && !model.display_name.trim().is_empty())
    {
        slots.release_unused(&live);
        return added;
    }

    let mut used = root
        .get("models")
        .map(used_slots)
        .unwrap_or_else(HashSet::new);
    let mut entries: Vec<(String, Value)> = Vec::new();
    let mut groups: Vec<(String, Value)> = Vec::new();
    let mut orchestrator: Option<(&AntigravityModel, u64)> = None;

    for model in models {
        if model.wire_id.trim().is_empty() || model.display_name.trim().is_empty() {
            continue;
        }
        // 没有可信的上下文窗口就不注入：`maxTokens` 会被客户端当成预算依据，缺失时
        // 编造 200k 默认值（再加输出预留）会让压缩时机彻底失真。
        let Some(context_window_tokens) = model.publishable_context_window() else {
            tracing::warn!(
                wire_id = %model.wire_id,
                configured = ?model.context_window_tokens,
                "skipping Antigravity catalog model without a valid context window (4096..=10000000 tokens)"
            );
            continue;
        };
        let base_key = model.catalog_key();

        if model.exposes_variants() {
            let levels = model.exposed_levels();
            let default = model.default_suffix();
            let mut keys = Vec::new();
            let mut default_key = None;
            let mut group_levels = Vec::new();
            for level in &levels {
                let variant_key = format!("{base_key}-{}", level.suffix);
                let Some(slot) = slots.assign(&variant_key, &used) else {
                    continue;
                };
                used.insert(slot);
                live.insert(variant_key.clone());
                let display = format!("{} ({})", model.display_name, level.display);
                entries.push((
                    variant_key.clone(),
                    build_entry(
                        slot,
                        model,
                        &display,
                        &format!("{}@{}", model.wire_id, level.suffix),
                        (level.suffix != "off").then_some(level.number),
                        context_window_tokens,
                    ),
                ));
                if default == Some(level.suffix) {
                    default_key = Some(variant_key.clone());
                } else {
                    keys.push(variant_key);
                }
                group_levels.push(json!({
                    "thinkingSuffix": level.suffix,
                    "thinkingDisplayName": level.display,
                }));
            }
            if let Some(default_key) = default_key {
                keys.insert(0, default_key);
            }
            if !keys.is_empty() {
                added.extend(keys);
                groups.push((
                    base_key,
                    json!({
                        "displayName": model.display_name,
                        "defaultThinkingSuffix": default,
                        "supportedThinkingLevels": group_levels,
                    }),
                ));
                if model.orchestrator && orchestrator.is_none() {
                    orchestrator = Some((model, context_window_tokens));
                }
            }
        } else {
            let Some(slot) = slots.assign(&base_key, &used) else {
                continue;
            };
            used.insert(slot);
            live.insert(base_key.clone());
            let level = model.default_suffix();
            let wire = match level {
                Some(level) => format!("{}@{level}", model.wire_id),
                None => model.wire_id.clone(),
            };
            let number = level
                .filter(|&suffix| suffix != "off")
                .and_then(LevelDefinition::by_suffix)
                .map(|level| level.number);
            entries.push((
                base_key.clone(),
                build_entry(
                    slot,
                    model,
                    &model.display_name,
                    &wire,
                    number,
                    context_window_tokens,
                ),
            ));
            added.push(base_key);
            if model.orchestrator && orchestrator.is_none() {
                orchestrator = Some((model, context_window_tokens));
            }
        }
    }

    if let Some((model, context_window_tokens)) = orchestrator {
        let occupied = root
            .get("models")
            .and_then(Value::as_object)
            .is_some_and(|models| models.contains_key(ORCHESTRATOR_PLACEHOLDER_KEY));
        if !occupied {
            let pseudo = format!("{}@orchestrator", model.wire_id);
            if let Some(slot) = slots.assign(&pseudo, &used) {
                used.insert(slot);
                live.insert(pseudo);
                let level = model.default_suffix();
                let wire = match level {
                    Some(level) => format!("{}@{level}", model.wire_id),
                    None => model.wire_id.clone(),
                };
                let number = level
                    .filter(|&suffix| suffix != "off")
                    .and_then(LevelDefinition::by_suffix)
                    .map(|level| level.number);
                let mut entry = build_entry(
                    slot,
                    model,
                    "Orchestrator",
                    &wire,
                    number,
                    context_window_tokens,
                );
                entry["recommended"] = json!(false);
                entries.push((ORCHESTRATOR_PLACEHOLDER_KEY.to_owned(), entry));
                added.push(ORCHESTRATOR_PLACEHOLDER_KEY.to_owned());
            }
        }
    }

    if added.is_empty() {
        slots.release_unused(&live);
        return added;
    }

    ensure_object(root, "models");
    ensure_object(root, "groupedModels");
    if let Some(map) = root.get_mut("models").and_then(Value::as_object_mut) {
        for (key, entry) in entries {
            map.insert(key, entry);
        }
    }
    if let Some(map) = root.get_mut("groupedModels").and_then(Value::as_object_mut) {
        for (key, group) in groups {
            map.insert(key, group);
        }
    }

    slots.release_unused(&live);
    let sort_keys: Vec<String> = added
        .iter()
        .filter(|key| key.as_str() != ORCHESTRATOR_PLACEHOLDER_KEY)
        .cloned()
        .collect();
    if !sort_keys.is_empty() {
        append_to_agent_model_sorts(root, &sort_keys);
    }
    added
}

fn ensure_object(root: &mut Map<String, Value>, key: &str) {
    if !root.get(key).is_some_and(Value::is_object) {
        root.insert(key.to_owned(), Value::Object(Map::new()));
    }
}

fn build_entry(
    slot: u32,
    model: &AntigravityModel,
    display: &str,
    wire: &str,
    thinking_level: Option<u32>,
    context: u64,
) -> Value {
    let max_output = model.max_output_tokens;
    let output_reserve = max_output.unwrap_or(0).max(HOST_OUTPUT_RESERVE);
    let catalog_max = context + output_reserve;
    let advertised_output = max_output.unwrap_or(HOST_OUTPUT_RESERVE);
    let thinking_enabled = model.is_reasoning() && thinking_level.is_some();

    let mut mime = Map::new();
    mime.insert("text/plain".to_owned(), json!(true));
    if model.supports_images {
        for kind in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            mime.insert(kind.to_owned(), json!(true));
        }
    }
    if model.supports_video {
        mime.insert("video/mp4".to_owned(), json!(true));
    }
    if model.supports_pdf {
        mime.insert("application/pdf".to_owned(), json!(true));
    }

    let mut entry = json!({
        "model": slot_name(slot),
        "displayName": display,
        "modelUrl": format!("gemini-api://{wire}"),
        "maxTokens": catalog_max,
        "maxOutputTokens": advertised_output,
        "recommended": true,
        "supportsThinking": thinking_enabled,
        "supportsThoughtCirculation": thinking_enabled,
        "supportsImages": model.supports_images,
        "supportsVideo": model.supports_video,
        "supportsPdf": model.supports_pdf,
        "supportedMimeTypes": mime,
        "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
        "modelProvider": "MODEL_PROVIDER_GOOGLE",
        "toolFormatterType": "TOOL_FORMATTER_TYPE_NONE",
        "quotaInfo": { "remainingFraction": 1.0 },
    });
    if let Some(thinking_level) = thinking_level.filter(|_| model.is_reasoning()) {
        entry["thinkingLevel"] = json!(thinking_level);
    }
    entry
}

/// 把新增键追加进 `agentModelSorts` 的 Recommended 组。
fn append_to_agent_model_sorts(root: &mut Map<String, Value>, keys: &[String]) {
    let Some(sorts) = root
        .get_mut("agentModelSorts")
        .and_then(Value::as_array_mut)
    else {
        root.insert(
            "agentModelSorts".to_owned(),
            json!([{
                "displayName": "Recommended",
                "groups": [{ "displayName": "Models", "modelIds": keys }],
            }]),
        );
        return;
    };

    if sorts.is_empty() {
        sorts.push(json!({
            "displayName": "Recommended",
            "groups": [{ "displayName": "Models", "modelIds": keys }],
        }));
        return;
    }

    let index = sorts
        .iter()
        .position(|entry| {
            entry
                .get("displayName")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case("recommended"))
        })
        .unwrap_or(0);
    let Some(target) = sorts[index].as_object_mut() else {
        return;
    };
    let Some(groups) = target.get_mut("groups").and_then(Value::as_array_mut) else {
        target.insert(
            "groups".to_owned(),
            json!([{ "displayName": "Models", "modelIds": keys }]),
        );
        return;
    };
    if groups.is_empty() {
        groups.push(json!({ "displayName": "Models", "modelIds": keys }));
        return;
    }
    let Some(group) = groups[0].as_object_mut() else {
        return;
    };
    let Some(ids) = group.get_mut("modelIds").and_then(Value::as_array_mut) else {
        group.insert("modelIds".to_owned(), json!(keys));
        return;
    };
    let existing: HashSet<String> = ids
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    for key in keys {
        if !existing.contains(key) {
            ids.push(json!(key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity::ThinkingLevels;

    fn reasoning_model() -> AntigravityModel {
        AntigravityModel {
            wire_id: "abc".into(),
            display_name: "Host Model".into(),
            context_window_tokens: Some(200_000),
            max_output_tokens: Some(8_192),
            supports_images: true,
            supports_video: false,
            supports_pdf: false,
            thinking: Some(ThinkingLevels::new(
                ["low", "medium", "high", "xhigh"],
                Some("high"),
            )),
            orchestrator: true,
            executor: true,
        }
    }

    fn native_catalog() -> Value {
        json!({
            "models": { "gemini-x": { "model": "MODEL_PLACEHOLDER_M10" } },
            "groupedModels": { "gemini-x": { "displayName": "Gemini X" } }
        })
    }

    #[test]
    fn injects_reasoning_variants_with_default_first() {
        let mut doc = native_catalog();
        let mut slots = SlotAllocator::default_range();
        let added = inject_models(&mut doc, &[reasoning_model()], &mut slots);

        assert_eq!(
            added,
            [
                "haxsd/abc-high",
                "haxsd/abc-low",
                "haxsd/abc-medium",
                "haxsd/abc-xhigh",
                "gemini-pro-orchestrator",
            ]
        );
        assert_eq!(
            doc["models"]["haxsd/abc-low"]["model"],
            "MODEL_PLACEHOLDER_M334"
        );
        assert_eq!(
            doc["models"]["haxsd/abc-high"]["model"],
            "MODEL_PLACEHOLDER_M336"
        );
        assert_eq!(
            doc["models"]["haxsd/abc-high"]["modelUrl"],
            "gemini-api://abc@high"
        );
        assert_eq!(
            doc["groupedModels"]["haxsd/abc"]["defaultThinkingSuffix"],
            "high"
        );
        assert_eq!(
            doc["groupedModels"]["haxsd/abc"]["supportedThinkingLevels"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(
            doc["agentModelSorts"][0]["groups"][0]["modelIds"][0],
            "haxsd/abc-high"
        );
        assert!(doc["models"]["gemini-x"].is_object(), "原生条目必须保留");
        assert_eq!(
            doc["models"]["gemini-pro-orchestrator"]["recommended"],
            false
        );
        let sort_ids = doc["agentModelSorts"][0]["groups"][0]["modelIds"]
            .as_array()
            .unwrap();
        assert!(
            !sort_ids.iter().any(|id| id == "gemini-pro-orchestrator"),
            "gemini-pro-orchestrator 占位符不能进入 agentModelSorts: {sort_ids:?}"
        );
    }

    #[test]
    fn default_falls_back_to_first_exposed_level_when_high_is_missing() {
        let mut model = reasoning_model();
        model.thinking = Some(ThinkingLevels::new(["off", "low"], Some("high")));
        let mut doc = json!({ "models": {} });
        inject_models(&mut doc, &[model], &mut SlotAllocator::default_range());

        assert_eq!(
            doc["groupedModels"]["haxsd/abc"]["defaultThinkingSuffix"],
            "low"
        );
        assert!(doc["models"]["haxsd/abc-low"].is_object());
        let off = &doc["models"]["haxsd/abc-off"];
        assert!(off.is_object(), "显式提供的 off 档位仍应出现在目录里");
        assert_eq!(off["supportsThinking"], false);
        assert_eq!(off["supportsThoughtCirculation"], false);
        assert!(off.get("thinkingLevel").is_none());
        assert!(doc["models"].get("haxsd/abc-high").is_none());
    }

    #[test]
    fn non_reasoning_models_stay_a_single_entry() {
        let mut model = reasoning_model();
        model.thinking = None;
        model.supports_video = true;
        model.supports_pdf = true;
        let mut doc = json!({ "models": {} });
        let added = inject_models(&mut doc, &[model], &mut SlotAllocator::default_range());

        assert_eq!(added, ["haxsd/abc", "gemini-pro-orchestrator"]);
        let entry = &doc["models"]["haxsd/abc"];
        assert_eq!(entry["modelUrl"], "gemini-api://abc");
        assert_eq!(entry["supportsThinking"], false);
        assert!(entry.get("thinkingLevel").is_none());
        assert_eq!(entry["supportedMimeTypes"]["video/mp4"], true);
        assert_eq!(entry["supportedMimeTypes"]["application/pdf"], true);
        assert!(doc["groupedModels"].get("haxsd/abc").is_none());
    }

    #[test]
    fn skips_models_when_the_slot_range_is_exhausted() {
        let mut model = reasoning_model();
        model.wire_id = "only".into();
        let mut slots = SlotAllocator::new(334, 334);
        let mut doc = json!({
            "models": { "native": { "model": "MODEL_PLACEHOLDER_M334" } }
        });
        let added = inject_models(&mut doc, &[model], &mut slots);
        assert!(added.is_empty());
        assert!(doc["models"].get("haxsd/only-high").is_none());
        assert!(doc.get("agentModelSorts").is_none());
    }

    #[test]
    fn empty_input_does_not_touch_the_document() {
        let mut doc = json!({ "models": {} });
        let before = doc.clone();
        let added = inject_models(&mut doc, &[], &mut SlotAllocator::default_range());
        assert!(added.is_empty());
        assert_eq!(doc, before);
    }

    #[test]
    fn empty_models_release_previously_assigned_slots() {
        let mut slots = SlotAllocator::default_range();
        let mut doc = json!({ "models": {} });
        inject_models(&mut doc, &[reasoning_model()], &mut slots);
        assert!(slots.get("haxsd/abc-high").is_some());
        let mut empty_doc =
            json!({ "models": { "native": { "model": "MODEL_PLACEHOLDER_M334" } } });
        let before = empty_doc.clone();
        let added = inject_models(&mut empty_doc, &[], &mut slots);
        assert!(added.is_empty());
        assert_eq!(empty_doc, before);
        assert!(slots.get("haxsd/abc-high").is_none());
        assert!(slots.get("gemini-pro-orchestrator").is_none());
    }

    #[test]
    fn skips_models_without_a_trustworthy_context_window() {
        let mut missing = reasoning_model();
        missing.wire_id = "missing".into();
        missing.context_window_tokens = None;

        let mut too_small = reasoning_model();
        too_small.wire_id = "too-small".into();
        too_small.context_window_tokens = Some(1_000);

        let mut too_large = reasoning_model();
        too_large.wire_id = "too-large".into();
        too_large.context_window_tokens =
            Some(crate::antigravity::model::MAX_CONTEXT_WINDOW_TOKENS + 1);

        let mut doc = json!({ "models": {} });
        let added = inject_models(
            &mut doc,
            &[missing, too_small, too_large],
            &mut SlotAllocator::default_range(),
        );
        assert!(added.is_empty(), "缺窗口/越界模型不能进目录: {added:?}");
        assert!(doc["models"].as_object().unwrap().is_empty());
        assert!(doc.get("groupedModels").is_none());
        assert!(doc.get("agentModelSorts").is_none());
    }

    #[test]
    fn max_tokens_follow_context_plus_output_reserve() {
        let mut doc = json!({ "models": {} });
        inject_models(
            &mut doc,
            &[reasoning_model()],
            &mut SlotAllocator::default_range(),
        );
        let entry = &doc["models"]["haxsd/abc-high"];
        assert_eq!(entry["maxTokens"], 240_000, "200k 上下文 + 40k 输出下限");
        assert_eq!(entry["maxOutputTokens"], 8_192);

        let mut unbounded = reasoning_model();
        unbounded.wire_id = "unbounded".into();
        unbounded.thinking = None;
        unbounded.max_output_tokens = None;
        let mut doc = json!({ "models": {} });
        inject_models(&mut doc, &[unbounded], &mut SlotAllocator::default_range());
        let entry = &doc["models"]["haxsd/unbounded"];
        assert_eq!(entry["maxTokens"], 240_000);
        assert_eq!(entry["maxOutputTokens"], 40_000);
    }

    /// 变体模型只在具体档位上占槽位：`base_key` 是分组键，不是目录条目。
    /// 若把 `base_key` 记成 live，槽位注册表会永久保留一个永不渲染的条目。
    #[test]
    fn variant_models_do_not_reserve_the_base_key_slot() {
        let mut slots = SlotAllocator::default_range();
        let mut doc = json!({ "models": {} });
        inject_models(&mut doc, &[reasoning_model()], &mut slots);

        assert!(
            doc["models"].get("haxsd/abc").is_none(),
            "变体模型没有 base 条目"
        );
        assert!(
            slots.get("haxsd/abc").is_none(),
            "base key 不能进槽位注册表: {:?}",
            slots.snapshot()
        );
        assert_eq!(slots.get("haxsd/abc-high"), Some(336));

        // 换成一个不暴露档位的模型后，旧档位槽位要被回收。
        let mut plain = reasoning_model();
        plain.thinking = None;
        let mut doc = json!({ "models": {} });
        inject_models(&mut doc, &[plain], &mut slots);
        assert!(slots.get("haxsd/abc-high").is_none());
        assert!(slots.get("haxsd/abc").is_some());
    }
}
