//! 仅向 Antigravity 设置页「Executor Model」注入单条自定义模型。
//!
//! 严格边界：
//! - 仅写入 `models[catalog_key]`（`recommended: false`），不写入 `agentModelSorts` 推荐区、`groupedModels`、`gemini-pro-orchestrator`；
//! - `orchestrator-model-roles` 仅追加到 `executors[]`，不触碰 `orchestrators[]`；
//! - 注入 `thinkingLevel` 与 `modelExperiments` (`CASCADE_USE_EXPERIMENT_CHECKPOINTER`) 以对齐 Antigravity 上下文压缩与思考分级。

use std::collections::HashSet;

use serde_json::{json, Map, Value};

pub const WIRE_MODEL_ID: &str = "haxsd-exec-primary";
const OUTPUT_RESERVE_MIN: u64 = 40_000;
pub const CATALOG_DEFAULT_MAX_OUTPUT_TOKENS: u64 = 32_768;
const FLAG_ROLES: &str = "orchestrator-model-roles";
const FLAG_SELECTION: &str = "enable-orchestrator-model-selection";
const CASCADE_CHECKPOINTER_KEY: &str = "CASCADE_USE_EXPERIMENT_CHECKPOINTER";
const CASCADE_CHECKPOINTER_STRATEGY: &str = "CHECKPOINT_STRATEGY_SAME_MODEL";
const EXECUTOR_SORT_DISPLAY_NAME: &str = "Executor Only";
const DEFAULT_ORCHESTRATORS: [&str; 4] = [
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-4-argon",
    "claude-opus-5-5",
];
const DEFAULT_EXECUTORS: [&str; 3] = ["gemini-4-hydrogen", "gemini-4-neon", "claude-sonnet-5-5"];
const EFFORT_SUFFIXES: [&str; 6] = ["-none", "-low", "-medium", "-high", "-xhigh", "-max"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutorCatalogModel {
    pub slug_source: String,
    pub display_name: String,
    pub context_window: u64,
    pub max_output_tokens: Option<u64>,
    pub supports_images: bool,
    pub supports_thinking: bool,
    pub reasoning_effort: String,
}

impl ExecutorCatalogModel {
    pub fn catalog_max_output_tokens(&self) -> u64 {
        self.max_output_tokens
            .unwrap_or(CATALOG_DEFAULT_MAX_OUTPUT_TOKENS)
            .clamp(256, 262_144)
    }
}

impl Default for ExecutorCatalogModel {
    fn default() -> Self {
        Self {
            slug_source: String::new(),
            display_name: String::new(),
            context_window: 128_000,
            max_output_tokens: None,
            supports_images: false,
            supports_thinking: false,
            reasoning_effort: String::new(),
        }
    }
}

/// 返回注入到目录中的稳定键：`haxsd-exec/<sanitized_model_slug>`
pub fn catalog_model_key(meta: &ExecutorCatalogModel) -> String {
    let mut slug = String::with_capacity(48);
    let mut prev_dash = false;
    for ch in meta.slug_source.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '.' | '_' | '-') {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let clean = slug.trim_matches('-');
    if clean.is_empty() {
        "haxsd-exec/custom".to_string()
    } else {
        format!("haxsd-exec/{clean}")
    }
}

/// 返回用于 `orchestrator-model-roles` 的去后缀角色键（对齐前端 `CGc` 正则）
pub fn role_model_key(meta: &ExecutorCatalogModel) -> String {
    let key = catalog_model_key(meta);
    for suffix in EFFORT_SUFFIXES {
        if let Some(stripped) = key.strip_suffix(suffix) {
            if !stripped.is_empty() && stripped != "haxsd-exec/" {
                return stripped.to_string();
            }
        }
    }
    key
}

fn allocate_safe_slot(used: &HashSet<u32>) -> Option<u32> {
    (334..=399)
        .chain(738..=1650)
        .find(|slot| !used.contains(slot))
}

fn collect_used_slots(doc: &Value) -> HashSet<u32> {
    let mut used = HashSet::new();
    let Some(models) = doc.get("models").and_then(Value::as_object) else {
        return used;
    };
    for entry in models.values() {
        if let Some(slot_num) = entry
            .get("model")
            .and_then(Value::as_str)
            .and_then(|value| value.strip_prefix("MODEL_PLACEHOLDER_M"))
            .and_then(|rest| rest.parse::<u32>().ok())
        {
            used.insert(slot_num);
        }
    }
    used
}

fn thinking_level_num(effort: &str) -> u32 {
    match effort.trim().to_ascii_lowercase().as_str() {
        "off" => 0,
        "minimal" | "low" => 1,
        "medium" => 2,
        "xhigh" | "max" | "ultra" => 4,
        _ => 3,
    }
}

fn parse_upstream_checkpointer_experiment(
    model_experiments: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let experiments = model_experiments.get("experiments")?.as_object()?;
    let checkpointer = experiments.get(CASCADE_CHECKPOINTER_KEY)?.as_object()?;
    let raw = checkpointer
        .get("stringValue")
        .or_else(|| checkpointer.get("string_value"))
        .and_then(Value::as_str)?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let Value::Object(parsed) = serde_json::from_str::<Value>(raw).ok()? else {
        return None;
    };
    if parsed.get("enabled").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    if parsed.get("strategy").and_then(Value::as_str) != Some(CASCADE_CHECKPOINTER_STRATEGY) {
        return None;
    }
    Some(parsed)
}

fn extract_upstream_checkpointer_template(doc: &Value) -> Option<Map<String, Value>> {
    if let Some(models) = doc.get("models").and_then(Value::as_object) {
        let mut keys: Vec<&String> = models.keys().collect();
        keys.sort();
        for key in keys {
            if let Some(model_experiments) = models[key]
                .get("modelExperiments")
                .and_then(Value::as_object)
            {
                if let Some(tpl) = parse_upstream_checkpointer_experiment(model_experiments) {
                    return Some(tpl);
                }
            }
        }
    }
    if let Some(shared) = doc.get("sharedModelExperiments").and_then(Value::as_object) {
        let mut keys: Vec<&String> = shared.keys().collect();
        keys.sort();
        for key in keys {
            if let Some(model_experiments) = shared[key].as_object() {
                if let Some(tpl) = parse_upstream_checkpointer_experiment(model_experiments) {
                    return Some(tpl);
                }
            }
        }
    }
    None
}

fn default_checkpointer_template() -> Map<String, Value> {
    let Value::Object(map) = json!({
        "strategy": CASCADE_CHECKPOINTER_STRATEGY,
        "max_token_limit": "200000",
        "token_threshold": "50000",
        "max_overhead_ratio": "0.15",
        "enabled": true,
        "max_output_tokens": "32768",
        "use_last_planner_model": true,
        "is_sync": true,
        "max_user_requests": 10,
        "include_last_user_message": true,
        "include_conversation_log": false,
        "include_running_task_snapshots": true,
        "include_subagent_snapshots": true,
        "include_artifact_snapshots": true,
        "retry_config": {
            "max_retries": 4,
            "initial_sleep_duration_ms": 1000,
            "exponential_multiplier": 2,
            "include_error_feedback": false,
        },
        "session_summary_prompt_override": "",
        "use_model_reported_token_count": true,
    }) else {
        unreachable!()
    };
    map
}

fn build_catalog_model_experiments(
    slot_name: &str,
    max_tok: u64,
    max_out: u64,
    template: Option<&Map<String, Value>>,
) -> Option<Value> {
    let mut cfg_map = template
        .cloned()
        .unwrap_or_else(default_checkpointer_template);

    let mut token_threshold = (max_tok / 4).clamp(4_096, 50_000);
    if token_threshold >= max_tok {
        token_threshold = (max_tok / 2).max(1);
    }
    let mut cp_max_out = max_out.min(32_768);
    if cp_max_out >= max_tok {
        cp_max_out = (max_tok / 2).max(1);
    }

    for drop_key in [
        "maxTokenLimit",
        "tokenThreshold",
        "maxOutputTokens",
        "checkpointModel",
        "useLastPlannerModel",
        "useModelReportedTokenCount",
        "sessionSummaryPromptOverride",
        "context_window",
        "contextWindow",
    ] {
        cfg_map.remove(drop_key);
    }

    cfg_map.insert("enabled".to_string(), json!(true));
    cfg_map.insert("strategy".to_string(), json!(CASCADE_CHECKPOINTER_STRATEGY));
    cfg_map.insert("max_token_limit".to_string(), json!(max_tok.to_string()));
    cfg_map.insert(
        "token_threshold".to_string(),
        json!(token_threshold.to_string()),
    );
    cfg_map.insert(
        "max_output_tokens".to_string(),
        json!(cp_max_out.to_string()),
    );
    cfg_map.insert("checkpoint_model".to_string(), json!(slot_name));
    cfg_map.insert("use_last_planner_model".to_string(), json!(true));
    cfg_map.insert("use_model_reported_token_count".to_string(), json!(true));
    cfg_map.insert("session_summary_prompt_override".to_string(), json!(""));

    let encoded = serde_json::to_string(&Value::Object(cfg_map)).ok()?;
    Some(json!({
        "experiments": {
            CASCADE_CHECKPOINTER_KEY: {
                "stringValue": encoded
            }
        }
    }))
}

/// 仅向 `fetchAvailableModels` 响应注入单条执行模型：
/// - `models[catalog_key]`（`recommended: false`），不写 `groupedModels` 和 `gemini-pro-orchestrator`；
/// - 同步附加独立的末尾分组 `agentModelSorts["Executor Only"]`，使客户端语言服务将其编入
///   `clientModelConfigs`（供设置页「Executor Model」选取），同时主对话选择器仅读取
///   `Recommended` 第一分组而保持零污染。
pub fn inject_executor_model(doc: &mut Value, meta: &ExecutorCatalogModel) -> Option<String> {
    if meta.slug_source.trim().is_empty() && meta.display_name.trim().is_empty() {
        return None;
    }
    let used = collect_used_slots(doc);
    let slot = allocate_safe_slot(&used)?;
    let checkpointer_template = extract_upstream_checkpointer_template(doc);

    let root = doc.as_object_mut()?;
    if !root.get("models").is_some_and(Value::is_object) {
        root.insert("models".to_string(), Value::Object(Map::new()));
    }

    let key = catalog_model_key(meta);
    let display = if meta.display_name.trim().is_empty() {
        meta.slug_source.trim().to_string()
    } else {
        meta.display_name.trim().to_string()
    };

    let ctx = meta.context_window.clamp(4_096, 10_000_000);
    let max_out = meta.catalog_max_output_tokens();
    let catalog_max = ctx.saturating_add(max_out.max(OUTPUT_RESERVE_MIN));
    let slot_name = format!("MODEL_PLACEHOLDER_M{slot}");

    let mut mime = Map::new();
    mime.insert("text/plain".to_string(), json!(true));
    if meta.supports_images {
        for kind in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            mime.insert(kind.to_string(), json!(true));
        }
    }

    let mut entry = Map::new();
    entry.insert("model".to_string(), json!(slot_name));
    entry.insert("displayName".to_string(), json!(display));
    entry.insert(
        "modelUrl".to_string(),
        json!(format!("gemini-api://{WIRE_MODEL_ID}")),
    );
    entry.insert("maxTokens".to_string(), json!(catalog_max));
    entry.insert("maxOutputTokens".to_string(), json!(max_out));
    entry.insert("recommended".to_string(), json!(false));
    entry.insert(
        "supportsThinking".to_string(),
        json!(meta.supports_thinking),
    );
    entry.insert(
        "supportsThoughtCirculation".to_string(),
        json!(meta.supports_thinking),
    );
    entry.insert("supportsImages".to_string(), json!(meta.supports_images));
    entry.insert("supportsVideo".to_string(), json!(false));
    entry.insert("supportsPdf".to_string(), json!(false));
    entry.insert("supportedMimeTypes".to_string(), Value::Object(mime));
    entry.insert(
        "apiProvider".to_string(),
        json!("API_PROVIDER_GOOGLE_GEMINI"),
    );
    entry.insert("modelProvider".to_string(), json!("MODEL_PROVIDER_GOOGLE"));
    entry.insert(
        "toolFormatterType".to_string(),
        json!("TOOL_FORMATTER_TYPE_NONE"),
    );
    entry.insert("quotaInfo".to_string(), json!({ "remainingFraction": 1.0 }));
    if meta.supports_thinking {
        entry.insert(
            "thinkingLevel".to_string(),
            json!(thinking_level_num(&meta.reasoning_effort)),
        );
    }
    if let Some(exps) =
        build_catalog_model_experiments(&slot_name, ctx, max_out, checkpointer_template.as_ref())
    {
        entry.insert("modelExperiments".to_string(), exps);
    }

    if let Some(models) = root.get_mut("models").and_then(Value::as_object_mut) {
        models.insert(key.clone(), Value::Object(entry));
        sync_executor_agent_model_sort(root, &key);
        Some(key)
    } else {
        None
    }
}

