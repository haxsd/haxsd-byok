//! 宿主模型到 Antigravity 目录条目的投影。

/// 注入条目的目录键前缀。
///
/// 角色开关里的键必须是**不带档位后缀**的同一个基础键：Antigravity 会把
/// `-<low|medium|high|xhigh|max>` 剥掉后再匹配（见逆向文档 `surfaces/cloudcode.md`）。
pub(crate) const CATALOG_KEY_PREFIX: &str = "haxsd";

/// 官方模型目录里的思考档位（顺序即展示顺序）。
///
/// `thinkingLevel` 的数值语义仍未证实；这里沿用既有产品的映射只作为目录字段，
/// 不据此推断上游行为。
const LEVELS: [LevelDefinition; 6] = [
    LevelDefinition {
        suffix: "low",
        display: "Low",
        number: 1,
    },
    LevelDefinition {
        suffix: "medium",
        display: "Medium",
        number: 2,
    },
    LevelDefinition {
        suffix: "high",
        display: "High",
        number: 3,
    },
    LevelDefinition {
        suffix: "xhigh",
        display: "Extra",
        number: 4,
    },
    LevelDefinition {
        suffix: "max",
        display: "Max",
        number: 4,
    },
    LevelDefinition {
        suffix: "off",
        display: "No thinking",
        number: 1,
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LevelDefinition {
    pub(crate) suffix: &'static str,
    pub(crate) display: &'static str,
    pub(crate) number: u32,
}

/// 一个宿主模型在 Antigravity 目录里的投影。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AntigravityModel {
    /// 稳定的 wire id；目录键是 `haxsd/<wire_id>`，请求里用 `gemini-api://<wire_id>`。
    /// 由调用方保证唯一且不含空白。
    pub wire_id: String,
    pub display_name: String,
    pub context_window_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub supports_images: bool,
    pub supports_video: bool,
    pub supports_pdf: bool,
    /// `None` 表示模型不思考；`Some` 至少暴露一个档位。
    pub thinking: Option<ThinkingLevels>,
    pub orchestrator: bool,
    pub executor: bool,
}

/// 一个思考模型可选的档位集合。
///
/// 构造时归一化并去重；未知档位直接忽略，避免把客户端传来的自由文本写进目录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThinkingLevels {
    levels: Vec<&'static str>,
    default: Option<&'static str>,
}

impl ThinkingLevels {
    /// `levels` 里的未知值会被忽略；结果为空时回落为 `high`。
    pub fn new<I, S>(levels: I, default: Option<&str>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut normalized = Vec::new();
        for level in levels {
            if let Some(level) = LevelDefinition::normalize(level.as_ref()) {
                if !normalized.contains(&level) {
                    normalized.push(level);
                }
            }
        }
        normalized.sort_by_key(|level| LevelDefinition::position(level));
        if normalized.is_empty() {
            normalized.push("high");
        }
        Self {
            levels: normalized,
            default: default.and_then(LevelDefinition::normalize),
        }
    }

    pub fn levels(&self) -> &[&'static str] {
        &self.levels
    }

    pub fn default(&self) -> Option<&'static str> {
        self.default
    }
}

impl AntigravityModel {
    pub fn catalog_key(&self) -> String {
        format!("{CATALOG_KEY_PREFIX}/{}", self.wire_id)
    }

    pub(crate) fn is_reasoning(&self) -> bool {
        self.thinking.is_some()
    }

    /// 有多个档位时才生成目录变体；单档位模型只出现一条。
    pub(crate) fn exposes_variants(&self) -> bool {
        self.thinking
            .as_ref()
            .is_some_and(|thinking| thinking.levels.len() > 1)
    }

    pub(crate) fn exposed_levels(&self) -> Vec<LevelDefinition> {
        let Some(thinking) = &self.thinking else {
            return Vec::new();
        };
        thinking
            .levels
            .iter()
            .filter_map(|suffix| LevelDefinition::by_suffix(suffix))
            .collect()
    }

    /// 默认档位：配置值可用就用它；否则优先 `high`；再否则第一个暴露的档位。
    ///
    /// `off` 在 `LEVELS` 里排最后，所以永远不会因为"取数组最后一项"被选中。
    pub(crate) fn default_suffix(&self) -> Option<&'static str> {
        let thinking = self.thinking.as_ref()?;
        if let Some(configured) = thinking.default {
            if thinking.levels.contains(&configured) {
                return Some(configured);
            }
        }
        if thinking.levels.contains(&"high") {
            return Some("high");
        }
        thinking.levels.first().copied()
    }
}

impl LevelDefinition {
    pub(crate) fn normalize(value: &str) -> Option<&'static str> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Some("off"),
            "minimal" | "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" | "extra" => Some("xhigh"),
            "max" => Some("max"),
            _ => None,
        }
    }

    pub(crate) fn by_suffix(suffix: &str) -> Option<Self> {
        LEVELS.iter().copied().find(|level| level.suffix == suffix)
    }

    pub(crate) fn position(suffix: &str) -> usize {
        LEVELS
            .iter()
            .position(|level| level.suffix == suffix)
            .unwrap_or(LEVELS.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_aliases_dedupes_and_orders_levels() {
        let levels = ThinkingLevels::new(["xhigh", "none", "low", "extra", "bogus"], Some("none"));
        assert_eq!(levels.levels(), ["low", "xhigh", "off"]);
        assert_eq!(levels.default(), Some("off"));
    }

    #[test]
    fn empty_levels_fall_back_to_high() {
        let levels = ThinkingLevels::new(["bogus"], Some("bogus"));
        assert_eq!(levels.levels(), ["high"]);
        assert_eq!(levels.default(), None);
    }

    fn model(thinking: Option<ThinkingLevels>) -> AntigravityModel {
        AntigravityModel {
            wire_id: "m1".into(),
            display_name: "Model One".into(),
            context_window_tokens: Some(200_000),
            max_output_tokens: Some(8_192),
            supports_images: true,
            supports_video: false,
            supports_pdf: false,
            thinking,
            orchestrator: true,
            executor: true,
        }
    }

    #[test]
    fn default_suffix_prefers_configured_then_high_then_first() {
        let configured = model(Some(ThinkingLevels::new(["low", "high"], Some("low"))));
        assert_eq!(configured.default_suffix(), Some("low"));

        let missing = model(Some(ThinkingLevels::new(["low", "high"], Some("max"))));
        assert_eq!(missing.default_suffix(), Some("high"));

        let no_high = model(Some(ThinkingLevels::new(["off", "low"], None)));
        assert_eq!(no_high.default_suffix(), Some("low"));

        assert_eq!(model(None).default_suffix(), None);
    }
}
