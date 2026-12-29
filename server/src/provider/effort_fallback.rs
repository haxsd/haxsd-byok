//! Request-local effort adaptation plus a short-lived upstream capability cache.
//!
//! Successful values are never rewritten. Rejected effort values and unsupported
//! adaptive thinking are adjusted for the current request, then remembered briefly
//! per upstream origin + model + effort field so later requests do not repeat a
//! doomed round trip.
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde_json::{json, Value};

const LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const CAPABILITY_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_CAPABILITY_ENTRIES: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EffortField {
    Chat,
    Responses,
    Anthropic,
}

impl EffortField {
    fn path(self) -> &'static [&'static str] {
        match self {
            Self::Chat => &["reasoning_effort"],
            Self::Responses => &["reasoning", "effort"],
            Self::Anthropic => &["output_config", "effort"],
        }
    }

    pub(crate) fn value(self, body: &Value) -> Option<&str> {
        self.path()
            .iter()
            .try_fold(body, |v, k| v.get(*k))?
            .as_str()
    }

    fn set(self, body: &mut Value, value: &str) -> Option<()> {
        let (last, parents) = self.path().split_last()?;
        let mut parent = &mut *body;
        for key in parents {
            parent = parent.get_mut(*key)?;
        }
        parent
            .as_object_mut()?
            .insert((*last).into(), Value::String(value.into()));
        Some(())
    }

    fn remove(self, body: &mut Value) -> Option<()> {
        let (last, parents) = self.path().split_last()?;
        let mut parent = &mut *body;
        for key in parents {
            parent = parent.get_mut(*key)?;
        }
        parent.as_object_mut()?.remove(*last);
        // Anthropic 的 output_config 还可能带 format 等字段，只有空了才整体删掉。
        if self == Self::Anthropic {
            let empty = body
                .get("output_config")
                .and_then(Value::as_object)
                .is_some_and(|object| object.is_empty());
            if empty {
                body.as_object_mut()?.remove("output_config");
            }
        }
        Some(())
    }
}

/// One model call owns this state, including every value already rejected by that upstream.
pub(crate) struct EffortFallback {
    field: EffortField,
    candidates: Vec<&'static str>,
    next: usize,
    active: bool,
    explicit_off: bool,
    adaptive_handled: bool,
    thinking_replay_handled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdjustmentKind {
    Effort,
    AdaptiveThinking { budget: Option<u64> },
    AnthropicThinkingReplay,
    DeepSeekMissingReasoning,
}

pub(crate) struct Adjustment {
    pub rejected: String,
    pub adjusted: Option<&'static str>,
    pub kind: AdjustmentKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdaptiveRewrite {
    Enabled(u64),
    Disabled,
}

impl EffortFallback {
    pub(crate) fn new(body: &Value, field: EffortField) -> Self {
        let original = field
            .value(body)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let explicit_off = matches!(original.as_str(), "none" | "off" | "disabled");
        let active = !matches!(original.as_str(), "" | "none" | "off" | "disabled");
        let mut candidates = LEVELS.to_vec();
        if let Some(rank) = LEVELS.iter().position(|v| *v == original) {
            candidates.sort_by_key(|candidate| {
                let index = LEVELS.iter().position(|v| v == candidate).unwrap();
                (index.abs_diff(rank), std::cmp::Reverse(index))
            });
        } else {
            candidates = vec!["high", "xhigh", "max", "medium", "low"];
        }
        candidates.retain(|value| *value != original);
        Self {
            field,
            candidates,
            next: 0,
            active,
            explicit_off,
            adaptive_handled: false,
            thinking_replay_handled: false,
        }
    }

