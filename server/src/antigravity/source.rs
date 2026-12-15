//! 宿主模型到 Antigravity 目录模型的投影。
//!
//! 这里只做纯转换：不读库、不改设置。调用方提供已保存的模型配置和绑定，
//! 网关在每次目录请求时使用同一份快照。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::model::{ModelConfig, ModelFamily, ModelType, OPENAI_RESPONSES_ENDPOINT};

use super::model::{
    AntigravityModel, LevelDefinition, ThinkingLevels, MAX_CONTEXT_WINDOW_TOKENS,
    MIN_CONTEXT_WINDOW_TOKENS,
};

/// 一个模型是否暴露给 Antigravity，以及它可承担的角色。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityBinding {
    pub model_hash: String,
    pub enabled: bool,
    pub orchestrator: bool,
    pub executor: bool,
}

impl AntigravityBinding {
    /// 同时作为 orchestrator 与 executor；这是插件默认的绑定方式。
    pub fn both(model_hash: impl Into<String>) -> Self {
        Self {
            model_hash: model_hash.into(),
            enabled: true,
            orchestrator: true,
            executor: true,
        }
    }

    pub(crate) fn normalize(&mut self) {
        self.model_hash = self.model_hash.trim().to_owned();
    }
}

/// 一次目录快照。
///
/// 绑定为空表示“暴露全部模型，并同时允许两个角色”；绑定非空时只暴露被绑定的模型。
/// `configs` 保留被暴露模型的完整配置，生成请求按 hash 直接取用，不再回查数据库。
#[derive(Clone, Debug, Default)]
pub struct AntigravityCatalog {
    pub models: Vec<AntigravityModel>,
    pub configs: Vec<ModelConfig>,
}

/// 判别模型是否配置了有效的上下文窗口（Antigravity 目录预算唯一可信来源）。
pub(crate) fn has_valid_context_window(config: &ModelConfig) -> bool {
    has_valid_context_window_tokens(config.context_window_tokens)
}

/// 只看 token 数：状态投影拿不到整份配置，判定规则必须与 `has_valid_context_window` 同源。
pub(crate) fn has_valid_context_window_tokens(tokens: Option<u64>) -> bool {
    tokens.is_some_and(|tokens| {
        (MIN_CONTEXT_WINDOW_TOKENS..=MAX_CONTEXT_WINDOW_TOKENS).contains(&tokens)
    })
}

fn valid_context_window(config: &ModelConfig) -> Option<u64> {
    config
        .context_window_tokens
        .filter(|tokens| (MIN_CONTEXT_WINDOW_TOKENS..=MAX_CONTEXT_WINDOW_TOKENS).contains(tokens))
}

impl AntigravityCatalog {
    pub fn from_configs(configs: &[ModelConfig], bindings: &[AntigravityBinding]) -> Self {
        let selected: Option<HashMap<&str, &AntigravityBinding>> = if bindings.is_empty() {
            None
        } else {
            let mut map = HashMap::with_capacity(bindings.len());
            for binding in bindings {
                map.entry(binding.model_hash.as_str()).or_insert(binding);
            }
            Some(map)
        };

        let mut models = Vec::new();
        let mut included_configs = Vec::new();
        for config in configs {
            let binding = match &selected {
                Some(map) => match map.get(config.model_hash.as_str()).copied() {
                    Some(binding) => Some(binding),
                    None => continue,
                },
                None => None,
            };
            if binding.is_some_and(|binding| !binding.enabled) {
                continue;
            }
            let (orchestrator, executor) = binding
                .map(|binding| (binding.orchestrator, binding.executor))
                .unwrap_or((true, true));
            if !orchestrator && !executor {
                continue;
            }
            // 上下文窗口是目录 `maxTokens` 的唯一可信来源；缺失或明显失真的模型不发布，
            // 而不是拿 200k 默认值对外宣称一个编造的预算（与 Codex 目录同区间）。
            let Some(context_window_tokens) = valid_context_window(config) else {
                tracing::warn!(
                    model = %config.model_hash,
                    configured = ?config.context_window_tokens,
                    "skipping Antigravity model without a valid context window (4096..=10000000 tokens)"
                );
                continue;
            };
            let model = AntigravityModel {
                wire_id: config.model_hash.clone(),
                display_name: config.display_name.trim().to_owned(),
                context_window_tokens: Some(context_window_tokens),
                max_output_tokens: config.max_output_tokens(),
                supports_images: config.supports_images,
                supports_video: false,
                supports_pdf: supports_pdf(config),
                thinking: thinking_for(config),
                orchestrator,
                executor,
            };
            if model.wire_id.trim().is_empty() || model.display_name.is_empty() {
                continue;
            }
            models.push(model);
            included_configs.push(config.clone());
        }
        Self {
            models,
            configs: included_configs,
        }
    }
}

