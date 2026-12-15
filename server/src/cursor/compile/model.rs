//! Resolves Cursor model selections to configured provider models.
use crate::{
    cursor::protocol::proto::agent::v1 as pb,
    model::{
        parse_token_count, ModelLatency, ModelSpec, ReasoningSpec, SubagentKind,
        SubagentModelOverride,
    },
    Error, Result,
};

pub fn requested_model(request: &pb::AgentRunRequest) -> Result<ModelSpec> {
    let details = request.model_details.as_ref();
    let model = if let Some(requested) = request.requested_model.as_ref() {
        from_requested(requested, details)?
    } else if let Some(model_id) = details
        .map(|model| model.model_id.as_str())
        .filter(|model| !model.is_empty())
    {
        ModelSpec {
            model_id: model_id.into(),
            display_name: details
                .map(|model| model.display_name.clone())
                .filter(|name| !name.is_empty()),
            family: Default::default(),
            reasoning: ReasoningSpec {
                // 只有 Cursor 明确点名要思考时才表态：两者都没有是"没指定"，
                // 交给模型配置兜底（Anthropic 的默认强度就在那里）。
                enabled: (details.is_some_and(|model| model.thinking_details.is_some()))
                    .then_some(true),
                effort: None,
                thinking_budget_tokens: None,
                prefer_effort: false,
            },
            latency: ModelLatency::Standard,
            max_output_tokens: None,
            context_window_tokens: None,
            supports_image_generation: false,
            extra_params: serde_json::json!({}),
            stop_sequences: Vec::new(),
            client: Default::default(),
        }
    } else {
        return Err(Error::Protocol("Cursor Run does not select a model".into()));
    };
    Ok(model)
}

pub fn overrides(
    request: &pb::AgentRunRequest,
) -> Result<Vec<(SubagentKind, SubagentModelOverride)>> {
    request
        .subagent_model_overrides
        .iter()
        .filter_map(|value| {
            use pb::subagent_model_override::Selection;
            let kind = subagent_kind(&value.subagent_type);
            let selection = match value.selection.as_ref() {
                Some(Selection::Model(model)) => {
                    if model.model_id == "default" {
                        SubagentModelOverride::Inherit
                    } else {
                        match from_requested(model, None) {
                            Ok(spec) => SubagentModelOverride::Explicit(spec),
                            Err(error) => return Some(Err(error)),
                        }
                    }
                }
                Some(Selection::Inherit(true)) => SubagentModelOverride::Inherit,
                Some(Selection::Disabled(true)) => SubagentModelOverride::Disabled,
                None | Some(Selection::Inherit(false) | Selection::Disabled(false)) => {
                    tracing::warn!(
                        subagent_type = %value.subagent_type,
                        "ignoring Cursor subagent model override without active selection"
                    );
                    return None;
                }
            };
            Some(Ok((kind, selection)))
        })
        .collect()
}

pub fn subagent_kind(value: &str) -> SubagentKind {
    if value == "generalPurpose" {
        SubagentKind::GeneralPurpose
    } else {
        SubagentKind::Named(value.into())
    }
}

fn from_requested(
    model: &pb::RequestedModel,
    details: Option<&pb::ModelDetails>,
) -> Result<ModelSpec> {
    let mut spec = ModelSpec {
        model_id: model.model_id.clone(),
        display_name: details
            .map(|model| model.display_name.clone())
            .filter(|name| !name.is_empty()),
        family: Default::default(),
        reasoning: ReasoningSpec {
            // `max_mode` / `thinking_details` 都没有时是"没指定"，不是"不要思考"。
            enabled: (model.max_mode
                || details.is_some_and(|model| model.thinking_details.is_some()))
            .then_some(true),
            effort: None,
            thinking_budget_tokens: None,
            prefer_effort: false,
        },
        latency: ModelLatency::Standard,
        max_output_tokens: None,
        context_window_tokens: None,
        supports_image_generation: false,
        extra_params: serde_json::json!({}),
        stop_sequences: Vec::new(),
        client: Default::default(),
    };
    let mut explicit_tier = None;
    for parameter in &model.parameters {
        match parameter.id.as_str() {
            "effort" | "reasoning" => {
                let effort = parameter.value.trim();
                if effort.is_empty() || effort == "none" {
                    // Cursor 点了"不思考"：这是显式关闭，模型配置的强度不得再把它打开。
                    spec.reasoning.enabled = Some(false);
                    spec.reasoning.effort = None;
                } else {
                    spec.reasoning.enabled = Some(true);
                    spec.reasoning.effort = Some(effort.to_string());
                }
            }
            "thinking" => {
                // 只有 `true` 才是"要思考"。`false` 保持"没表态"：思考强度是模型配置
                // 给的，把 Cursor 的模式默认值读成"显式关闭"会一次关掉所有 Anthropic 思考。
                if parse_bool(parameter) == Some(true) {
                    spec.reasoning.enabled = Some(true);
                }
            }
            "fast" => {
                if parse_bool(parameter) == Some(true) {
                    spec.latency = ModelLatency::Fast;
                }
            }
            "service_tier" => match parameter.value.trim() {
                "default" => explicit_tier = Some(ModelLatency::DefaultTier),
                "priority" | "fast" => explicit_tier = Some(ModelLatency::Fast),
                "ultrafast" => explicit_tier = Some(ModelLatency::Ultrafast),
                value => {
                    // 界面里选的值没生效时必须能从日志里看出“选了 A、实际变成 B”。
                    tracing::warn!(
                        parameter = "service_tier",
                        requested = value,
                        accepted = "standard",
                        reason = "unknown service tier for the selected model",
                        "ignoring unknown Cursor service tier"
                    );
                }
            },
            "context" => {
                if let Some(tokens) = parse_token_count(&parameter.value) {
                    spec.context_window_tokens = Some(tokens);
                } else {
                    tracing::warn!(
                        parameter = "context",
                        requested = %parameter.value,
                        accepted = "model default context window",
                        reason = "context token count is not a positive integer",
                        "ignoring invalid Cursor context token count"
                    );
                }
            }
            _ => {}
        }
    }
    if let Some(tier) = explicit_tier {
        spec.latency = tier;
    }
    Ok(spec)
}

