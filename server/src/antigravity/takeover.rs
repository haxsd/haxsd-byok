//! Antigravity IDE / CLI 配置接管。
//!
//! 只写已证实的字段：IDE 的 `jetski.cloudCodeUrl`，CLI 的
//! `customModelsConfig.customModels`。写入前备份；撤销时优先恢复用户原有的
//! loopback URL，而不是直接删除。本产品写过的 endpoint 会记录在状态文件里，
//! 端口变化后旧前缀条目也会被清掉。IDE 的 settings.json 允许注释，读入时按
//! JSONC 解析，写回时会丢失注释——这一点在状态里明确暴露。

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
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
    /// 记录“本产品写过哪些 endpoint、覆盖前的 IDE 值”，用于旧端点清理与恢复。
    pub state: Option<PathBuf>,
}

impl TakeoverPaths {
    pub fn discover() -> Self {
        let data_dir = crate::config::managed_data_dir().ok();
        Self {
            ide_settings: ide_settings_path(),
            cli_settings: cli_settings_path(),
            state: data_dir.map(|directory| directory.join("antigravity-takeover.json")),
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

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct TakeoverState {
    endpoints: Vec<String>,
    /// `Some(Value::Null)` 表示覆盖前原本没有 cloudCodeUrl；`None` 表示没有记录。
    ide_previous: Option<Value>,
}

impl TakeoverState {
    fn endpoints_with(&self, endpoint: &str) -> Vec<String> {
        let mut endpoints = self.endpoints.clone();
        if !endpoints.iter().any(|known| known == endpoint) {
            endpoints.push(endpoint.to_owned());
        }
        endpoints
    }

    fn remember(&mut self, endpoint: &str) {
        if !self.endpoints.iter().any(|known| known == endpoint) {
            self.endpoints.push(endpoint.to_owned());
        }
        // 只需覆盖最近几次；正常使用不会频繁换端口。
        if self.endpoints.len() > 8 {
            let excess = self.endpoints.len() - 8;
            self.endpoints.drain(..excess);
        }
    }
}

pub fn status(
    paths: &TakeoverPaths,
    endpoint: &str,
    models: &[AntigravityModel],
) -> TakeoverStatus {
    let state = load_state(paths);
    let endpoints = state.endpoints_with(endpoint);
    TakeoverStatus {
        ide: ide_status(paths.ide_settings.as_deref(), &endpoints, endpoint),
        cli: cli_status(paths.cli_settings.as_deref(), &endpoints, endpoint, models),
    }
}

pub fn apply(
    paths: &TakeoverPaths,
    endpoint: &str,
    models: &[AntigravityModel],
) -> Result<TakeoverStatus> {
    let mut state = load_state(paths);
    let endpoint_known = state.endpoints.iter().any(|known| known == endpoint);
    state.remember(endpoint);
    let ide_snapshot = snapshot(paths.ide_settings.as_deref());
    let cli_snapshot = snapshot(paths.cli_settings.as_deref());
    let result = (|| -> Result<()> {
        if let Some(path) = &paths.ide_settings {
            apply_ide(path, endpoint, &mut state)?;
        }
        if let Some(path) = &paths.cli_settings {
            apply_cli(path, &state.endpoints, endpoint, models, !endpoint_known)?;
        }
        save_state(paths, &state)
    })();
    if let Err(error) = result {
        restore_snapshot(paths.ide_settings.as_deref(), ide_snapshot);
        restore_snapshot(paths.cli_settings.as_deref(), cli_snapshot);
        return Err(error);
    }
    Ok(status(paths, endpoint, models))
}

pub fn revert(paths: &TakeoverPaths, endpoint: &str) -> Result<TakeoverStatus> {
    let mut state = load_state(paths);
    if state.endpoints.is_empty() {
        state.remember(endpoint);
    }
    let endpoints = state.endpoints_with(endpoint);
    if let Some(path) = &paths.ide_settings {
        revert_ide(path, &endpoints, state.ide_previous.as_ref())?;
    }
    if let Some(path) = &paths.cli_settings {
        revert_cli(path, &endpoints)?;
    }
    let cleared = TakeoverState::default();
    save_state(paths, &cleared)?;
    Ok(status(paths, endpoint, &[]))
}

/// 本产品是否还记录着一次接管（用于退出时决定是否需要恢复）。
pub fn was_applied(paths: &TakeoverPaths) -> bool {
    let state = load_state(paths);
    !state.endpoints.is_empty() || state.ide_previous.is_some()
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

fn load_state(paths: &TakeoverPaths) -> TakeoverState {
    let Some(path) = paths.state.as_deref() else {
        return TakeoverState::default();
    };
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_state(paths: &TakeoverPaths, state: &TakeoverState) -> Result<()> {
    let Some(path) = paths.state.as_deref() else {
        return Ok(());
    };
    let text = serde_json::to_string_pretty(state)? + "\n";
    write_bytes_atomic(path, text.as_bytes())
}

fn ide_status(path: Option<&Path>, endpoints: &[String], current: &str) -> ClientTakeover {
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
            Ok(doc) => {
                let value = doc
                    .pointer("/jetski/cloudCodeUrl")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let applied = value
                    .as_deref()
                    .is_some_and(|value| endpoints.iter().any(|endpoint| endpoint == value));
                let detail = if applied && !value.as_deref().is_some_and(|value| value == current) {
                    Some("Antigravity IDE still points at an earlier gateway endpoint".into())
                } else if applied {
                    Some("JSONC comments are not preserved on write".into())
                } else {
                    None
                };
                (applied, detail)
            }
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

fn cli_status(
    path: Option<&Path>,
    endpoints: &[String],
    current: &str,
    models: &[AntigravityModel],
) -> ClientTakeover {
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
        Ok(raw) => {
            match serde_json::from_str::<Value>(&raw) {
                Ok(doc) => {
                    let names = doc
                        .pointer("/customModelsConfig/customModels")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| item.get("modelName").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    let matches = |endpoint: &str| {
                        let prefix = cli_prefix(endpoint);
                        names
                            .iter()
                            .filter(|name| name.starts_with(&prefix))
                            .count()
                    };
                    let count: usize = endpoints.iter().map(|endpoint| matches(endpoint)).sum();
                    let current_count = matches(current);
                    let detail = if count > current_count {
                        Some("Antigravity CLI still contains models from an earlier gateway endpoint".into())
                    } else {
                        Some(format!(
                            "{current_count}/{} configured model(s)",
                            models.len()
                        ))
                    };
                    (count > 0, detail)
                }
                Err(error) => (
                    false,
                    Some(format!("CLI settings.json is not valid JSON: {error}")),
                ),
            }
        }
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

fn apply_ide(path: &Path, endpoint: &str, state: &mut TakeoverState) -> Result<bool> {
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
    let existing = jetski.get("cloudCodeUrl").cloned();
    if existing.as_ref().and_then(Value::as_str) == Some(endpoint) {
        return Ok(false);
    }
    if existing
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(|value| !is_loopback_url(value))
    {
        return Err(Error::Config(
            "IDE jetski.cloudCodeUrl already points at a non-loopback URL; not overwriting".into(),
        ));
    }
    if state.ide_previous.is_none() {
        state.ide_previous = Some(existing.unwrap_or(Value::Null));
    }
    jetski.insert("cloudCodeUrl".into(), json!(endpoint));
    write_json(path, &doc)?;
    Ok(true)
}

fn revert_ide(path: &Path, endpoints: &[String], previous: Option<&Value>) -> Result<bool> {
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
    let current = jetski.get("cloudCodeUrl").and_then(Value::as_str);
    if !current.is_some_and(|value| endpoints.iter().any(|endpoint| endpoint == value)) {
        return Ok(false);
    }
    match previous {
        Some(Value::Null) => {
            jetski.remove("cloudCodeUrl");
        }
        Some(value) => {
            jetski.insert("cloudCodeUrl".into(), value.clone());
        }
        None => {
            jetski.remove("cloudCodeUrl");
        }
    }
    write_json(path, &doc)?;
    Ok(true)
}

fn apply_cli(
    path: &Path,
    endpoints: &[String],
    endpoint: &str,
    models: &[AntigravityModel],
    reset: bool,
) -> Result<bool> {
    let mut doc = read_json_object(path)?;
    let prefix = cli_prefix(endpoint);
    let models_value = ensure_array(&mut doc, &["customModelsConfig", "customModels"])?;
    let models_array = models_value
        .as_array_mut()
        .expect("customModels is an array");
    // 先清掉本产品写过的所有 endpoint 前缀（包括旧端口），再写当前端口。
    let prefixes = endpoints
        .iter()
        .map(|endpoint| cli_prefix(endpoint))
        .chain(std::iter::once(cli_prefix(endpoint)))
        .collect::<Vec<_>>();
    models_array.retain(|item| {
        item.get("modelName")
            .and_then(Value::as_str)
            .map(|name| !prefixes.iter().any(|prefix| name.starts_with(prefix)))
            .unwrap_or(true)
    });
    let before = models_array.len();
    for model in models {
        models_array.push(json!({
            "modelName": format!("{prefix}{}", model.wire_id),
            "label": model.display_name,
        }));
    }
    if !reset && before == models_array.len() - models.len() {
        // 内容和上次一致时不重写文件。
        return Ok(false);
    }
    write_json(path, &doc)?;
    Ok(true)
}

fn revert_cli(path: &Path, endpoints: &[String]) -> Result<bool> {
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
    let prefixes = endpoints
        .iter()
        .map(|endpoint| cli_prefix(endpoint))
        .collect::<Vec<_>>();
    let before = array.len();
    array.retain(|item| {
        item.get("modelName")
            .and_then(Value::as_str)
            .map(|name| !prefixes.iter().any(|prefix| name.starts_with(prefix)))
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

fn snapshot(path: Option<&Path>) -> Option<Vec<u8>> {
    path.filter(|path| path.is_file())
        .and_then(|path| fs::read(path).ok())
}

fn restore_snapshot(path: Option<&Path>, snapshot: Option<Vec<u8>>) {
    let (Some(path), Some(bytes)) = (path, snapshot) else {
        return;
    };
    if let Err(error) = write_bytes_atomic(path, &bytes) {
        tracing::warn!(%error, path = %path.display(), "failed to restore Antigravity settings snapshot");
    }
}

fn write_json(path: &Path, doc: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(doc)? + "\n";
    write_bytes_atomic(path, text.as_bytes())
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    backup_once(path)?;
    let temp = unique_temp_path(path);
    fs::write(&temp, bytes)?;
    if let Err(error) = commit_temp(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

fn unique_temp_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".haxsd-{}-{serial}.tmp", std::process::id()));
    path.with_file_name(name)
}

#[cfg(windows)]
fn commit_temp(temp: &Path, path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    if path.exists() {
        let wide = |value: &Path| {
            value
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        let replaced = wide(path);
        let replacement = wide(temp);
        let replaced_ok = unsafe {
            ReplaceFileW(
                replaced.as_ptr(),
                replacement.as_ptr(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if replaced_ok != 0 {
            return Ok(());
        }
        // ReplaceFileW 在跨卷/权限异常时失败；退回 rename 前先把旧文件留作
        // `.haxsd.bak`，避免失败窗口里两个文件都不完整。
        let backup = path.with_extension("haxsd.bak");
        if !backup.exists() {
            let _ = fs::copy(path, &backup);
        }
        fs::remove_file(path)?;
    }
    fs::rename(temp, path)
}

#[cfg(not(windows))]
fn commit_temp(temp: &Path, path: &Path) -> std::io::Result<()> {
    fs::rename(temp, path)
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
            state: Some(directory.join("state/takeover.json")),
        }
    }

    fn write_ide(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn write_cli(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn applies_and_restores_ide_and_cli() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let ide = paths.ide_settings.as_ref().unwrap();
        let cli = paths.cli_settings.as_ref().unwrap();
        write_ide(
            ide,
            "{\n  // user comment\n  \"editor.fontSize\": 14,\n  \"jetski\": { \"cloudCodeUrl\": \"http://127.0.0.1:9999\" }\n}\n",
        );
        write_cli(
            cli,
            r#"{"customModelsConfig":{"customModels":[{"modelName":"user-model","label":"User"}]}}"#,
        );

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
        assert_eq!(ide_doc["jetski"]["cloudCodeUrl"], "http://127.0.0.1:9999");
        assert_eq!(ide_doc["editor.fontSize"], 14);
        let cli_doc: Value = serde_json::from_str(&fs::read_to_string(cli).unwrap()).unwrap();
        let entries = cli_doc["customModelsConfig"]["customModels"]
            .as_array()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["modelName"], "user-model");
    }

    #[test]
    fn reverting_removes_a_value_that_was_absent_before_apply() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let ide = paths.ide_settings.as_ref().unwrap();
        write_ide(ide, r#"{"editor.fontSize":14}"#);
        let endpoint = "http://127.0.0.1:43122";
        apply(&paths, endpoint, &[]).unwrap();
        revert(&paths, endpoint).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(ide).unwrap()).unwrap();
        assert!(doc["jetski"].get("cloudCodeUrl").is_none());
    }

    #[test]
    fn cleans_old_endpoint_entries() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let cli = paths.cli_settings.as_ref().unwrap();
        write_cli(
            cli,
            r#"{"customModelsConfig":{"customModels":[
                {"modelName":"gemini-api://http://127.0.0.1:24180/models/old"},
                {"modelName":"user-model","label":"User"}]}}"#,
        );
        let old = "http://127.0.0.1:24180";
        apply(&paths, old, &[model("old", "Old")]).unwrap();
        let new = "http://127.0.0.1:43122";
        apply(&paths, new, &[model("abc", "Model A")]).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(cli).unwrap()).unwrap();
        let names = doc["customModelsConfig"]["customModels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["modelName"].as_str())
            .collect::<Vec<_>>();
        assert!(!names.iter().any(|name| name.contains("24180")));
        assert!(!names.iter().any(|name| name.contains("43122/models/old")));
        assert!(names.iter().any(|name| name.ends_with("43122/models/abc")));
        assert!(names.contains(&"user-model"));

        // 撤销时两个端点的条目都应清掉。
        revert(&paths, new).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(cli).unwrap()).unwrap();
        let names = doc["customModelsConfig"]["customModels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["modelName"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["user-model"]);
    }

    #[test]
    fn refuses_to_overwrite_a_non_loopback_ide_url() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let ide = paths.ide_settings.as_ref().unwrap();
        write_ide(
            ide,
            r#"{"jetski":{"cloudCodeUrl":"https://company.example"}}"#,
        );
        let error = apply(&paths, "http://127.0.0.1:43122", &[]).unwrap_err();
        assert!(error.to_string().contains("non-loopback"));
        assert_eq!(
            fs::read_to_string(ide).unwrap(),
            r#"{"jetski":{"cloudCodeUrl":"https://company.example"}}"#
        );
    }

    #[test]
    fn invalid_cli_json_is_left_untouched_and_ide_is_rolled_back() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let ide = paths.ide_settings.as_ref().unwrap();
        let cli = paths.cli_settings.as_ref().unwrap();
        write_ide(ide, r#"{"editor.fontSize":14}"#);
        write_cli(cli, "{not json");
        assert!(apply(&paths, "http://127.0.0.1:43122", &[]).is_err());
        assert_eq!(fs::read_to_string(cli).unwrap(), "{not json");
        // CLI 失败时不能留下写了一半的 IDE。
        assert_eq!(
            fs::read_to_string(ide).unwrap(),
            r#"{"editor.fontSize":14}"#
        );
    }
}
