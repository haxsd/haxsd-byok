//! 清理 `~/.gemini/config/config.json` 中残留的自定义执行模型槽位配置。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

const CUSTOM_PREFIXES: [&str; 7] = [
    "haxsd-exec/",
    "haxsd-exec-",
    "am-exec/",
    "am-exec-",
    "haxsd/",
    "byom/",
    "oplus/",
];

const CUSTOM_EXACT_PREFIXES: [&str; 2] = ["haxsd-exec-primary", "am-exec-primary"];

/// 判断模型标识是否属于自定义执行模型或自定义槽位（避开官方使用的 `0..=333` 与 `400..=737`）
pub fn is_custom_model_marker(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if CUSTOM_EXACT_PREFIXES.iter().any(|exact| lower == *exact)
        || CUSTOM_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("MODEL_PLACEHOLDER_M") {
        if let Ok(slot) = rest.parse::<u32>() {
            return (334..=399).contains(&slot) || (738..=1650).contains(&slot);
        }
    }
    false
}

/// 返回 Antigravity 桌面客户端共享用户配置路径 `~/.gemini/config/config.json`
pub fn antigravity_user_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".gemini").join("config").join("config.json"))
}

/// 检查默认配置文件是否存在自定义执行模型残留
pub fn has_residual_executor_config() -> bool {
    antigravity_user_config_path()
        .as_deref()
        .is_some_and(has_residual_executor_config_at)
}

/// 检查指定路径配置是否存在自定义执行模型残留
pub fn has_residual_executor_config_at(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    ["userSettings", "user_settings", "settings"]
        .iter()
        .filter_map(|key| doc.get(*key))
        .any(contains_custom_marker_recursive)
}

/// 清理默认 `~/.gemini/config/config.json` 中指向自定义模型的执行器配置键
pub fn cleanup_custom_executor_settings() -> std::io::Result<bool> {
    let Some(path) = antigravity_user_config_path() else {
        return Ok(false);
    };
    cleanup_custom_executor_settings_at(&path)
}

/// 清理默认配置，但仅在非测试隔离数据目录模式下执行，避免测试触碰用户真实环境。
pub fn cleanup_custom_executor_settings_if_managed() -> std::io::Result<bool> {
    if crate::config::isolated_data_dir_mode() {
        return Ok(false);
    }
    cleanup_custom_executor_settings()
}

/// 清理指定路径配置文件中指向自定义模型的执行器配置键，保留其余全部字段
pub fn cleanup_custom_executor_settings_at(path: &Path) -> std::io::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(false);
    }
    let mut doc: Value = serde_json::from_str(&raw)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

    let mut changed = false;
    for key in ["userSettings", "user_settings", "settings"] {
        if let Some(section) = doc.get_mut(key) {
            if strip_custom_markers_recursive(section) {
                changed = true;
            }
        }
    }
    if !changed {
        return Ok(false);
    }
    let formatted = format!(
        "{}\n",
        serde_json::to_string_pretty(&doc)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?
    );
    atomic_write_file(path, &formatted)?;
    Ok(true)
}

fn contains_custom_marker_recursive(val: &Value) -> bool {
    match val {
        Value::String(text) => is_custom_model_marker(text),
        Value::Object(map) => map.values().any(contains_custom_marker_recursive),
        Value::Array(arr) => arr.iter().any(contains_custom_marker_recursive),
        _ => false,
    }
}