    pub(crate) fn adjust(
        &mut self,
        body: &mut Value,
        status: u16,
        raw: &str,
    ) -> Option<Adjustment> {
        if !matches!(status, 400 | 422) {
            return None;
        }
        if self.field == EffortField::Anthropic
            && !self.adaptive_handled
            && body.pointer("/thinking/type").and_then(Value::as_str) == Some("adaptive")
            && adaptive_rejection(raw)
        {
            self.adaptive_handled = true;
            let outcome = rewrite_adaptive_thinking(body)?;
            let budget = match outcome {
                AdaptiveRewrite::Enabled(budget) => Some(budget),
                AdaptiveRewrite::Disabled => None,
            };
            return Some(Adjustment {
                rejected: "adaptive".into(),
                adjusted: None,
                kind: AdjustmentKind::AdaptiveThinking { budget },
            });
        }
        if self.field == EffortField::Anthropic
            && !self.thinking_replay_handled
            && matches!(
                body.pointer("/thinking/type").and_then(Value::as_str),
                Some("enabled" | "adaptive")
            )
            && anthropic_thinking_replay_rejection(raw)
        {
            self.thinking_replay_handled = true;
            strip_anthropic_thinking(body)?;
            return Some(Adjustment {
                rejected: "thinking".into(),
                adjusted: None,
                kind: AdjustmentKind::AnthropicThinkingReplay,
            });
        }
        if self.field == EffortField::Responses
            && !self.thinking_replay_handled
            && body.pointer("/reasoning/effort").and_then(Value::as_str) != Some("none")
            && deepseek_missing_reasoning_rejection(raw)
        {
            self.thinking_replay_handled = true;
            let object = body.as_object_mut()?;
            object.insert("reasoning".into(), json!({ "effort": "none" }));
            if let Some(Value::Array(items)) = object.get_mut("input") {
                items.retain(|item| {
                    let Some(map) = item.as_object() else {
                        return true;
                    };
                    let is_reasoning = map.get("type").and_then(Value::as_str) == Some("reasoning");
                    let has_id = map
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty());
                    let has_encrypted = map
                        .get("encrypted_content")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty());
                    !(is_reasoning && !has_id && !has_encrypted)
                });
            }
            return Some(Adjustment {
                rejected: "reasoning".into(),
                adjusted: Some("none"),
                kind: AdjustmentKind::DeepSeekMissingReasoning,
            });
        }
        if !self.active {
            if !self.explicit_off || rejection(self.field, raw).is_none() {
                return None;
            }
            let rejected = self.field.value(body)?.to_owned();
            self.field.remove(body)?;
            self.explicit_off = false;
            return Some(Adjustment {
                rejected,
                adjusted: None,
                kind: AdjustmentKind::Effort,
            });
        }
        let rejected = self.field.value(body)?.to_owned();
        let unsupported_parameter = rejection(self.field, raw)?;
        let adjusted = if unsupported_parameter {
            None
        } else {
            let next = self.candidates.get(self.next).copied();
            self.next += 1;
            next
        };
        match adjusted {
            Some(value) => {
                self.field.set(body, value)?;
            }
            None => {
                self.field.remove(body)?;
                self.active = false;
            }
        }
        Some(Adjustment {
            rejected,
            adjusted,
            kind: AdjustmentKind::Effort,
        })
    }
}