fn sync_executor_agent_model_sort(root: &mut Map<String, Value>, key: &str) {
    if !root.get("agentModelSorts").is_some_and(Value::is_array) {
        root.insert("agentModelSorts".to_string(), Value::Array(Vec::new()));
    }
    let Some(sorts) = root
        .get_mut("agentModelSorts")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    sorts.retain(|sort| {
        sort.get("displayName").and_then(Value::as_str) != Some(EXECUTOR_SORT_DISPLAY_NAME)
    });
    sorts.push(json!({
        "displayName": EXECUTOR_SORT_DISPLAY_NAME,
        "groups": [{
            "displayName": EXECUTOR_SORT_DISPLAY_NAME,
            "modelIds": [key],
        }]
    }));
}

/// 仅向 `listExperiments` 的 `orchestrator-model-roles.executors` 追加自定义执行模型键。
pub fn inject_executor_role_experiments(doc: &mut Value, meta: &ExecutorCatalogModel) -> bool {
    if meta.slug_source.trim().is_empty() && meta.display_name.trim().is_empty() {
        return false;
    }
    let Some(root) = doc.as_object_mut() else {
        return false;
    };
    let flags = root.entry("flags").or_insert_with(|| json!([]));
    inject_role_flags(flags, &role_model_key(meta), false)
}

