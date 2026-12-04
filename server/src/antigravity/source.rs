//! 宿主模型到 Antigravity 目录模型的投影。
//!
//! 这里只做纯转换：不读库、不改设置。调用方提供已保存的模型配置和绑定，
//! 网关在每次目录请求时使用同一份快照。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::model::{ModelConfig, ModelFamily, ModelType};

use super::model::{AntigravityModel, LevelDefinition, ThinkingLevels};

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
            let model = AntigravityModel {
                wire_id: config.model_hash.clone(),
                display_name: config.display_name.trim().to_owned(),
                context_window_tokens: config.context_window_tokens,
                max_output_tokens: config.max_output_tokens(),
                supports_images: config.supports_images,
                supports_video: false,
                supports_pdf: false,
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
/// 宿主配置只有一个生效档位，没有“可选档位列表”，所以这里最多暴露一个档位：
/// 模型在 Antigravity 里会带档位后缀，但不会出现子菜单。多档位选择属于插件设置，
/// 等宿主集成 API 落地后再由设置提供。
fn thinking_for(config: &ModelConfig) -> Option<ThinkingLevels> {
    let budget = config.thinking_budget_tokens.filter(|budget| *budget > 0);
    match config.model_type {
        ModelType::OpenAi => {
            let level = enabled_effort(config.reasoning_effort.as_deref())?;
            Some(ThinkingLevels::new([level], Some(level)))
        }
        ModelType::Anthropic => {
            if budget.is_some() {
                return Some(ThinkingLevels::new(["high"], Some("high")));
            }
            // Anthropic 类型也给中转站用；只有显式归为 Claude 家族的模型才按
            // `anthropic_thinking_effort` 暴露思考，避免给普通兼容上游加档位。
            if config.model_family != ModelFamily::Claude {
                return None;
            }
            let level = enabled_effort(config.anthropic_thinking_effort.as_deref())?;
            Some(ThinkingLevels::new([level], Some(level)))
        }
    }
}

fn enabled_effort(value: Option<&str>) -> Option<&'static str> {
    let level = LevelDefinition::normalize(value?)?;
    (level != "off").then_some(level)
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
    fn exposes_openai_reasoning_with_a_single_level() {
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
        assert_eq!(thinking.levels(), ["high"]);
        assert_eq!(thinking.default(), Some("high"));
        assert!(model.orchestrator && model.executor);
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
        let models = AntigravityCatalog::from_configs(&[non_claude.clone()], &[]);
        assert!(models.models[0].thinking.is_none());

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
            ["xhigh"]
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
}