fn parse_bool(parameter: &pb::requested_model::ModelParameterValue) -> Option<bool> {
    match parameter.value.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => {
            tracing::warn!(
                parameter = %parameter.id,
                requested = %parameter.value,
                accepted = "unchanged",
                reason = "boolean parameter accepts only true/false",
                "ignoring invalid Cursor boolean model parameter"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_cursor_efforts_reach_the_invocation_unchanged() {
        for effort in ["low", "medium", "high", "xhigh", "max", "custom-effort"] {
            let request = pb::AgentRunRequest {
                requested_model: Some(pb::RequestedModel {
                    model_id: "fixture-model".into(),
                    parameters: vec![pb::requested_model::ModelParameterValue {
                        id: "effort".into(),
                        value: effort.into(),
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            };
            let model = requested_model(&request).unwrap();
            assert_eq!(model.reasoning.enabled, Some(true));
            assert_eq!(model.reasoning.effort.as_deref(), Some(effort));
        }
    }

    #[test]
    fn requested_service_tier_is_separate_from_effort() {
        let requested = pb::RequestedModel {
            model_id: "responses-model".into(),
            parameters: [("service_tier", "ultrafast"), ("reasoning", "high")]
                .into_iter()
                .map(|(id, value)| pb::requested_model::ModelParameterValue {
                    id: id.into(),
                    value: value.into(),
                })
                .collect(),
            ..Default::default()
        };
        let model = from_requested(&requested, None).unwrap();
        assert_eq!(model.latency, ModelLatency::Ultrafast);
        assert_eq!(model.reasoning.effort.as_deref(), Some("high"));
    }

    #[test]
    fn service_tier_default_and_priority_are_distinct() {
        for (value, expected) in [
            ("default", ModelLatency::DefaultTier),
            ("priority", ModelLatency::Fast),
            ("ultrafast", ModelLatency::Ultrafast),
        ] {
            let requested = pb::RequestedModel {
                model_id: "responses-model".into(),
                parameters: vec![pb::requested_model::ModelParameterValue {
                    id: "service_tier".into(),
                    value: value.into(),
                }],
                ..Default::default()
            };
            assert_eq!(from_requested(&requested, None).unwrap().latency, expected);
        }
    }

    #[test]
    fn ignores_unknown_cursor_model_parameters() {
        let requested = pb::RequestedModel {
            model_id: "test-model".into(),
            parameters: vec![pb::requested_model::ModelParameterValue {
                id: "optimize_for".into(),
                value: "quality".into(),
            }],
            ..Default::default()
        };

        let model = from_requested(&requested, None).expect("unknown parameter should be ignored");

        assert_eq!(model.model_id, "test-model");
        assert_eq!(model.latency, ModelLatency::Standard);
        assert!(!model.reasoning.is_enabled());
    }

    #[test]
    fn unknown_service_tier_bool_and_context_parameters_are_ignored() {
        let requested = pb::RequestedModel {
            model_id: "future-model".into(),
            parameters: [
                ("service_tier", "flex"),
                ("thinking", "maybe"),
                ("fast", "1"),
                ("context", "unlimited"),
            ]
            .into_iter()
            .map(|(id, value)| pb::requested_model::ModelParameterValue {
                id: id.into(),
                value: value.into(),
            })
            .collect(),
            ..Default::default()
        };

        let model = from_requested(&requested, None)
            .expect("unknown model parameter values should degrade safely");
        assert_eq!(model.latency, ModelLatency::Standard);
        assert_eq!(model.reasoning.enabled, None);
        assert_eq!(model.context_window_tokens, None);
    }

    #[test]
    fn subagent_override_without_active_selection_is_ignored() {
        let request = pb::AgentRunRequest {
            subagent_model_overrides: vec![
                pb::SubagentModelOverride {
                    subagent_type: "explore".into(),
                    selection: Some(pb::subagent_model_override::Selection::Inherit(false)),
                },
                pb::SubagentModelOverride {
                    subagent_type: "shell".into(),
                    selection: Some(pb::subagent_model_override::Selection::Disabled(true)),
                },
            ],
            ..Default::default()
        };

        let resolved = overrides(&request).expect("inactive override should be ignored");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].0, SubagentKind::Named("shell".into()));
        assert!(matches!(resolved[0].1, SubagentModelOverride::Disabled));
    }
}
