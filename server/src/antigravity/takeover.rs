//! Antigravity IDE / CLI 配置接管。
//!
//! 只写已证实的字段：IDE 的 `jetski.cloudCodeUrl`，CLI 的
//! `customModelsConfig.customModels`。写入前备份一次；撤销只删自己写的值，
//! 不碰用户已有配置。IDE 的 settings.json 允许注释，读入时按 JSONC 解析，
//! 写回时会丢失注释——这一点在状态里明确暴露。

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;
use serde_json::{json, Value};

use crate::{Error, Result};

use super::model::AntigravityModel;

/// CLI 自定义模型的 URI 前缀（相对本机网关）。
fn cli_prefix(endpoint: &str) -> String {
    format!("gemini-api://{endpoint}/models/")
}

#[derive(Clone, Debug, Default)]
pub struct TakeoverPaths {
    pub ide_settings: Option<PathBuf>,
    pub cli_settings: Option<PathBuf>,
}

impl TakeoverPaths {
    pub fn discover() -> Self {
        Self {
            ide_settings: ide_settings_path(),
            cli_settings: cli_settings_path(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TakeoverStatus {
    pub ide: ClientTakeover,
    pub cli: ClientTakeover,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientTakeover {
    pub path: Option<String>,
    pub exists: bool,
    pub applied: bool,
    pub detail: Option<String>,
}

pub fn status(
    paths: &TakeoverPaths,
    endpoint: &str,
    models: &[AntigravityModel],
) -> TakeoverStatus {
    TakeoverStatus {
        ide: ide_status(paths.ide_settings.as_deref(), endpoint),
        cli: cli_status(paths.cli_settings.as_deref(), endpoint, models),
    }
}

pub fn apply(
    paths: &TakeoverPaths,
    endpoint: &str,
    models: &[AntigravityModel],
) -> Result<TakeoverStatus> {
    if let Some(path) = &paths.ide_settings {
        apply_ide(path, endpoint)?;
    }
    if let Some(path) = &paths.cli_settings {
        apply_cli(path, endpoint, models)?;
    }
    Ok(status(paths, endpoint, models))
}

pub fn revert(paths: &TakeoverPaths, endpoint: &str) -> Result<TakeoverStatus> {
    if let Some(path) = &paths.ide_settings {
        revert_ide(path, endpoint)?;
    }
    if let Some(path) = &paths.cli_settings {
        revert_cli(path, endpoint)?;
    }
    Ok(status(paths, endpoint, &[]))
}

fn ide_settings_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let appdata = std::env::var_os("APPDATA")?;
        Some(
            PathBuf::from(appdata)
                .join("Antigravity IDE")
                .join("User")
                .join("settings.json"),
        )
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn cli_settings_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(
        home.join(".gemini")
            .join("antigravity-cli")
            .join("settings.json"),
    )
}

fn ide_status(path: Option<&Path>, endpoint: &str) -> ClientTakeover {
    let Some(path) = path else {
        return ClientTakeover {
            path: None,
            exists: false,
            applied: false,
            detail: Some("Antigravity IDE settings path is not available".into()),
        };
    };
    let exists = path.is_file();
    let raw = exists.then(|| fs::read_to_string(path)).transpose();
    let (applied, detail) = match raw {
        Ok(Some(raw)) => match json5::from_str::<Value>(&raw) {
            Ok(doc) => (
                doc.pointer("/jetski/cloudCodeUrl").and_then(Value::as_str) == Some(endpoint),
                Some("JSONC comments are not preserved on write".into()),
            ),
            Err(error) => (
                false,
                Some(format!("settings.json cannot be parsed as JSONC: {error}")),
            ),
        },
        Ok(None) => (false, None),
        Err(error) => (false, Some(format!("cannot read settings.json: {error}"))),
    };
    ClientTakeover {
        path: Some(path.display().to_string()),
        exists,
        applied,
        detail,
    }
}

fn cli_status(path: Option<&Path>, endpoint: &str, models: &[AntigravityModel]) -> ClientTakeover {
    let Some(path) = path else {
        return ClientTakeover {
            path: None,
            exists: false,
            applied: false,
            detail: Some("Antigravity CLI settings path is not available".into()),
        };
    };
    let exists = path.is_file();
    let (applied, detail) = match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(doc) => {
                let count = doc
                    .pointer("/customModelsConfig/customModels")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.get("modelName").and_then(Value::as_str))
                            .filter(|name| name.starts_with(&cli_prefix(endpoint)))
                            .count()
                    })
                    .unwrap_or(0);
                (
                    count > 0,
                    Some(format!("{count}/{} configured model(s)", models.len())),
                )
            }
            Err(error) => (
                false,
                Some(format!("CLI settings.json is not valid JSON: {error}")),
            ),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (false, None),
        Err(error) => (false, Some(format!("cannot read CLI settings: {error}"))),
    };
    ClientTakeover {
        path: Some(path.display().to_string()),
        exists,
        applied,
        detail,
    }
}