/// 仅向 AICode `fetchConfig` 的 `experimentConfig.experimentFlags` 追加自定义执行模型键。
pub fn inject_executor_role_aicode_config(doc: &mut Value, meta: &ExecutorCatalogModel) -> bool {
    if meta.slug_source.trim().is_empty() && meta.display_name.trim().is_empty() {
        return false;
    }
    let Some(root) = doc.as_object_mut() else {
        return false;
    };
    let exp_key = if root.contains_key("experiment_config") {
        "experiment_config"
    } else {
        "experimentConfig"
    };
    let Some(exp) = root
        .entry(exp_key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
    else {
        return false;
    };
    let flags_key = if exp.contains_key("experiment_flags") {
        "experiment_flags"
    } else if exp.contains_key("experimentFlags") {
        "experimentFlags"
    } else if exp_key == "experiment_config" {
        "experiment_flags"
    } else {
        "experimentFlags"
    };
    let snake_case = exp_key == "experiment_config" || flags_key == "experiment_flags";
    let flags = exp.entry(flags_key).or_insert_with(|| json!([]));
    inject_role_flags(flags, &role_model_key(meta), snake_case)
}

fn default_roles_payload() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("orchestrators".to_string(), json!(DEFAULT_ORCHESTRATORS));
    map.insert("executors".to_string(), json!(DEFAULT_EXECUTORS));
    map
}

