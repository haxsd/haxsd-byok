//! `orchestrator-model-roles` 角色开关注入。
//!
//! 官方把角色配置放在实验开关的 JSON 字符串里：`flags[]`（`listExperiments`）或
//! `experimentConfig.experimentFlags[]`（AICode `fetchConfig`）。键必须是目录基础键
//! （不带档位后缀），因为客户端会先剥掉后缀再匹配。

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::model::AntigravityModel;

const FLAG_NAME: &str = "orchestrator-model-roles";
const SELECTION_FLAG_NAME: &str = "enable-orchestrator-model-selection";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Orchestrator,
    Executor,
}

/// 某个角色可用的目录基础键。
///
/// 客户端只会剥离 `-(low|medium|high|xhigh|max)$` 后缀；若模型暴露了 `-off` 变体，
/// `-off` 需要一起放进角色键集合中才能被角色开关命中。
pub fn role_keys(models: &[AntigravityModel], role: Role) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    for model in models {
        if model.wire_id.trim().is_empty() || model.display_name.trim().is_empty() {
            continue;
        }
        let allowed = match role {
            Role::Orchestrator => model.orchestrator,
            Role::Executor => model.executor,
        };
        if !allowed {
            continue;
        }
        let key = model.catalog_key();
        if seen.insert(key.clone()) {
            keys.push(key.clone());
        }
        if model.exposes_variants()
            && model
                .thinking
                .as_ref()
                .is_some_and(|thinking| thinking.levels().contains(&"off"))
        {
            let off_key = format!("{key}-off");
            if seen.insert(off_key.clone()) {
                keys.push(off_key);
            }
        }
    }
    keys
}

/// 注入 `listExperiments` 的 `flags`。
///
/// `lead` 为真时宿主模型排在原生键前面，否则追加在末尾；原生键和未知字段都保留。
pub fn inject_experiments(doc: &mut Value, models: &[AntigravityModel], lead: bool) -> bool {
    if role_keys(models, Role::Orchestrator).is_empty()
        && role_keys(models, Role::Executor).is_empty()
    {
        return false;
    }
    let Some(root) = doc.as_object_mut() else {
        return false;
    };
    let flags = root.entry("flags").or_insert_with(|| json!([]));
    inject_flags(flags, models, lead, false)
}