/// 从模型配置推导思考档位。
///
/// 默认档位来自模型库（OpenAI 兼容用 `reasoning_effort`，Claude 用
/// `anthropic_thinking_effort`）。目录里暴露多个档位时，Antigravity 才显示档位选择；
/// 宿主只保存一个生效值，所以这里按模型家族给出可尝试的档位集合，客户端选择会经
/// `@level` 映射回 provider 的 reasoning effort（不支持的档位由 effort fallback 重试）。
fn thinking_for(config: &ModelConfig) -> Option<ThinkingLevels> {
    let budget = config.thinking_budget_tokens.filter(|budget| *budget > 0);
    match config.model_type {
        ModelType::OpenAi => {
            let default = enabled_effort(config.reasoning_effort.as_deref())?;
            Some(ThinkingLevels::new(
                thinking_ladder(config.model_family, default),
                Some(default),
            ))
        }
        ModelType::Anthropic => {
            if budget.is_some() {
                // 固定 budget 与“档位”是两套语义，保持单档位，避免客户端改档位后
                // 预算被静默覆盖。
                return Some(ThinkingLevels::new(["high"], Some("high")));
            }
            // Anthropic 类型也给中转站用；显式归为 Claude 家族或默认家族但模型 id 带 claude
            // 的模型按 `anthropic_thinking_effort` 暴露思考，避免给普通兼容上游加档位。
            let claude_family = config.model_family == ModelFamily::Claude
                || (config.model_family == ModelFamily::Default
                    && config.model_id.to_ascii_lowercase().contains("claude"));
            if !claude_family {
                return None;
            }
            let default = enabled_effort(config.anthropic_thinking_effort.as_deref())?;
            Some(ThinkingLevels::new(
                thinking_ladder(ModelFamily::Claude, default),
                Some(default),
            ))
        }
    }
}

/// 模型家族可暴露给客户端的思考档位；配置里的默认档位不在标准集里时也带上。
fn thinking_ladder(family: ModelFamily, default: &'static str) -> Vec<&'static str> {
    let mut levels: Vec<&'static str> = match family {
        ModelFamily::DeepSeek => vec!["low", "high", "max", "off"],
        ModelFamily::Claude => vec!["low", "medium", "high", "xhigh", "max", "off"],
        _ => vec!["low", "medium", "high", "off"],
    };
    if !levels.contains(&default) {
        levels.push(default);
    }
    levels
}

fn enabled_effort(value: Option<&str>) -> Option<&'static str> {
    let level = LevelDefinition::normalize(value?)?;
    (level != "off").then_some(level)
}

/// 仅向真实支持 `ContentPart::Document` 的宿主协议暴露 `supportsPdf`。
fn supports_pdf(config: &ModelConfig) -> bool {
    config.model_type == ModelType::Anthropic
        || config.openai_endpoint.trim() == OPENAI_RESPONSES_ENDPOINT
}