fn apply_ide(path: &Path, endpoint: &str) -> Result<bool> {
    if !path.is_file() {
        // 不替 IDE 创建 settings.json：没有安装或从未启动过时，创建文件没有意义。
        return Ok(false);
    }
    let raw = fs::read_to_string(path)?;
    let mut doc: Value = json5::from_str(&raw)
        .map_err(|error| Error::Config(format!("cannot parse IDE settings.json: {error}")))?;
    if !doc.is_object() {
        return Err(Error::Config(
            "IDE settings.json is not a JSON object; leaving it untouched".into(),
        ));
    }
    let jetski = object_entry(&mut doc, "jetski")?
        .as_object_mut()
        .expect("object entry");
    let existing = jetski.get("cloudCodeUrl").and_then(Value::as_str);
    if existing == Some(endpoint) {
        return Ok(false);
    }
    if existing.is_some_and(|value| !is_loopback_url(value)) {
        return Err(Error::Config(
            "IDE jetski.cloudCodeUrl already points at a non-loopback URL; not overwriting".into(),
        ));
    }
    jetski.insert("cloudCodeUrl".into(), json!(endpoint));
    write_json(path, &doc)?;
    Ok(true)
}

fn revert_ide(path: &Path, endpoint: &str) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let raw = fs::read_to_string(path)?;
    let Ok(mut doc) = json5::from_str::<Value>(&raw) else {
        return Ok(false);
    };
    let Some(jetski) = doc.get_mut("jetski").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    if jetski.get("cloudCodeUrl").and_then(Value::as_str) != Some(endpoint) {
        return Ok(false);
    }
    jetski.remove("cloudCodeUrl");
    write_json(path, &doc)?;
    Ok(true)
}

fn apply_cli(path: &Path, endpoint: &str, models: &[AntigravityModel]) -> Result<bool> {
    let mut doc = read_json_object(path)?;
    let prefix = cli_prefix(endpoint);
    let models_value = ensure_array(&mut doc, &["customModelsConfig", "customModels"])?;
    let models_array = models_value
        .as_array_mut()
        .expect("customModels is an array");
    models_array.retain(|item| {
        item.get("modelName")
            .and_then(Value::as_str)
            .map(|name| !name.starts_with(&prefix))
            .unwrap_or(true)
    });
    for model in models {
        models_array.push(json!({
            "modelName": format!("{prefix}{}", model.wire_id),
            "label": model.display_name,
        }));
    }
    write_json(path, &doc)?;
    Ok(true)
}

fn revert_cli(path: &Path, endpoint: &str) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let raw = fs::read_to_string(path)?;
    let mut doc: Value = serde_json::from_str(&raw)
        .map_err(|error| Error::Config(format!("CLI settings.json is not valid JSON: {error}")))?;
    let Some(array) = doc
        .pointer_mut("/customModelsConfig/customModels")
        .and_then(Value::as_array_mut)
    else {
        return Ok(false);
    };
    let prefix = cli_prefix(endpoint);
    let before = array.len();
    array.retain(|item| {
        item.get("modelName")
            .and_then(Value::as_str)
            .map(|name| !name.starts_with(&prefix))
            .unwrap_or(true)
    });
    if array.len() == before {
        return Ok(false);
    }
    write_json(path, &doc)?;
    Ok(true)
}

fn read_json_object(path: &Path) -> Result<Value> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let doc: Value = serde_json::from_str(&raw).map_err(|error| {
                Error::Config(format!("CLI settings.json is not valid JSON: {error}"))
            })?;
            if !doc.is_object() {
                return Err(Error::Config(
                    "CLI settings.json is not a JSON object; leaving it untouched".into(),
                ));
            }
            Ok(doc)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(error) => Err(error.into()),
    }
}

fn object_entry<'a>(parent: &'a mut Value, key: &str) -> Result<&'a mut Value> {
    let root = parent
        .as_object_mut()
        .ok_or_else(|| Error::Config("settings.json is not a JSON object".into()))?;
    let entry = root.entry(key).or_insert_with(|| json!({}));
    if !entry.is_object() {
        return Err(Error::Config(format!(
            "settings.json has a non-object '{key}'; leaving it untouched"
        )));
    }
    Ok(entry)
}

fn ensure_array<'a>(doc: &'a mut Value, path: &[&str]) -> Result<&'a mut Value> {
    let mut current = doc;
    for key in &path[..path.len() - 1] {
        current = object_entry(current, key)?;
    }
    let key = path[path.len() - 1];
    let root = current
        .as_object_mut()
        .ok_or_else(|| Error::Config("CLI settings.json is not a JSON object".into()))?;
    let entry = root.entry(key).or_insert_with(|| json!([]));
    if !entry.is_array() {
        return Err(Error::Config(format!(
            "CLI settings.json has a non-array '{key}'; leaving it untouched"
        )));
    }
    Ok(entry)
}