/// A list of legal values is optional. Both the parameter identity and rejection must be clear.
/// The boolean distinguishes rejecting an entire parameter from rejecting its value.
fn rejection(field: EffortField, raw: &str) -> Option<bool> {
    let parsed = serde_json::from_str::<Value>(raw).ok();
    let error = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .or(parsed.as_ref());
    let code = error
        .and_then(|v| v.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let parameter = error
        .and_then(|v| v.get("param").or_else(|| v.get("parameter")))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let message = error
        .and_then(|v| v.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(raw);
    let lower = message.to_ascii_lowercase();
    let names = [
        "reasoning_effort",
        "reasoning.effort",
        "output_config.effort",
        "effort",
    ];
    if !parameter.is_empty() && !names.contains(&parameter.as_str()) {
        return None;
    }
    let identified = !parameter.is_empty()
        || ["reasoning_effort", "reasoning.effort", "reasoning effort", "output_config.effort"]
            .iter()
            .any(|v| lower.contains(v))
        || (field == EffortField::Anthropic && lower.contains("effort"))
        || message.contains("思考强度")
        || message.contains("推理强度")
        // This provider's documented validation response names thinking rather than the wire field.
        || (code == "1210" && message.contains("思考") && message.contains("请使用"));
    if !identified {
        return None;
    }
    let parameter_rejected = [
        "unsupported_parameter",
        "unknown_parameter",
        "unrecognized_parameter",
        "extra_forbidden",
    ]
    .contains(&code.as_str())
        || [
            "unknown parameter",
            "unrecognized parameter",
            "unsupported parameter",
            "unexpected keyword",
            "extra inputs are not permitted",
        ]
        .iter()
        .any(|v| lower.contains(v));
    if parameter_rejected {
        return Some(true);
    }
    let value_rejected = ["unsupported_value", "invalid_value"].contains(&code.as_str())
        || [
            "not supported",
            "unsupported",
            "invalid",
            "must be",
            "allowed values",
            "supported values",
            "expected one of",
        ]
        .iter()
        .any(|v| lower.contains(v))
        || ["不支持", "无效", "非法", "请使用", "合法值"]
            .iter()
            .any(|v| message.contains(v));
    value_rejected.then_some(false)
}

fn adaptive_rejection(raw: &str) -> bool {
    let parsed = serde_json::from_str::<Value>(raw).ok();
    let error = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .or(parsed.as_ref());
    let code = error
        .and_then(|value| value.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let parameter = error
        .and_then(|value| value.get("param").or_else(|| value.get("parameter")))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let message = error
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(raw);
    let lower = message.to_ascii_lowercase();
    if !parameter.is_empty()
        && !["thinking", "thinking.type", "output_config"].contains(&parameter.as_str())
    {
        return false;
    }
    if parameter.is_empty()
        && lower.contains("effort")
        && !lower.contains("thinking.type")
        && !lower.contains("adaptive thinking is not")
        && !lower.contains("adaptive is not")
    {
        return false;
    }
    let mentions_adaptive = lower.contains("adaptive") || message.contains("自适应");
    let mentions_thinking =
        parameter.starts_with("thinking") || lower.contains("thinking") || message.contains("思考");
    let rejected = [
        "unsupported",
        "not supported",
        "invalid",
        "unknown",
        "unexpected",
        "must be",
        "extra",
        "not allowed",
        "not available",
        "disabled",
    ]
    .iter()
    .any(|word| lower.contains(word) || code.contains(word))
        || ["不支持", "无效", "非法", "必须", "请使用", "不可用"]
            .iter()
            .any(|word| message.contains(word));
    if parameter == "thinking.type" && rejected {
        return true;
    }
    mentions_adaptive && mentions_thinking && rejected
}

fn adaptive_fallback_budget(effort: &str) -> u64 {
    match effort.trim().to_ascii_lowercase().as_str() {
        "low" => 2_048,
        "medium" => 4_096,
        "high" => 8_192,
        "xhigh" => 16_384,
        "max" => 32_768,
        _ => 8_192,
    }
}

/// Rewrite `{"type":"adaptive"}` into an explicit `enabled` + `budget_tokens` shape
/// for upstreams that reject adaptive thinking. Removes `output_config.effort`
/// (which is only valid with adaptive) and drops `output_config` once empty.
pub(crate) fn rewrite_adaptive_thinking(body: &mut Value) -> Option<AdaptiveRewrite> {
    let object = body.as_object_mut()?;
    if object
        .get("thinking")
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        != Some("adaptive")
    {
        return None;
    }
    let base_budget = object
        .get("output_config")
        .and_then(|config| config.get("effort"))
        .and_then(Value::as_str)
        .map(adaptive_fallback_budget)
        .unwrap_or(8_192);
    let max_tokens = object
        .get("max_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let outcome = if max_tokens <= 1_024 {
        object.remove("thinking");
        AdaptiveRewrite::Disabled
    } else {
        let budget = base_budget.min(max_tokens - 1).max(1_024);
        object.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": budget}),
        );
        AdaptiveRewrite::Enabled(budget)
    };
    let drop_output_config = match object
        .get_mut("output_config")
        .and_then(Value::as_object_mut)
    {
        Some(config) => {
            config.remove("effort");
            config.is_empty()
        }
        None => false,
    };
    if drop_output_config {
        object.remove("output_config");
    }
    Some(outcome)
}

fn strip_anthropic_thinking(body: &mut Value) -> Option<()> {
    let object = body.as_object_mut()?;
    object.remove("thinking");
    let drop_output_config = match object
        .get_mut("output_config")
        .and_then(Value::as_object_mut)
    {
        Some(config) => {
            config.remove("effort");
            config.is_empty()
        }
        None => false,
    };
    if drop_output_config {
        object.remove("output_config");
    }
    Some(())
}

fn anthropic_thinking_replay_rejection(raw: &str) -> bool {
    let parsed = serde_json::from_str::<Value>(raw).ok();
    let error = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .or(parsed.as_ref());
    let message = error
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(raw);
    let lower = message.to_ascii_lowercase();
    if lower.contains("budget_tokens") {
        return false;
    }
    let pair = |left: &str, right: &str| lower.contains(left) && lower.contains(right);
    pair("expected `thinking`", "redacted_thinking")
        || pair("expected thinking", "redacted_thinking")
        || lower.contains("must start with a thinking block")
        || lower.contains("must start with a `thinking`")
        || (lower.contains("thinking block")
            && (lower.contains("cannot be modified")
                || lower.contains("preceding")
                || lower.contains("preceeding")
                || lower.contains("missing")
                || lower.contains("required")
                || lower.contains("expected")))
        || (lower.contains("signature")
            && (lower.contains("thinking") || lower.contains("redacted_thinking"))
            && (lower.contains("invalid")
                || lower.contains("missing")
                || lower.contains("required")
                || lower.contains("mismatch")
                || lower.contains("verify")
                || lower.contains("expected")))
        || message.contains("思考签名")
        || message.contains("缺少思考")
}

fn deepseek_missing_reasoning_rejection(raw: &str) -> bool {
    let parsed = serde_json::from_str::<Value>(raw).ok();
    let error = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .or(parsed.as_ref());
    let message = error
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(raw);
    let lower = message.to_ascii_lowercase();
    let mentions_reasoning = lower.contains("reasoning_text")
        || lower.contains("reasoning_content")
        || message.contains("推理内容")
        || message.contains("思考内容");
    let requires_replay = lower.contains("must be passed back")
        || lower.contains("missing")
        || lower.contains("required")
        || lower.contains("cannot be empty")
        || lower.contains("must not be empty")
        || lower.contains("must provide")
        || message.contains("必须回传")
        || message.contains("未回放")
        || message.contains("不能为空");
    mentions_reasoning && requires_replay
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CapabilityKey {
    origin: String,
    model_id: String,
    field: EffortField,
}

#[derive(Clone, Default)]
struct CapabilityEntry {
    unsupported_prompt_cache_key: bool,
    unsupported_adaptive_thinking: bool,
    strict_anthropic_thinking_replay: bool,
    effort_map: HashMap<String, Option<String>>,
    updated_at: Option<Instant>,
}

impl CapabilityEntry {
    fn touch(&mut self, now: Instant) {
        self.updated_at = Some(now);
    }

    fn is_fresh(&self, now: Instant) -> bool {
        self.updated_at
            .is_some_and(|updated| now.saturating_duration_since(updated) < CAPABILITY_TTL)
    }
}

fn capability_cache() -> &'static Mutex<HashMap<CapabilityKey, CapabilityEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<CapabilityKey, CapabilityEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_capability_cache() -> std::sync::MutexGuard<'static, HashMap<CapabilityKey, CapabilityEntry>>
{
    capability_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn url_origin(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_owned();
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let base = match parsed.port_or_known_default() {
        Some(port) => format!("{}://{}:{}", parsed.scheme(), host, port),
        None => format!("{}://{}", parsed.scheme(), host),
    };
    format!("{base}{}", parsed.path().trim_end_matches('/'))
}

/// Short-lived, process-local capability cache keyed by upstream origin + model + effort field.
#[derive(Clone, Debug)]
pub(crate) struct UpstreamCapabilities {
    key: CapabilityKey,
}

#[derive(Debug, Default)]
pub(crate) struct CapabilityAdjustments {
    pub prompt_cache_key_removed: bool,
    pub effort_adjusted: Option<(String, Option<String>)>,
    pub adaptive_thinking: Option<AdaptiveRewrite>,
    pub missing_replay_signature: bool,
}

impl CapabilityAdjustments {
    pub(crate) fn changed(&self) -> bool {
        self.prompt_cache_key_removed
            || self.effort_adjusted.is_some()
            || self.adaptive_thinking.is_some()
            || self.missing_replay_signature
    }
}

impl UpstreamCapabilities {
    pub(crate) fn load(url: &str, model: &str, field: EffortField) -> Self {
        Self {
            key: CapabilityKey {
                origin: url_origin(url),
                model_id: model.to_owned(),
                field,
            },
        }
    }

    fn read(&self) -> Option<CapabilityEntry> {
        let now = Instant::now();
        let mut cache = lock_capability_cache();
        cache.retain(|_, entry| entry.is_fresh(now));
        cache.get(&self.key).cloned()
    }

    fn update(&self, change: impl FnOnce(&mut CapabilityEntry)) {
        let now = Instant::now();
        let mut cache = lock_capability_cache();
        cache.retain(|_, entry| entry.is_fresh(now));
        if !cache.contains_key(&self.key) && cache.len() >= MAX_CAPABILITY_ENTRIES {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.updated_at)
                .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
        }
        let entry = cache.entry(self.key.clone()).or_default();
        change(entry);
        entry.touch(now);
    }

    pub(crate) fn apply(&self, body: &mut Value) -> CapabilityAdjustments {
        let mut applied = CapabilityAdjustments::default();
        let Some(entry) = self.read() else {
            return applied;
        };
        if entry.unsupported_prompt_cache_key {
            if let Some(object) = body.as_object_mut() {
                if object.remove("prompt_cache_key").is_some() {
                    applied.prompt_cache_key_removed = true;
                }
            }
        }
        if entry.unsupported_adaptive_thinking {
            if let Some(rewrite) = rewrite_adaptive_thinking(body) {
                applied.adaptive_thinking = Some(rewrite);
            }
        }
        if self.key.field == EffortField::Anthropic
            && entry.strict_anthropic_thinking_replay
            && body.pointer("/thinking/type").and_then(Value::as_str) == Some("enabled")
            && body
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|messages| !crate::provider::trailing_turn_supports_thinking(messages))
            && strip_anthropic_thinking(body).is_some()
        {
            applied.missing_replay_signature = true;
        }
        if let Some(original) = self.key.field.value(body).map(str::to_owned) {
            let lookup = original.trim().to_ascii_lowercase();
            if let Some(mapped) = follow_effort_map(&entry.effort_map, &lookup) {
                match mapped {
                    Some(value) => {
                        if self.key.field.set(body, &value).is_some() {
                            applied.effort_adjusted = Some((original, Some(value)));
                        }
                    }
                    None => {
                        if self.key.field.remove(body).is_some() {
                            applied.effort_adjusted = Some((original, None));
                        }
                    }
                }
            }
        }
        applied
    }

    pub(crate) fn record_prompt_cache_key_unsupported(&self) {
        self.update(|entry| entry.unsupported_prompt_cache_key = true);
    }

    pub(crate) fn record_adaptive_thinking_unsupported(&self) {
        self.update(|entry| entry.unsupported_adaptive_thinking = true);
    }

    pub(crate) fn record_strict_anthropic_thinking_replay(&self) {
        self.update(|entry| entry.strict_anthropic_thinking_replay = true);
    }

    pub(crate) fn record_effort(&self, rejected: &str, adjusted: Option<&str>) {
        let rejected = rejected.trim().to_ascii_lowercase();
        let adjusted = adjusted.map(|value| value.trim().to_ascii_lowercase());
        self.update(|entry| {
            entry.effort_map.insert(rejected, adjusted);
        });
    }
}

fn follow_effort_map(
    map: &HashMap<String, Option<String>>,
    original: &str,
) -> Option<Option<String>> {
    let mut current = original.to_owned();
    let mut changed = false;
    for _ in 0..8 {
        match map.get(&current) {
            Some(None) => return Some(None),
            Some(Some(next)) if next != &current => {
                current = next.clone();
                changed = true;
            }
            _ => break,
        }
    }
    changed.then_some(Some(current))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_error_without_an_allowed_list_still_tries_a_nearby_level() {
        let mut body =
            json!({"reasoning_effort":"xhigh", "messages":[{"role":"user","content":"hello"}]});
        let mut state = EffortFallback::new(&body, EffortField::Chat);
        assert_eq!(
            body["reasoning_effort"], "xhigh",
            "construction must not pre-map a supported value"
        );
        let change = state
            .adjust(&mut body, 400, "unsupported reasoning effort: xhigh")
            .unwrap();
        assert_eq!(change.rejected, "xhigh");
        assert_eq!(change.adjusted, Some("max"));
        assert_eq!(change.kind, AdjustmentKind::Effort);
        assert_eq!(body["messages"], json!([{"role":"user","content":"hello"}]));
    }

    #[test]
    fn failures_visit_each_level_once_then_omit_only_the_effort() {
        let mut body = json!({"reasoning":{"effort":"medium","summary":"auto"}});
        let mut state = EffortFallback::new(&body, EffortField::Responses);
        let mut seen = Vec::new();
        while let Some(change) = state.adjust(&mut body, 422, r#"{"error":{"param":"reasoning.effort","code":"unsupported_value","message":"rejected"}}"#) {
            seen.push(change.adjusted);
        }
        assert_eq!(
            seen,
            vec![Some("high"), Some("low"), Some("xhigh"), Some("max"), None]
        );
        assert_eq!(body, json!({"reasoning":{"summary":"auto"}}));
    }

    #[test]
    fn an_unsupported_parameter_is_omitted_without_trying_other_values() {
        let mut body = json!({"output_config":{"effort":"high","format":"text"}});
        let mut state = EffortFallback::new(&body, EffortField::Anthropic);
        assert!(state
            .adjust(
                &mut body,
                400,
                r#"{"error":{"param":"output_config.effort","code":"unsupported_parameter"}}"#
            )
            .unwrap()
            .adjusted
            .is_none());
        assert_eq!(body, json!({"output_config":{"format":"text"}}));
        assert!(state
            .adjust(&mut body, 400, "unsupported reasoning effort")
            .is_none());
    }

    #[test]
    fn adaptive_thinking_rejection_rewrites_to_budget_and_removes_effort() {
        let mut body = json!({
            "thinking": {"type": "adaptive", "display": "summarized"},
            "output_config": {"effort": "xhigh", "format": {"type": "json_schema"}},
            "max_tokens": 64_000,
            "messages": []
        });
        let mut state = EffortFallback::new(&body, EffortField::Anthropic);
        let change = state
            .adjust(
                &mut body,
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"thinking.type: \"adaptive\" is not supported for this model"}}"#,
            )
            .unwrap();
        assert_eq!(
            change.kind,
            AdjustmentKind::AdaptiveThinking {
                budget: Some(16_384)
            }
        );
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 16_384})
        );
        assert_eq!(
            body["output_config"],
            json!({"format": {"type": "json_schema"}})
        );
        assert!(state
            .adjust(&mut body, 400, "thinking.type adaptive is not supported")
            .is_none());
    }

    #[test]
    fn adaptive_fallback_removes_thinking_when_max_tokens_cannot_hold_a_budget() {
        let mut body = json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "max_tokens": 1_024
        });
        assert_eq!(
            rewrite_adaptive_thinking(&mut body),
            Some(AdaptiveRewrite::Disabled)
        );
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn adaptive_fallback_clamps_budget_below_max_tokens() {
        let mut body = json!({
            "thinking": {"type": "adaptive"},
            "max_tokens": 4_000
        });
        assert_eq!(
            rewrite_adaptive_thinking(&mut body),
            Some(AdaptiveRewrite::Enabled(3_999))
        );
        let mut tiny = json!({"thinking":{"type":"adaptive"}, "max_tokens": 1_025});
        assert_eq!(
            rewrite_adaptive_thinking(&mut tiny),
            Some(AdaptiveRewrite::Enabled(1_024))
        );
    }

    #[test]
    fn unrelated_errors_statuses_budgets_and_explicit_off_are_unchanged() {
        for (status, text) in [
            (401, "unsupported reasoning effort"),
            (429, "unsupported reasoning effort"),
            (500, "unsupported reasoning effort"),
            (400, "thinking budget is invalid"),
            (400, "invalid request"),
            (400, "reasoning_content is missing"),
            (400, "max_tokens is invalid"),
            (
                400,
                r#"{"error":{"param":"messages","message":"invalid reasoning effort in history"}}"#,
            ),
        ] {
            let mut body = json!({"reasoning_effort":"xhigh"});
            let mut state = EffortFallback::new(&body, EffortField::Chat);
            assert!(
                state.adjust(&mut body, status, text).is_none(),
                "{status}: {text}"
            );
            assert_eq!(body["reasoning_effort"], "xhigh");
        }
        for value in ["none", "off", "disabled"] {
            let mut body = json!({"reasoning_effort":value});
            let mut state = EffortFallback::new(&body, EffortField::Chat);
            let change = state
                .adjust(&mut body, 400, "unsupported reasoning effort")
                .expect("explicit off is removed when rejected");
            assert_eq!(change.adjusted, None);
            assert_eq!(change.kind, AdjustmentKind::Effort);
            assert!(body.get("reasoning_effort").is_none());
            assert!(state
                .adjust(&mut body, 400, "unsupported reasoning effort")
                .is_none());
        }
        let mut empty = json!({"reasoning_effort": ""});
        let mut state = EffortFallback::new(&empty, EffortField::Chat);
        assert!(state
            .adjust(&mut empty, 400, "unsupported reasoning effort")
            .is_none());
        assert_eq!(empty["reasoning_effort"], "");
    }

    #[test]
    fn chinese_value_rejection_does_not_require_an_english_parameter_name() {
        let mut body = json!({"reasoning_effort":"medium"});
        let mut state = EffortFallback::new(&body, EffortField::Chat);
        assert_eq!(state.adjust(&mut body, 400, r#"{"error":{"code":"1210","message":"该模型始终思考，不支持关闭思考；请使用 low、high 或 max。"}}"#).unwrap().adjusted, Some("high"));
    }

    #[test]
    fn cached_capabilities_apply_before_the_first_attempt() {
        let caps = UpstreamCapabilities::load(
            "http://127.0.0.1:54321/v1/responses",
            "cache-test-visibility-model",
            EffortField::Responses,
        );
        caps.record_prompt_cache_key_unsupported();
        caps.record_effort("xhigh", Some("max"));
        caps.record_effort("max", None);

        let mut body = json!({
            "prompt_cache_key": "haxsd-x",
            "reasoning": {"effort": "xhigh", "summary": "auto"}
        });
        let applied = caps.apply(&mut body);

        assert!(applied.prompt_cache_key_removed);
        assert_eq!(
            applied.effort_adjusted,
            Some(("xhigh".into(), None)),
            "cached effort mappings follow the chain to removal"
        );
        assert!(body.get("prompt_cache_key").is_none());
        assert_eq!(body, json!({"reasoning": {"summary": "auto"}}));
    }

    #[test]
    fn cached_adaptive_rejection_rewrites_thinking_without_a_round_trip() {
        let caps = UpstreamCapabilities::load(
            "http://127.0.0.1:54322/v1/messages",
            "cache-test-adaptive-model",
            EffortField::Anthropic,
        );
        caps.record_adaptive_thinking_unsupported();
        caps.record_effort("xhigh", Some("high"));

        let mut body = json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "xhigh"},
            "max_tokens": 32_000
        });
        let applied = caps.apply(&mut body);

        assert_eq!(
            applied.adaptive_thinking,
            Some(AdaptiveRewrite::Enabled(16_384))
        );
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 16_384}),
            "adaptive rewrite uses the original xhigh effort before the cached effort map"
        );
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn adaptive_rejection_ignores_effort_rejections_and_accepts_pydantic_thinking_type() {
        assert!(!adaptive_rejection(
            r#"{"error":{"param":"output_config.effort","message":"adaptive thinking is not supported for effort xhigh"}}"#
        ));
        assert!(!adaptive_rejection(
            r#"{"error":{"param":"effort","message":"invalid effort xhigh for adaptive thinking"}}"#
        ));
        assert!(!adaptive_rejection(
            r#"{"error":{"message":"invalid effort xhigh; adaptive thinking requires output_config.effort"}}"#
        ));
        assert!(adaptive_rejection(
            r#"{"error":{"param":"thinking.type","message":"Input should be 'enabled' or 'disabled'"}}"#
        ));
    }

    #[test]
    fn anthropic_thinking_replay_rejection_strips_thinking_and_ignores_unrelated_errors() {
        let mut body = json!({
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "output_config": {"effort": "xhigh", "format": {"type": "text"}},
            "messages": []
        });
        let mut state = EffortFallback::new(&body, EffortField::Anthropic);
        let change = state
            .adjust(
                &mut body,
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Expected `thinking` or `redacted_thinking`, but found `tool_use`"}}"#,
            )
            .unwrap();
        assert_eq!(change.kind, AdjustmentKind::AnthropicThinkingReplay);
        assert!(body.get("thinking").is_none());
        assert_eq!(body["output_config"], json!({"format": {"type": "text"}}));
        assert!(state
            .adjust(&mut body, 400, "Expected `thinking` or `redacted_thinking`")
            .is_none());

        let mut clean =
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "high"}});
        let mut state = EffortFallback::new(&clean, EffortField::Anthropic);
        assert!(state
            .adjust(
                &mut clean,
                400,
                r#"{"error":{"message":"invalid output_config"}}"#
            )
            .is_none());
        assert!(clean.get("thinking").is_some());
    }

    #[test]
    fn deepseek_missing_reasoning_rejection_switches_to_effort_none_and_prunes_only_synthetic_items(
    ) {
        let mut body = json!({
            "reasoning": {"effort": "max"},
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "reasoning", "content": [{"type": "reasoning_text", "text": "synthetic"}]},
                {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc-1"},
                {"type": "function_call", "call_id": "fc_1", "name": "run_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "fc_1", "output": "ok"}
            ]
        });
        let mut state = EffortFallback::new(&body, EffortField::Responses);
        let change = state
            .adjust(
                &mut body,
                400,
                r#"{"error":{"message":"The `reasoning_text` in the thinking mode must be passed back to the API."}}"#,
            )
            .unwrap();
        assert_eq!(change.kind, AdjustmentKind::DeepSeekMissingReasoning);
        assert_eq!(body["reasoning"], json!({"effort": "none"}));
        let input = body["input"].as_array().unwrap();
        assert!(!input
            .iter()
            .any(|item| item["type"] == "reasoning" && item.get("id").is_none()));
        assert!(input
            .iter()
            .any(|item| item["type"] == "reasoning" && item["id"] == "rs_1"));
        assert!(state
            .adjust(
                &mut body,
                400,
                "The reasoning_text in the thinking mode must be passed back"
            )
            .is_none());

        let mut chat = json!({"reasoning_effort": "max"});
        let mut chat_state = EffortFallback::new(&chat, EffortField::Chat);
        assert!(chat_state
            .adjust(
                &mut chat,
                400,
                "The reasoning_text in the thinking mode must be passed back"
            )
            .is_none());
        assert_eq!(chat["reasoning_effort"], "max");
    }

    #[test]
    fn strict_anthropic_thinking_replay_cache_only_strips_enabled_and_resets_on_new_user_turn() {
        let caps = UpstreamCapabilities::load(
            "http://127.0.0.1:54324/v1/messages",
            "cache-test-strict-replay-model",
            EffortField::Anthropic,
        );
        caps.record_strict_anthropic_thinking_replay();

        let mut adaptive = json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "shell", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "ok"}]}
            ]
        });
        let applied = caps.apply(&mut adaptive);
        assert!(!applied.missing_replay_signature);
        assert!(adaptive.get("thinking").is_some());

        let mut enabled = json!({
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "output_config": {"effort": "high"},
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "shell", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "ok"}]}
            ]
        });
        let applied = caps.apply(&mut enabled);
        assert!(applied.missing_replay_signature);
        assert!(enabled.get("thinking").is_none());
        assert!(enabled.get("output_config").is_none());

        let mut new_turn = json!({
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "output_config": {"effort": "high"},
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "shell", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "ok"}]},
                {"role": "user", "content": [{"type": "text", "text": "new question"}]}
            ]
        });
        let applied = caps.apply(&mut new_turn);
        assert!(!applied.missing_replay_signature);
        assert_eq!(new_turn["thinking"]["type"], "enabled");
    }

    #[test]
    fn cached_capabilities_are_scoped_to_the_request_path() {
        let primary = UpstreamCapabilities::load(
            "http://127.0.0.1:54323/proxy-a/v1/messages",
            "cache-test-path-model",
            EffortField::Anthropic,
        );
        primary.record_effort("xhigh", Some("high"));
        let same_path = UpstreamCapabilities::load(
            "http://127.0.0.1:54323/proxy-a/v1/messages/",
            "cache-test-path-model",
            EffortField::Anthropic,
        );
        let mut same_body = json!({"output_config":{"effort":"xhigh"}});
        assert_eq!(
            same_path.apply(&mut same_body).effort_adjusted,
            Some(("xhigh".into(), Some("high".into())))
        );
        let other_path = UpstreamCapabilities::load(
            "http://127.0.0.1:54323/proxy-b/v1/messages",
            "cache-test-path-model",
            EffortField::Anthropic,
        );
        let mut other_body = json!({"output_config":{"effort":"xhigh"}});
        assert!(other_path.apply(&mut other_body).effort_adjusted.is_none());
        assert_eq!(other_body["output_config"]["effort"], "xhigh");
    }
}
