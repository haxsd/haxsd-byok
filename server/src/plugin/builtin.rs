//! Pre-installs bundled built-in plugins into the user's installed directory.
use std::fs;
use std::path::Path;

use serde_json::json;

use super::definition::write_if_changed;
use super::descriptor::{IntegrationActionDefinition, IntegrationDefinition};
use crate::Result;

/// 随二进制打包的内置插件文件;发布构建没有源码目录,靠这里预装。
const CODEX_AUTH: &[(&str, &str)] = &[
    (
        "plugin.json",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/codex-auth/plugin.json"
        )),
    ),
    (
        "main.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/codex-auth/main.ts"
        )),
    ),
    (
        "provider.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/codex-auth/provider.ts"
        )),
    ),
    (
        "models.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/codex-auth/models.ts"
        )),
    ),
    (
        "oauth.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/codex-auth/oauth.ts"
        )),
    ),
    (
        "resources.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/codex-auth/resources.ts"
        )),
    ),
    (
        "assets/codex.svg",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/codex-auth/assets/codex.svg"
        )),
    ),
];

const GROK_AUTH: &[(&str, &str)] = &[
    (
        "plugin.json",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/grok-auth/plugin.json"
        )),
    ),
    (
        "main.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/grok-auth/main.ts"
        )),
    ),
    (
        "provider.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/grok-auth/provider.ts"
        )),
    ),
    (
        "models.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/grok-auth/models.ts"
        )),
    ),
    (
        "oauth.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/grok-auth/oauth.ts"
        )),
    ),
    (
        "resources.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/grok-auth/resources.ts"
        )),
    ),
    (
        "assets/grok.svg",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/grok-auth/assets/grok.svg"
        )),
    ),
];

const ANTIGRAVITY_AUTH: &[(&str, &str)] = &[
    (
        "plugin.json",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/antigravity-auth/plugin.json"
        )),
    ),
    (
        "main.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/antigravity-auth/main.ts"
        )),
    ),
    (
        "provider.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/antigravity-auth/provider.ts"
        )),
    ),
    (
        "models.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/antigravity-auth/models.ts"
        )),
    ),
    (
        "oauth.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/antigravity-auth/oauth.ts"
        )),
    ),
    (
        "google_oauth.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/antigravity-auth/google_oauth.ts"
        )),
    ),
    (
        "resources.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/antigravity-auth/resources.ts"
        )),
    ),
    (
        "assets/antigravity.svg",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/antigravity-auth/assets/antigravity.svg"
        )),
    ),
];

const CLAUDE_CODE_AUTH: &[(&str, &str)] = &[
    (
        "plugin.json",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/plugin.json"
        )),
    ),
    (
        "main.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/main.ts"
        )),
    ),
    (
        "provider.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/provider.ts"
        )),
    ),
    (
        "models.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/models.ts"
        )),
    ),
    (
        "oauth.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/oauth.ts"
        )),
    ),
    (
        "resources.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/resources.ts"
        )),
    ),
    (
        "redact.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/redact.ts"
        )),
    ),
    (
        "runtime.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/runtime.ts"
        )),
    ),
    (
        "assets/claude.svg",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/claude-code-auth/assets/claude.svg"
        )),
    ),
];

const ORCHESTRATOR_PLUS: &[(&str, &str)] = &[
    (
        "plugin.json",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/orchestrator-plus/plugin.json"
        )),
    ),
    (
        "main.ts",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/orchestrator-plus/main.ts"
        )),
    ),
    (
        "assets/orchestrator-plus.svg",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/plugins/build-in/orchestrator-plus/assets/orchestrator-plus.svg"
        )),
    ),
];

const PLUGINS: &[(&str, &[(&str, &str)])] = &[
    ("codex-auth", CODEX_AUTH),
    ("grok-auth", GROK_AUTH),
    ("antigravity-auth", ANTIGRAVITY_AUTH),
    ("claude-code-auth", CLAUDE_CODE_AUTH),
    ("orchestrator-plus", ORCHESTRATOR_PLUS),
];

/// 发布构建只加载随应用签名的内置插件。第三方插件没有独立安装入口，
/// 不应仅凭一个用户目录里的 `plugin.json` 就获得账号 token 的读取能力。
/// 调试构建保留扫描全部目录，方便开发时热改插件。
///
/// 目录名和 manifest ID 必须同时匹配：只看 ID 时，用户可写目录里的同名 ID
/// 会顶替真正的内置插件，拿到该账号资源的 `privateData`。
pub(super) const ORCHESTRATOR_PLUS_PLUGIN_ID: &str = "dev.cursorbyok.plugins.orchestrator-plus";