#[cfg(test)]
pub(crate) fn test_config(hash: &str, display_name: &str) -> ModelConfig {
    ModelConfig {
        model_hash: hash.into(),
        sort_order: 0,
        display_name: display_name.into(),
        group_name: None,
        model_type: ModelType::OpenAi,
        model_family: ModelFamily::OpenAi,
        base_url: "https://example.com/v1".into(),
        use_full_url: false,
        api_key: "k".into(),
        tooltip_data: "{}".into(),
        model_id: "upstream-model".into(),
        reasoning_effort: Some("high".into()),
        openai_endpoint: crate::model::OPENAI_CHAT_ENDPOINT.into(),
        openai_extra_params_enabled: false,
        openai_extra_params: serde_json::json!({}),
        custom_headers_enabled: false,
        custom_headers: serde_json::json!({}),
        anthropic_extra_params_enabled: false,
        anthropic_extra_params: serde_json::json!({}),
        context_window_tokens: Some(200_000),
        max_completion_tokens: Some(8_192),
        anthropic_max_tokens: None,
        anthropic_thinking_effort: None,
        thinking_budget_tokens: None,
        supports_images: true,
        created_at_ms: 0,
        updated_at_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ModelFamily, ModelType, OPENAI_CHAT_ENDPOINT};

    fn config(
        hash: &str,
        display_name: &str,
        model_type: ModelType,
        reasoning_effort: Option<&str>,
        anthropic_effort: Option<&str>,
        budget: Option<u64>,
    ) -> ModelConfig {
        ModelConfig {
            model_hash: hash.into(),
            sort_order: 0,
            display_name: display_name.into(),
            group_name: None,
            model_type,
            model_family: if model_type == ModelType::Anthropic {
                ModelFamily::Claude
            } else {
                ModelFamily::OpenAi
            },
            base_url: "https://example.com/v1".into(),
            use_full_url: false,
            api_key: "k".into(),
            tooltip_data: "{}".into(),
            model_id: "upstream-model".into(),
            reasoning_effort: reasoning_effort.map(str::to_owned),
            openai_endpoint: OPENAI_CHAT_ENDPOINT.into(),
            openai_extra_params_enabled: false,
            openai_extra_params: serde_json::json!({}),
            custom_headers_enabled: false,
            custom_headers: serde_json::json!({}),
            anthropic_extra_params_enabled: false,
            anthropic_extra_params: serde_json::json!({}),
            context_window_tokens: Some(200_000),
            max_completion_tokens: Some(8_192),
            anthropic_max_tokens: None,
            anthropic_thinking_effort: anthropic_effort.map(str::to_owned),
            thinking_budget_tokens: budget,
            supports_images: true,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn exposes_openai_reasoning_levels_with_the_configured_default() {
        let models = AntigravityCatalog::from_configs(
            &[config(
                "aaa",
                "Model A",
                ModelType::OpenAi,
                Some("high"),
                None,
                None,
            )],
            &[],
        );
        assert_eq!(models.models.len(), 1);
        let model = &models.models[0];
        assert_eq!(model.wire_id, "aaa");
        assert_eq!(model.max_output_tokens, Some(8_192));
        let thinking = model.thinking.as_ref().expect("reasoning model");
        assert_eq!(thinking.levels(), ["low", "medium", "high", "off"]);
        assert_eq!(thinking.default(), Some("high"));
        assert_eq!(model.default_suffix(), Some("high"));
        assert!(model.exposes_variants());
        assert!(model.orchestrator && model.executor);
    }

    #[test]
    fn deepseek_models_expose_its_own_effort_ladder() {
        let mut deepseek = config("ds", "DeepSeek", ModelType::OpenAi, Some("max"), None, None);
        deepseek.model_family = ModelFamily::DeepSeek;
        let models = AntigravityCatalog::from_configs(&[deepseek], &[]);
        let thinking = models.models[0].thinking.as_ref().expect("reasoning model");
        assert_eq!(thinking.levels(), ["low", "high", "max", "off"]);
        assert_eq!(thinking.default(), Some("max"));
    }

    #[test]
    fn off_effort_is_not_a_thinking_model() {
        let models = AntigravityCatalog::from_configs(
            &[config(
                "aaa",
                "Model A",
                ModelType::OpenAi,
                Some("off"),
                None,
                None,
            )],
            &[],
        );
        assert!(models.models[0].thinking.is_none());
    }

    #[test]
    fn anthropic_requires_claude_family_or_an_explicit_budget() {
        let mut non_claude = config(
            "bbb",
            "Relay",
            ModelType::Anthropic,
            None,
            Some("high"),
            None,
        );
        non_claude.model_family = ModelFamily::Default;
        non_claude.model_id = "upstream-model".into();
        let models = AntigravityCatalog::from_configs(&[non_claude.clone()], &[]);
        assert!(models.models[0].thinking.is_none());

        let mut claude_id = non_claude.clone();
        claude_id.model_id = "anthropic/claude-sonnet-4-5".into();
        claude_id.anthropic_thinking_effort = Some("xhigh".into());
        let models = AntigravityCatalog::from_configs(&[claude_id], &[]);
        assert_eq!(
            models.models[0]
                .thinking
                .as_ref()
                .expect("model id hints Claude family")
                .levels(),
            ["low", "medium", "high", "xhigh", "max", "off"]
        );

        let with_budget = config(
            "ccc",
            "Relay 2",
            ModelType::Anthropic,
            None,
            None,
            Some(4_096),
        );
        let models = AntigravityCatalog::from_configs(&[with_budget], &[]);
        assert_eq!(
            models.models[0]
                .thinking
                .as_ref()
                .expect("budget implies thinking")
                .levels(),
            ["high"]
        );

        let claude = config(
            "ddd",
            "Claude",
            ModelType::Anthropic,
            None,
            Some("xhigh"),
            None,
        );
        let models = AntigravityCatalog::from_configs(&[claude], &[]);
        assert_eq!(
            models.models[0]
                .thinking
                .as_ref()
                .expect("claude effort")
                .levels(),
            ["low", "medium", "high", "xhigh", "max", "off"]
        );
    }

    #[test]
    fn bindings_filter_models_and_carry_roles() {
        let configs = [
            config("aaa", "Model A", ModelType::OpenAi, None, None, None),
            config("bbb", "Model B", ModelType::OpenAi, None, None, None),
        ];
        let binding = AntigravityBinding {
            model_hash: "bbb".into(),
            enabled: true,
            orchestrator: false,
            executor: true,
        };
        let models = AntigravityCatalog::from_configs(&configs, &[binding]);
        assert_eq!(models.models.len(), 1);
        assert_eq!(models.models[0].wire_id, "bbb");
        assert!(!models.models[0].orchestrator);
        assert!(models.models[0].executor);
    }

    #[test]
    fn disabled_or_roleless_bindings_are_skipped() {
        let configs = [
            config("aaa", "Model A", ModelType::OpenAi, None, None, None),
            config("bbb", "Model B", ModelType::OpenAi, None, None, None),
        ];
        let models = AntigravityCatalog::from_configs(
            &configs,
            &[
                AntigravityBinding {
                    model_hash: "aaa".into(),
                    enabled: false,
                    orchestrator: true,
                    executor: true,
                },
                AntigravityBinding {
                    model_hash: "bbb".into(),
                    enabled: true,
                    orchestrator: false,
                    executor: false,
                },
            ],
        );
        assert!(models.models.is_empty());
    }

    #[test]
    fn models_without_a_trustworthy_context_window_are_not_exposed() {
        let mut missing = config(
            "missing",
            "Missing Window",
            ModelType::OpenAi,
            None,
            None,
            None,
        );
        missing.context_window_tokens = None;
        let mut too_small = config("small", "Too Small", ModelType::OpenAi, None, None, None);
        too_small.context_window_tokens = Some(4_095);
        let mut too_large = config("large", "Too Large", ModelType::OpenAi, None, None, None);
        too_large.context_window_tokens = Some(10_000_001);
        let models = AntigravityCatalog::from_configs(&[missing, too_small, too_large], &[]);
        assert!(
            models.models.is_empty(),
            "缺窗口/越界模型不能暴露给 Antigravity"
        );
        assert!(models.configs.is_empty());
    }

    #[test]
    fn a_configured_context_window_is_carried_verbatim() {
        let mut model = config("valid", "Valid", ModelType::OpenAi, None, None, None);
        model.context_window_tokens = Some(286_000);
        let models = AntigravityCatalog::from_configs(&[model], &[]);
        assert_eq!(models.models.len(), 1);
        assert_eq!(models.models[0].context_window_tokens, Some(286_000));
    }
}