/// 注入 AICode `fetchConfig` 的 `experimentConfig.experimentFlags`。
///
/// 同时接受 camelCase 与 snake_case 两种信封；未知字段不碰。
pub fn inject_ai_code_config(doc: &mut Value, models: &[AntigravityModel], lead: bool) -> bool {
    if role_keys(models, Role::Orchestrator).is_empty()
        && role_keys(models, Role::Executor).is_empty()
    {
        return false;
    }
    let Some(root) = doc.as_object_mut() else {
        return false;
    };
    let experiment_key = if root.contains_key("experiment_config") {
        "experiment_config"
    } else {
        "experimentConfig"
    };
    let Some(experiment) = root
        .entry(experiment_key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
    else {
        return false;
    };
    let flags_key = if experiment.contains_key("experiment_flags") {
        "experiment_flags"
    } else if experiment.contains_key("experimentFlags") {
        "experimentFlags"
    } else if experiment_key == "experiment_config" {
        "experiment_flags"
    } else {
        "experimentFlags"
    };
    let snake_case = experiment_key == "experiment_config" || flags_key == "experiment_flags";
    let flags = experiment.entry(flags_key).or_insert_with(|| json!([]));
    inject_flags(flags, models, lead, snake_case)
}

fn inject_flags(
    flags: &mut Value,
    models: &[AntigravityModel],
    lead: bool,
    snake_case: bool,
) -> bool {
    let Some(list) = flags.as_array_mut() else {
        return false;
    };

    let ours_orchestrators = role_keys(models, Role::Orchestrator);
    let ours_executors = role_keys(models, Role::Executor);
    if ours_orchestrators.is_empty() && ours_executors.is_empty() {
        return false;
    }

    let existing = list
        .iter()
        .position(|flag| flag.get("name").and_then(Value::as_str) == Some(FLAG_NAME));

    let mut payload = match existing {
        Some(index) => {
            let Some(flag) = list[index].as_object() else {
                return false;
            };
            let Some(key) = flag_value_key(flag) else {
                return false;
            };
            let Some(raw) = flag.get(key).and_then(Value::as_str) else {
                return false;
            };
            let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(raw) else {
                return false;
            };
            payload
        }
        None => Map::new(),
    };

    let native_orchestrators = string_list(payload.get("orchestrators"));
    let native_executors = string_list(payload.get("executors"));
    let merged_orchestrators = merge_role_keys(native_orchestrators, ours_orchestrators, lead);
    let merged_executors = merge_role_keys(native_executors, ours_executors, lead);
    payload.insert("orchestrators".to_owned(), json!(merged_orchestrators));
    payload.insert("executors".to_owned(), json!(merged_executors));
    let encoded =
        serde_json::to_string(&Value::Object(payload)).unwrap_or_else(|_| "{}".to_owned());

    let default_string_key = if snake_case {
        "string_value"
    } else {
        "stringValue"
    };
    match existing {
        Some(index) => {
            let key = list[index]
                .as_object()
                .and_then(flag_value_key)
                .unwrap_or(default_string_key);
            if let Some(flag) = list[index].as_object_mut() {
                flag.insert(key.to_owned(), Value::String(encoded));
            }
        }
        None => list.push(json!({
            "name": FLAG_NAME,
            default_string_key: encoded,
        })),
    }

    enable_selection_flag(list, snake_case);
    true
}

fn enable_selection_flag(list: &mut Vec<Value>, snake_case: bool) {
    let default_bool_key = if snake_case {
        "bool_value"
    } else {
        "boolValue"
    };
    if let Some(flag) = list
        .iter_mut()
        .find(|flag| flag.get("name").and_then(Value::as_str) == Some(SELECTION_FLAG_NAME))
    {
        if let Some(object) = flag.as_object_mut() {
            let key = if object.contains_key("boolValue") {
                "boolValue"
            } else if object.contains_key("bool_value") {
                "bool_value"
            } else {
                default_bool_key
            };
            object.insert(key.to_owned(), json!(true));
        }
        return;
    }
    list.push(json!({
        "name": SELECTION_FLAG_NAME,
        default_bool_key: true,
    }));
}

fn flag_value_key(flag: &Map<String, Value>) -> Option<&'static str> {
    if flag.contains_key("stringValue") {
        Some("stringValue")
    } else if flag.contains_key("string_value") {
        Some("string_value")
    } else {
        None
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn merge_role_keys(native: Vec<String>, ours: Vec<String>, lead: bool) -> Vec<String> {
    let (mut merged, tail) = if lead { (ours, native) } else { (native, ours) };
    for key in tail {
        if !merged.contains(&key) {
            merged.push(key);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity::ThinkingLevels;

    fn model() -> AntigravityModel {
        AntigravityModel {
            wire_id: "abc".into(),
            display_name: "Host Model".into(),
            context_window_tokens: None,
            max_output_tokens: None,
            supports_images: false,
            supports_video: false,
            supports_pdf: false,
            thinking: Some(ThinkingLevels::new(["high"], None)),
            orchestrator: true,
            executor: true,
        }
    }

    fn roles(flag: &Value) -> Value {
        serde_json::from_str(flag["stringValue"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn writes_a_new_flag_without_a_suffix() {
        let mut doc = json!({});
        assert!(inject_experiments(&mut doc, &[model()], true));
        let flag = &doc["flags"][0];
        assert_eq!(flag["name"], "orchestrator-model-roles");
        assert_eq!(roles(flag)["orchestrators"][0], "haxsd/abc");
        assert_eq!(roles(flag)["executors"][0], "haxsd/abc");
    }

    #[test]
    fn preserves_native_roles_and_unknown_keys() {
        let native = json!({
            "orchestrators": ["gemini-4-neon"],
            "executors": ["gemini-4-hydrogen"],
            "futureKey": { "x": 1 }
        })
        .to_string();
        let mut doc =
            json!({ "flags": [{ "name": "orchestrator-model-roles", "stringValue": native }] });
        assert!(inject_experiments(&mut doc, &[model()], true));
        let payload = roles(&doc["flags"][0]);
        assert_eq!(payload["orchestrators"][0], "haxsd/abc");
        assert_eq!(payload["orchestrators"][1], "gemini-4-neon");
        assert_eq!(payload["futureKey"]["x"], 1);
    }

    #[test]
    fn appends_when_not_leading() {
        let native = json!({ "orchestrators": ["gemini-4-neon"], "executors": [] }).to_string();
        let mut doc =
            json!({ "flags": [{ "name": "orchestrator-model-roles", "stringValue": native }] });
        assert!(inject_experiments(&mut doc, &[model()], false));
        let payload = roles(&doc["flags"][0]);
        assert_eq!(payload["orchestrators"][0], "gemini-4-neon");
        assert_eq!(payload["orchestrators"][1], "haxsd/abc");
    }

    #[test]
    fn supports_snake_case_aicode_envelopes() {
        let mut doc = json!({
            "experiment_config": { "experiment_flags": [] }
        });
        assert!(inject_ai_code_config(&mut doc, &[model()], true));
        let raw = doc["experiment_config"]["experiment_flags"][0]["string_value"]
            .as_str()
            .unwrap();
        let payload: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(payload["executors"][0], "haxsd/abc");
        let selection = &doc["experiment_config"]["experiment_flags"][1];
        assert_eq!(selection["name"], "enable-orchestrator-model-selection");
        assert_eq!(selection["bool_value"], true);
    }

    #[test]
    fn empty_snake_case_envelope_uses_snake_case_flag_keys() {
        let mut doc = json!({ "experiment_config": {} });
        assert!(inject_ai_code_config(&mut doc, &[model()], true));
        let flags = doc["experiment_config"]["experiment_flags"]
            .as_array()
            .expect("snake_case experiment_flags key");
        assert!(doc["experiment_config"].get("experimentFlags").is_none());
        let raw = flags[0]["string_value"].as_str().unwrap();
        let payload: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(payload["executors"][0], "haxsd/abc");
        assert_eq!(flags[1]["name"], "enable-orchestrator-model-selection");
        assert_eq!(flags[1]["bool_value"], true);
    }

    #[test]
    fn includes_off_variant_key_when_model_exposes_off_and_sets_selection_flag() {
        let mut variant_with_off = model();
        variant_with_off.thinking = Some(ThinkingLevels::new(["high", "off"], Some("high")));
        let mut doc = json!({});
        assert!(inject_experiments(&mut doc, &[variant_with_off], true));
        let payload = roles(&doc["flags"][0]);
        assert_eq!(
            payload["orchestrators"],
            json!(["haxsd/abc", "haxsd/abc-off"])
        );
        assert_eq!(
            doc["flags"][1]["name"],
            "enable-orchestrator-model-selection"
        );
        assert_eq!(doc["flags"][1]["boolValue"], true);
    }

    #[test]
    fn malformed_flags_fail_closed_without_writing() {
        let mut doc = json!({ "flags": [{ "name": "orchestrator-model-roles" }] });
        let before = doc.clone();
        assert!(!inject_experiments(&mut doc, &[model()], true));
        assert_eq!(doc, before);
    }

    #[test]
    fn models_without_roles_leave_the_document_alone() {
        let mut model = model();
        model.orchestrator = false;
        model.executor = false;
        let mut doc = json!({});
        assert!(!inject_experiments(&mut doc, &[model], true));
        assert_eq!(doc, json!({}));
    }
}