/// 宿主内建功能扩展的静态能力声明：不依赖 Deno 运行时初始化，列表页即可见。
pub(super) fn builtin_integrations(plugin_id: &str) -> Vec<IntegrationDefinition> {
    if plugin_id != ORCHESTRATOR_PLUS_PLUGIN_ID {
        return Vec::new();
    }
    vec![IntegrationDefinition {
        id: "antigravity".to_owned(),
        display_name: json!({
            "en-US": "Antigravity Executor Model",
            "zh-CN": "Antigravity 自定义执行模型",
            "ru-RU": "Пользовательская модель исполнителя Antigravity",
        }),
        description: json!({
            "en-US": "Replace only the Executor Model in Antigravity Orchestrator mode with one model from your haxsd byok library, without changing the main model list or orchestrators.",
            "zh-CN": "在 Antigravity Orchestrator 模式下仅替换执行模型（Executor Model），复用 haxsd byok 已配置模型，不改动主模型列表与 Orchestrator 规划模型。",
            "ru-RU": "Заменяет только модель исполнителя в режиме Orchestrator Antigravity одной моделью из библиотеки haxsd byok без изменения основного списка моделей и оркестраторов.",
        }),
        actions: vec![IntegrationActionDefinition {
            id: "status".to_owned(),
            display_name: json!({
                "en-US": "Read status",
                "zh-CN": "读取状态",
                "ru-RU": "Прочитать состояние",
            }),
            description: serde_json::Value::Null,
            destructive: false,
        }],
    }]
}

/// 发布构建只加载随应用签名的内置插件。第三方插件没有独立安装入口，
pub(super) const BUILTIN_PLUGIN_DIRECTORIES: &[(&str, &str)] = &[
    ("codex-auth", "dev.cursorbyok.examples.codex-auth"),
    ("grok-auth", "dev.cursorbyok.examples.grok-auth"),
    (
        "antigravity-auth",
        "dev.cursorbyok.plugins.antigravity-auth",
    ),
    (
        "claude-code-auth",
        "dev.cursorbyok.plugins.claude-code-auth",
    ),
    (
        "orchestrator-plus",
        "dev.cursorbyok.plugins.orchestrator-plus",
    ),
];

/// 已退役且不再随宿主分发的内置插件目录：升级启动时清理磁盘残留，
/// 避免旧空壳插件在调试扫描或历史目录检查中重新露头。
const RETIRED_BUILTIN_DIRECTORIES: &[&str] = &[];

/// 把内置插件预装到 installed 目录。manifest 的 version 是缓存键:
/// 版本一致且受管文件逐字节匹配时零写盘;内容变化或版本变化时整目录同步并清理旧版本残留文件。
///
/// **改动任何内置插件的内容都必须同时升 `plugin.json` 的 version**, 否则已有安装的
/// 版本号不会变；内容校验会负责恢复被改动的受管文件，但版本号仍是明确的发布标识。
pub(super) fn install(installed: &Path) -> Result<()> {
    for name in RETIRED_BUILTIN_DIRECTORIES {
        let retired = installed.join(name);
        match fs::symlink_metadata(&retired) {
            Ok(metadata) => {
                let result = if metadata.is_dir() {
                    fs::remove_dir_all(&retired)
                } else {
                    fs::remove_file(&retired)
                };
                if let Err(error) = result {
                    tracing::warn!(
                        path = %retired.display(),
                        %error,
                        "failed to remove retired built-in plugin path"
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    path = %retired.display(),
                    %error,
                    "failed to inspect retired built-in plugin path"
                );
            }
        }
    }
    for (name, files) in PLUGINS {
        let directory = installed.join(name);
        if disk_version(&directory) == Some(embedded_version(files)?)
            && directory_matches(&directory, files)
        {
            continue;
        }
        write_plugin(&directory, files)?;
    }
    Ok(())
}

/// 版本号相同不代表内容没被改过；内置插件目录里的受管文件必须逐字节匹配，
/// 且目录里不得多出清单外的文件，否则恢复到嵌入副本。这样本地误改或替换不会在
/// 下次启动继续运行，旧版本遗留的已删文件也不会一直躺着。
fn directory_matches(directory: &Path, files: &[(&str, &str)]) -> bool {
    let contents_match = files.iter().all(|(relative, content)| {
        fs::read(directory.join(relative))
            .map(|actual| actual == content.as_bytes())
            .unwrap_or(false)
    });
    contents_match && only_known_files(directory, directory, files)
}

/// 目录树里只有清单内的文件且没有多余目录。
fn only_known_files(root: &Path, directory: &Path, files: &[(&str, &str)]) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if file_type.is_dir() {
            // 空目录也算多余：它是旧版本残留，不清理就会一直累积。
            let empty = std::fs::read_dir(&path).is_ok_and(|mut items| items.next().is_none());
            if empty || !only_known_files(root, &path, files) {
                return false;
            }
            continue;
        }
        if !files
            .iter()
            .any(|(relative, _)| root.join(relative) == path)
        {
            return false;
        }
    }
    true
}