fn write_json(path: &Path, doc: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    backup_once(path)?;
    let text = serde_json::to_string_pretty(doc)? + "\n";
    let temp = path.with_extension("haxsd.tmp");
    fs::write(&temp, text.as_bytes())?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&temp, path)?;
    Ok(())
}

fn backup_once(path: &Path) -> Result<()> {
    let backup = path.with_extension("haxsd.bak");
    if !backup.exists() && path.exists() {
        fs::copy(path, &backup)?;
    }
    Ok(())
}

fn is_loopback_url(raw: &str) -> bool {
    raw.starts_with("http://127.0.0.1:")
        || raw.starts_with("http://localhost:")
        || raw == "http://127.0.0.1"
        || raw == "http://localhost"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity::ThinkingLevels;

    fn model(wire: &str, display: &str) -> AntigravityModel {
        AntigravityModel {
            wire_id: wire.into(),
            display_name: display.into(),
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

    fn paths(directory: &Path) -> TakeoverPaths {
        TakeoverPaths {
            ide_settings: Some(directory.join("ide/settings.json")),
            cli_settings: Some(directory.join("cli/settings.json")),
        }
    }

    #[test]
    fn applies_and_reverts_ide_and_cli_without_touching_user_values() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let ide = paths.ide_settings.as_ref().unwrap();
        let cli = paths.cli_settings.as_ref().unwrap();
        fs::create_dir_all(ide.parent().unwrap()).unwrap();
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
        fs::write(
            ide,
            "{\n  // user comment\n  \"editor.fontSize\": 14,\n  \"jetski\": { \"cloudCodeUrl\": \"http://127.0.0.1:9999\" }\n}\n",
        )
        .unwrap();
        fs::write(
            cli,
            r#"{"customModelsConfig":{"customModels":[{"modelName":"user-model","label":"User"}]}}"#,
        )
        .unwrap();

        let endpoint = "http://127.0.0.1:43122";
        let models = [model("abc", "Model A")];
        let status = apply(&paths, endpoint, &models).unwrap();
        assert!(status.ide.applied);
        assert!(status.cli.applied);
        assert!(ide.with_extension("haxsd.bak").exists());
        let ide_doc: Value = serde_json::from_str(&fs::read_to_string(ide).unwrap()).unwrap();
        assert_eq!(ide_doc["editor.fontSize"], 14);
        assert_eq!(ide_doc["jetski"]["cloudCodeUrl"], endpoint);
        let cli_doc: Value = serde_json::from_str(&fs::read_to_string(cli).unwrap()).unwrap();
        let entries = cli_doc["customModelsConfig"]["customModels"]
            .as_array()
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[1]["modelName"],
            "gemini-api://http://127.0.0.1:43122/models/abc"
        );

        let status = revert(&paths, endpoint).unwrap();
        assert!(!status.ide.applied);
        assert!(!status.cli.applied);
        let ide_doc: Value = serde_json::from_str(&fs::read_to_string(ide).unwrap()).unwrap();
        assert!(ide_doc["jetski"].get("cloudCodeUrl").is_none());
        assert_eq!(ide_doc["editor.fontSize"], 14);
        let cli_doc: Value = serde_json::from_str(&fs::read_to_string(cli).unwrap()).unwrap();
        let entries = cli_doc["customModelsConfig"]["customModels"]
            .as_array()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["modelName"], "user-model");
    }

    #[test]
    fn refuses_to_overwrite_a_non_loopback_ide_url() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let ide = paths.ide_settings.as_ref().unwrap();
        fs::create_dir_all(ide.parent().unwrap()).unwrap();
        fs::write(
            ide,
            r#"{"jetski":{"cloudCodeUrl":"https://company.example"}}"#,
        )
        .unwrap();
        let error = apply(&paths, "http://127.0.0.1:43122", &[]).unwrap_err();
        assert!(error.to_string().contains("non-loopback"));
        assert_eq!(
            fs::read_to_string(ide).unwrap(),
            r#"{"jetski":{"cloudCodeUrl":"https://company.example"}}"#
        );
    }

    #[test]
    fn invalid_cli_json_is_left_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let cli = paths.cli_settings.as_ref().unwrap();
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
        fs::write(cli, "{not json").unwrap();
        assert!(apply(&paths, "http://127.0.0.1:43122", &[]).is_err());
        assert_eq!(fs::read_to_string(cli).unwrap(), "{not json");
        assert!(!cli.with_extension("haxsd.bak").exists());
    }
}
