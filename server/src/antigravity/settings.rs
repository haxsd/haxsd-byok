//! Antigravity 集成设置：开关、端口与模型绑定。

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

use super::{gateway::DEFAULT_PORT, source::AntigravityBinding};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AntigravitySettings {
    pub enabled: bool,
    pub port: u16,
    /// 空列表表示“暴露模型库里的全部模型”；非空时只暴露被绑定的模型。
    pub bindings: Vec<AntigravityBinding>,
}

impl Default for AntigravitySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
            bindings: Vec::new(),
        }
    }
}

impl AntigravitySettings {
    pub fn normalized(mut self) -> Self {
        self.bindings
            .iter_mut()
            .for_each(AntigravityBinding::normalize);
        self.bindings
            .retain(|binding| !binding.model_hash.is_empty());
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.port == 0 {
            return Err(Error::Config(
                "Antigravity gateway port must be non-zero".into(),
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(self.bindings.len());
        for binding in &self.bindings {
            let hash = binding.model_hash.trim();
            if hash.is_empty() {
                return Err(Error::Config(
                    "Antigravity model binding must include a model hash".into(),
                ));
            }
            if !seen.insert(hash.to_owned()) {
                return Err(Error::Config(format!(
                    "duplicate Antigravity model binding: {hash}"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(hash: &str) -> AntigravityBinding {
        AntigravityBinding::both(hash)
    }

    #[test]
    fn defaults_to_disabled_with_a_stable_port() {
        let settings = AntigravitySettings::default();
        assert!(!settings.enabled);
        assert_eq!(settings.port, DEFAULT_PORT);
        assert!(settings.bindings.is_empty());
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn rejects_zero_port_and_duplicate_bindings() {
        let settings = AntigravitySettings {
            port: 0,
            ..Default::default()
        };
        assert!(settings.validate().is_err());

        let settings = AntigravitySettings {
            bindings: vec![binding("abc"), binding("abc")],
            ..Default::default()
        };
        assert!(settings.validate().is_err());
    }

    #[test]
    fn normalized_trims_and_drops_empty_bindings() {
        let mutated = AntigravitySettings {
            enabled: true,
            port: 43_300,
            bindings: vec![
                AntigravityBinding {
                    model_hash: "  abc  ".into(),
                    enabled: true,
                    orchestrator: true,
                    executor: false,
                },
                binding("   "),
            ],
        }
        .normalized();
        assert_eq!(mutated.bindings.len(), 1);
        assert_eq!(mutated.bindings[0].model_hash, "abc");
    }

    #[test]
    fn round_trips_through_camel_case_json() {
        let settings = AntigravitySettings {
            enabled: true,
            port: 43_300,
            bindings: vec![binding("abc")],
        };
        let value = serde_json::to_value(&settings).unwrap();
        assert_eq!(value["bindings"][0]["modelHash"], "abc");
        let decoded: AntigravitySettings = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, settings);
    }
}