fn embedded_version(files: &[(&str, &str)]) -> Result<String> {
    let manifest = files
        .iter()
        .find(|(name, _)| *name == "plugin.json")
        .map(|(_, content)| *content)
        .expect("built-in plugin bundles plugin.json");
    let value: serde_json::Value = serde_json::from_str(manifest)?;
    value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| crate::Error::Config("built-in plugin manifest requires version".into()))
}

fn disk_version(directory: &Path) -> Option<String> {
    let manifest = std::fs::read_to_string(directory.join("plugin.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    Some(value.get("version")?.as_str()?.to_owned())
}

fn write_plugin(directory: &Path, files: &[(&str, &str)]) -> Result<()> {
    for (relative, content) in files {
        let path = directory.join(relative);
        let parent = path.parent().expect("plugin file path has a parent");
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
        write_if_changed(&path, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    prune_unknown_files(directory, directory, files)?;
    Ok(())
}

/// 删除插件目录中不在嵌入清单里的文件与空目录(旧版本残留)。
fn prune_unknown_files(root: &Path, directory: &Path, files: &[(&str, &str)]) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            prune_unknown_files(root, &path, files)?;
            if std::fs::read_dir(&path)?.next().is_none() {
                std::fs::remove_dir(&path)?;
            }
            continue;
        }
        let known = files
            .iter()
            .any(|(relative, _)| root.join(relative) == path);
        if !known {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn embedded_main() -> &'static str {
        CODEX_AUTH
            .iter()
            .find(|(name, _)| *name == "main.ts")
            .unwrap()
            .1
    }

    #[test]
    fn install_restores_managed_files_when_version_is_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let plugin = root.path().join("codex-auth");

        install(root.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(plugin.join("main.ts")).unwrap(),
            embedded_main()
        );
        assert!(root
            .path()
            .join("antigravity-auth/assets/antigravity.svg")
            .is_file());
        assert!(root
            .path()
            .join("claude-code-auth/assets/claude.svg")
            .is_file());
        assert!(root.path().join("claude-code-auth/provider.ts").is_file());

        // 版本一致但受管文件被改动：启动时恢复嵌入副本并清理额外文件。
        std::fs::write(plugin.join("main.ts"), "edited").unwrap();
        std::fs::write(plugin.join("stale.ts"), "extra").unwrap();
        install(root.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(plugin.join("main.ts")).unwrap(),
            embedded_main()
        );
        assert!(!plugin.join("stale.ts").exists());

        // 版本变化：整目录同步回嵌入内容。
        let manifest = std::fs::read_to_string(plugin.join("plugin.json")).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        value["version"] = serde_json::Value::String("0.0.1".into());
        std::fs::write(plugin.join("plugin.json"), value.to_string()).unwrap();
        install(root.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(plugin.join("main.ts")).unwrap(),
            embedded_main()
        );
    }

    /// 受管文件一字未改、只多出一个旧版本遗留的文件：也算不匹配，启动时清掉。
    /// 只看清单里的文件会把这类残留一直留着，而它们可能被 import 到。
    #[test]
    fn a_stray_file_alone_triggers_a_restore() {
        let root = tempfile::tempdir().unwrap();
        let plugin = root.path().join("codex-auth");
        install(root.path()).unwrap();
        std::fs::write(plugin.join("legacy_helper.ts"), "extra").unwrap();
        std::fs::create_dir_all(plugin.join("old_dir")).unwrap();

        install(root.path()).unwrap();
        assert!(!plugin.join("legacy_helper.ts").exists());
        assert!(!plugin.join("old_dir").exists());
    }

    #[test]
    fn builtin_integrations_exposes_orchestrator_plus_without_deno_runtime() {
        let integrations = builtin_integrations(ORCHESTRATOR_PLUS_PLUGIN_ID);
        assert_eq!(integrations.len(), 1);
        assert_eq!(integrations[0].id, "antigravity");
        assert_eq!(
            integrations[0].display_name["zh-CN"],
            "Antigravity 自定义执行模型"
        );
        assert_eq!(integrations[0].actions.len(), 1);
        assert_eq!(integrations[0].actions[0].id, "status");
        assert!(builtin_integrations("dev.cursorbyok.plugins.antigravity-auth").is_empty());
    }

    #[test]
    fn install_installs_orchestrator_plus_builtin_plugin() {
        let root = tempfile::tempdir().unwrap();
        let plugin_dir = root.path().join("orchestrator-plus");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.json"), "{}").unwrap();
        std::fs::write(plugin_dir.join("stale.ts"), "stale").unwrap();

        install(root.path()).unwrap();
        assert!(plugin_dir.join("plugin.json").is_file());
        assert!(plugin_dir.join("main.ts").is_file());
        assert!(plugin_dir.join("assets/orchestrator-plus.svg").is_file());
        assert!(!plugin_dir.join("stale.ts").exists());
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(plugin_dir.join("plugin.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["id"], "dev.cursorbyok.plugins.orchestrator-plus");
        assert!(root.path().join("codex-auth/plugin.json").is_file());
        assert!(root.path().join("antigravity-auth/plugin.json").is_file());
    }

    #[test]
    fn install_restores_modified_orchestrator_plus_main_file() {
        let root = tempfile::tempdir().unwrap();
        let plugin_dir = root.path().join("orchestrator-plus");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("main.ts"), "tampered").unwrap();

        install(root.path()).unwrap();
        let embedded = ORCHESTRATOR_PLUS
            .iter()
            .find(|(name, _)| *name == "main.ts")
            .unwrap()
            .1;
        assert_eq!(
            std::fs::read_to_string(plugin_dir.join("main.ts")).unwrap(),
            embedded
        );
    }

    #[test]
    fn every_built_in_manifest_is_in_the_release_allowlist() {
        let mut seen = std::collections::HashSet::new();
        for (name, files) in PLUGINS {
            let manifest = files
                .iter()
                .find(|(path, _)| *path == "plugin.json")
                .map(|(_, content)| *content)
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(manifest).unwrap();
            let id = value["id"].as_str().unwrap();
            assert!(
                BUILTIN_PLUGIN_DIRECTORIES
                    .iter()
                    .any(|(directory, expected)| *directory == *name && *expected == id),
                "{name}: {id} is missing from BUILTIN_PLUGIN_DIRECTORIES"
            );
            assert!(
                seen.insert(id.to_owned()),
                "{name}: duplicate built-in id {id}"
            );
        }
        assert_eq!(seen.len(), BUILTIN_PLUGIN_DIRECTORIES.len());
    }

    /// 内置插件的相对导入必须全部在嵌入清单里。
    ///
    /// 发布构建只预装清单里的文件：漏一个运行时模块，插件在真实安装里就会
    /// import 失败，而源码目录跑 Deno 测试完全发现不了。这里直接按源码扫相对
    /// 导入，把清单和目录绑在一起。
    #[test]
    fn every_built_in_plugin_import_is_embedded() {
        for (name, files) in PLUGINS {
            let embedded: std::collections::HashSet<&str> =
                files.iter().map(|(path, _)| *path).collect();
            let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("plugins/build-in")
                .join(name);
            let mut stack = vec![directory.clone()];
            while let Some(current) = stack.pop() {
                for entry in std::fs::read_dir(&current).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if path.extension().and_then(|value| value.to_str()) != Some("ts") {
                        continue;
                    }
                    let file_name = path.file_name().unwrap().to_str().unwrap();
                    if file_name.ends_with("_test.ts") {
                        continue;
                    }
                    let source = std::fs::read_to_string(&path).unwrap();
                    for import in relative_imports(&source) {
                        let target = path.parent().unwrap().join(&import);
                        let relative = target
                            .strip_prefix(&directory)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                        assert!(
                            embedded.contains(relative.as_str()),
                            "{name}: {relative} is imported but not embedded"
                        );
                    }
                }
            }
        }
    }

    fn relative_imports(source: &str) -> Vec<String> {
        let mut imports = Vec::new();
        for line in source.lines() {
            let Some(index) = line.find("from \"./") else {
                continue;
            };
            let rest = &line[index + "from \"./".len()..];
            let Some(end) = rest.find('"') else {
                continue;
            };
            let target = &rest[..end];
            if target.ends_with(".ts") {
                imports.push(target.to_owned());
            }
        }
        imports
    }
}