fn string_vec_from_field(map: &Map<String, Value>, field: &str) -> Option<Vec<String>> {
    let arr = map.get(field)?.as_array()?;
    Some(
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
    )
}

fn inject_role_flags(flags: &mut Value, model_key: &str, snake_case: bool) -> bool {
    let Some(list) = flags.as_array_mut() else {
        return false;
    };
    let existing = list
        .iter()
        .position(|flag| flag.get("name").and_then(Value::as_str) == Some(FLAG_ROLES));

    let mut payload = existing
        .and_then(|idx| list[idx].as_object())
        .and_then(|obj| {
            flag_string_key(obj)
                .and_then(|key| obj.get(key))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|val| match val {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_else(default_roles_payload);

    // 前端 `KGc` 用 `Array.isArray(orchestrators) && Array.isArray(executors)` 校验，缺一即整段丢弃
    if !payload.get("orchestrators").is_some_and(Value::is_array) {
        payload.insert("orchestrators".to_string(), json!(DEFAULT_ORCHESTRATORS));
    }
    let mut executors = string_vec_from_field(&payload, "executors")
        .unwrap_or_else(|| DEFAULT_EXECUTORS.iter().map(|s| s.to_string()).collect());
    if !executors.iter().any(|key| key == model_key) {
        executors.push(model_key.to_string());
    }
    payload.insert("executors".to_string(), json!(executors));

    let Ok(encoded) = serde_json::to_string(&Value::Object(payload)) else {
        return false;
    };
    let default_str_key = if snake_case {
        "string_value"
    } else {
        "stringValue"
    };
    match existing {
        Some(idx) => {
            let key = list[idx]
                .as_object()
                .and_then(flag_string_key)
                .unwrap_or(default_str_key);
            if let Some(obj) = list[idx].as_object_mut() {
                obj.insert(key.to_string(), Value::String(encoded));
            }
        }
        None => list.push(json!({
            "name": FLAG_ROLES,
            default_str_key: encoded,
        })),
    }

    ensure_selection_flag(list, snake_case);
    true
}

fn ensure_selection_flag(list: &mut Vec<Value>, snake_case: bool) {
    let default_bool_key = if snake_case {
        "bool_value"
    } else {
        "boolValue"
    };
    if let Some(flag) = list
        .iter_mut()
        .find(|flag| flag.get("name").and_then(Value::as_str) == Some(FLAG_SELECTION))
    {
        if let Some(obj) = flag.as_object_mut() {
            let key = if obj.contains_key("boolValue") {
                "boolValue"
            } else if obj.contains_key("bool_value") {
                "bool_value"
            } else {
                default_bool_key
            };
            obj.insert(key.to_string(), json!(true));
        }
        return;
    }
    list.push(json!({
        "name": FLAG_SELECTION,
        default_bool_key: true,
    }));
}

fn flag_string_key(flag: &Map<String, Value>) -> Option<&'static str> {
    if flag.contains_key("stringValue") {
        Some("stringValue")
    } else if flag.contains_key("string_value") {
        Some("string_value")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta() -> ExecutorCatalogModel {
        ExecutorCatalogModel {
            slug_source: "deepseek-chat".to_string(),
            display_name: "DeepSeek V3".to_string(),
            context_window: 128_000,
            max_output_tokens: Some(8_192),
            supports_images: false,
            supports_thinking: true,
            reasoning_effort: "high".to_string(),
        }
    }

    #[test]
    fn injects_only_into_models_with_checkpointer_and_thinking_level() {
        let upstream_cp = json!({
            "enabled": true,
            "strategy": "CHECKPOINT_STRATEGY_SAME_MODEL",
            "max_token_limit": "999999",
            "custom_upstream_flag": "keep-me"
        })
        .to_string();

        let mut doc = json!({
            "models": {
                "gemini-4-neon": {
                    "model": "MODEL_PLACEHOLDER_M37",
                    "modelExperiments": {
                        "experiments": {
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER": {
                                "stringValue": upstream_cp
                            }
                        }
                    }
                },
                "occupied-334": { "model": "MODEL_PLACEHOLDER_M334" }
            },
            "agentModelSorts": [{
                "displayName": "Recommended",
                "groups": [{ "displayName": "Models", "modelIds": ["gemini-4-neon"] }]
            }]
        });

        let added = inject_executor_model(&mut doc, &sample_meta()).unwrap();
        assert_eq!(added, "haxsd-exec/deepseek-chat");

        let entry = &doc["models"]["haxsd-exec/deepseek-chat"];
        assert_eq!(entry["model"], "MODEL_PLACEHOLDER_M335");
        assert_eq!(entry["displayName"], "DeepSeek V3");
        assert_eq!(entry["modelUrl"], "gemini-api://haxsd-exec-primary");
        assert_eq!(entry["recommended"], false);
        assert_eq!(entry["maxTokens"], 168_000);
        assert_eq!(entry["maxOutputTokens"], 8_192);
        assert_eq!(entry["thinkingLevel"], 3);

        let cp_str = entry["modelExperiments"]["experiments"]
            ["CASCADE_USE_EXPERIMENT_CHECKPOINTER"]["stringValue"]
            .as_str()
            .unwrap();
        let cp: Value = serde_json::from_str(cp_str).unwrap();
        assert_eq!(cp["checkpoint_model"], "MODEL_PLACEHOLDER_M335");
        assert_eq!(cp["max_token_limit"], "128000");
        assert_eq!(cp["token_threshold"], "32000");
        assert_eq!(cp["max_output_tokens"], "8192");
        assert_eq!(cp["custom_upstream_flag"], "keep-me");

        assert!(doc["models"].get("gemini-pro-orchestrator").is_none());
        assert!(doc.get("groupedModels").is_none());
        assert_eq!(
            doc["agentModelSorts"][0]["groups"][0]["modelIds"],
            json!(["gemini-4-neon"])
        );
        assert_eq!(doc["agentModelSorts"][1]["displayName"], "Executor Only");
        assert_eq!(
            doc["agentModelSorts"][1]["groups"][0]["modelIds"],
            json!(["haxsd-exec/deepseek-chat"])
        );
    }

    #[test]
    fn slot_allocation_skips_reserved_middle_range_400_to_737() {
        let mut doc = json!({ "models": {} });
        let map = doc["models"].as_object_mut().unwrap();
        for slot in 334..=399 {
            map.insert(
                format!("native-{slot}"),
                json!({ "model": format!("MODEL_PLACEHOLDER_M{slot}") }),
            );
        }
        let added = inject_executor_model(&mut doc, &sample_meta()).unwrap();
        assert_eq!(added, "haxsd-exec/deepseek-chat");
        assert_eq!(doc["models"][&added]["model"], "MODEL_PLACEHOLDER_M738");
    }

    #[test]
    fn experiments_injection_touches_only_executors() {
        let native_roles = json!({
            "orchestrators": ["gemini-4-neon", "gemini-4-carbon"],
            "executors": ["gemini-4-hydrogen"],
            "extraPolicy": true
        })
        .to_string();
        let mut doc = json!({
            "flags": [
                { "name": "orchestrator-model-roles", "stringValue": native_roles }
            ]
        });

        assert!(inject_executor_role_experiments(&mut doc, &sample_meta()));
        let parsed: Value =
            serde_json::from_str(doc["flags"][0]["stringValue"].as_str().unwrap()).unwrap();
        assert_eq!(
            parsed["orchestrators"],
            json!(["gemini-4-neon", "gemini-4-carbon"])
        );
        assert_eq!(
            parsed["executors"],
            json!(["gemini-4-hydrogen", "haxsd-exec/deepseek-chat"])
        );
        assert_eq!(parsed["extraPolicy"], true);
        assert_eq!(
            doc["flags"][1]["name"],
            "enable-orchestrator-model-selection"
        );
        assert_eq!(doc["flags"][1]["boolValue"], true);
    }

    #[test]
    fn missing_role_flag_seeds_both_arrays_and_strips_effort_suffix() {
        let mut meta = sample_meta();
        meta.slug_source = "deepseek-r1-high".to_string();

        let mut doc = json!({ "flags": [] });
        assert!(inject_executor_role_experiments(&mut doc, &meta));
        let parsed: Value =
            serde_json::from_str(doc["flags"][0]["stringValue"].as_str().unwrap()).unwrap();
        assert!(parsed["orchestrators"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty()));
        assert!(parsed["executors"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == "haxsd-exec/deepseek-r1")));
    }
}