fn strip_custom_markers_recursive(val: &mut Value) -> bool {
    match val {
        Value::Object(map) => {
            let mut changed = false;
            let keys_to_remove: Vec<String> = map
                .iter()
                .filter(|(_, value)| value.as_str().is_some_and(is_custom_model_marker))
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys_to_remove {
                map.remove(&key);
                changed = true;
            }
            for child in map.values_mut() {
                if strip_custom_markers_recursive(child) {
                    changed = true;
                }
            }
            changed
        }
        Value::Array(arr) => {
            let before = arr.len();
            arr.retain(|item| !item.as_str().is_some_and(is_custom_model_marker));
            let mut changed = arr.len() != before;
            for item in arr.iter_mut() {
                if strip_custom_markers_recursive(item) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

fn atomic_write_file(path: &Path, content: &str) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.json");
    let tmp_path = parent.join(format!(".{file_name}.haxsd-exec.tmp"));
    fs::write(&tmp_path, content.as_bytes())?;
    match fs::rename(&tmp_path, path) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            if let Err(write_err) = fs::write(path, content.as_bytes()) {
                let _ = fs::remove_file(&tmp_path);
                return Err(std::io::Error::new(
                    write_err.kind(),
                    format!("{rename_err}; fallback write failed: {write_err}"),
                ));
            }
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recognizes_custom_model_markers_and_slot_boundaries() {
        assert!(is_custom_model_marker("haxsd-exec/deepseek-chat"));
        assert!(is_custom_model_marker("haxsd-exec-primary"));
        assert!(is_custom_model_marker("am-exec/deepseek-chat"));
        assert!(is_custom_model_marker("am-exec-primary"));
        assert!(is_custom_model_marker("haxsd/abc-max"));
        assert!(is_custom_model_marker("byom/gpt-5"));
        assert!(is_custom_model_marker("oplus/test"));
        assert!(is_custom_model_marker("MODEL_PLACEHOLDER_M334"));
        assert!(is_custom_model_marker("MODEL_PLACEHOLDER_M399"));
        assert!(is_custom_model_marker("MODEL_PLACEHOLDER_M738"));
        assert!(is_custom_model_marker("MODEL_PLACEHOLDER_M1650"));

        assert!(!is_custom_model_marker(""));
        assert!(!is_custom_model_marker("MODEL_PLACEHOLDER_M0"));
        assert!(!is_custom_model_marker("MODEL_PLACEHOLDER_M333"));
        assert!(!is_custom_model_marker("MODEL_PLACEHOLDER_M400"));
        assert!(!is_custom_model_marker("MODEL_PLACEHOLDER_M737"));
        assert!(!is_custom_model_marker("MODEL_PLACEHOLDER_M1651"));
        assert!(!is_custom_model_marker("gemini-4-neon-high"));
        assert!(!is_custom_model_marker("claude-sonnet-5-5"));
    }

    #[test]
    fn cleanup_removes_residual_custom_executor_and_preserves_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = json!({
            "sidecars": {
                "swarm/swarm_board": {
                    "projectId": "proj-1",
                    "resolvedPermissions": {},
                    "schemaVersion": 1
                }
            },
            "userSettings": {
                "artifactReviewMode": "ARTIFACT_REVIEW_MODE_TURBO",
                "orchestratorExecutorModel": "MODEL_PLACEHOLDER_M335",
                "orchestratorModel": "MODEL_PLACEHOLDER_M532",
                "customAlias": "haxsd-exec/deepseek-chat",
                "legacyAlias": "am-exec/deepseek-flash",
                "executors": [
                    "MODEL_PLACEHOLDER_M18",
                    "MODEL_PLACEHOLDER_M336",
                    "haxsd-exec/glm-5",
                    "MODEL_PLACEHOLDER_M400"
                ],
                "themeMode": "THEME_MODE_DARK"
            }
        });
        fs::write(&path, serde_json::to_string_pretty(&original).unwrap()).unwrap();

        assert!(has_residual_executor_config_at(&path));
        assert!(cleanup_custom_executor_settings_at(&path).unwrap());
        assert!(!has_residual_executor_config_at(&path));
        assert!(!cleanup_custom_executor_settings_at(&path).unwrap());

        let updated: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(updated["userSettings"]
            .get("orchestratorExecutorModel")
            .is_none());
        assert!(updated["userSettings"].get("customAlias").is_none());
        assert!(updated["userSettings"].get("legacyAlias").is_none());
        assert_eq!(
            updated["userSettings"]["orchestratorModel"],
            "MODEL_PLACEHOLDER_M532"
        );
        assert_eq!(
            updated["userSettings"]["executors"],
            json!(["MODEL_PLACEHOLDER_M18", "MODEL_PLACEHOLDER_M400"])
        );
        assert_eq!(updated["userSettings"]["themeMode"], "THEME_MODE_DARK");
        assert_eq!(
            updated["sidecars"]["swarm/swarm_board"]["projectId"],
            "proj-1"
        );
    }

    #[test]
    fn cleanup_handles_custom_key_strings_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        assert!(!has_residual_executor_config_at(&missing));
        assert!(!cleanup_custom_executor_settings_at(&missing).unwrap());

        let path = dir.path().join("config.json");
        fs::write(
            &path,
            serde_json::to_string(&json!({
                "settings": {
                    "orchestratorExecutorModel": "haxsd-exec/deepseek-reasoner"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(has_residual_executor_config_at(&path));
        assert!(cleanup_custom_executor_settings_at(&path).unwrap());
        assert!(!has_residual_executor_config_at(&path));
    }
}
