//! Antigravity 宿主探测与启动。

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone, Debug)]
pub struct HostInstall {
    pub hub_exe: Option<PathBuf>,
}

pub fn detect_install() -> HostInstall {
    HostInstall {
        hub_exe: detect_hub(),
    }
}

fn detect_hub() -> Option<PathBuf> {
    // Windows/macOS 分支才会 push；Linux 上可变绑定只被读取，加注释与按平台豁免，
    // 避免 `-D unused-mut` 在仅做 workspace 检查的 Linux 任务里误报。
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(unused_mut))]
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(local);
            candidates.push(
                local
                    .join("Programs")
                    .join("antigravity")
                    .join("Antigravity.exe"),
            );
            candidates.push(local.join("Antigravity").join("Antigravity.exe"));
        }
        if let Some(program_files) = std::env::var_os("ProgramFiles") {
            candidates.push(
                PathBuf::from(program_files)
                    .join("Antigravity")
                    .join("Antigravity.exe"),
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        // `.app` 是 bundle 目录，`is_file()` 永远为假；必须探测 bundle 里的可执行文件。
        // Electron 版可执行名是 `Electron`，原生打包版是 `Antigravity`，两者都要覆盖。
        let mut bundles = vec![PathBuf::from("/Applications")];
        if let Some(home) = dirs::home_dir() {
            bundles.insert(0, home.join("Applications"));
        }
        for bundle in bundles {
            for exe in ["Electron", "Antigravity"] {
                candidates.push(bundle.join("Antigravity.app/Contents/MacOS").join(exe));
            }
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// 自定义模型生成用的占位 API key。
///
/// Antigravity 的内置 genai 客户端在构造时要求 Gemini API key，缺省直接报
/// `api key is required for Google AI backend`。这个值只用于满足客户端构造；
/// 请求会由本机 loopback 网关接管，不会到达 Google。
pub(crate) const GEMINI_API_KEY_PLACEHOLDER: &str = "haxsd-local";

/// 构造“带网关环境变量启动 Hub”的命令。
///
/// 只设置进程环境，不写任何用户配置；Hub 必须完全退出后再启动才会重新读取。
pub(crate) fn hub_command(exe: &Path, endpoint: &str) -> Command {
    // 用户自己配了 Gemini API key 就不要覆盖：那会把自定义模型切到 API-key 模式。
    let has_gemini_api_key = std::env::var_os("GEMINI_API_KEY")
        .filter(|value| !value.is_empty())
        .is_some();
    build_hub_command(exe, endpoint, has_gemini_api_key)
}

fn build_hub_command(exe: &Path, endpoint: &str, has_gemini_api_key: bool) -> Command {
    let mut command = Command::new(exe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // 父进程若是 Electron/Node 环境，这个变量会让 Hub 以 Node 模式启动并秒退。
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env("CLOUD_CODE_URL", endpoint)
        .env("GOOGLE_GEMINI_BASE_URL", endpoint)
        .env("AICODE_ENDPOINT_URL", endpoint);
    if !has_gemini_api_key {
        // 2026-12-04 真机验收：自定义模型（目录里的 gemini-api:// 条目）由内置 genai
        // 客户端生成，必须能构造客户端，否则 agent 直接失败。用进程环境注入占位值
        // 不会切换 Google 账号登录，也不会改变 CCPA 模型目录。
        // 不要把该值写进 Hub 设置页的 “Gemini API Key”：通过设置页保存并重启会把
        // 模型选择器整体切到 API-key 模式，隐藏 CCPA 目录和自定义模型。
        command.env("GEMINI_API_KEY", GEMINI_API_KEY_PLACEHOLDER);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0000_0008); // DETACHED_PROCESS
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn collect_envs(command: &Command) -> HashMap<std::ffi::OsString, std::ffi::OsString> {
        command
            .get_envs()
            .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned())))
            .collect()
    }

    #[test]
    fn launch_command_carries_the_gateway_endpoint() {
        let command = build_hub_command(
            Path::new(r"C:\fake\Antigravity.exe"),
            "http://127.0.0.1:43122",
            false,
        );
        assert_eq!(
            command.get_program(),
            std::ffi::OsStr::new(r"C:\fake\Antigravity.exe")
        );
        let envs = collect_envs(&command);
        for key in [
            "CLOUD_CODE_URL",
            "GOOGLE_GEMINI_BASE_URL",
            "AICODE_ENDPOINT_URL",
        ] {
            assert_eq!(
                envs.get(std::ffi::OsStr::new(key)).unwrap(),
                std::ffi::OsStr::new("http://127.0.0.1:43122")
            );
        }
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GEMINI_API_KEY")).unwrap(),
            std::ffi::OsStr::new(GEMINI_API_KEY_PLACEHOLDER),
            "the Hub needs a placeholder Gemini API key to build its genai client for custom models"
        );
    }

    /// 用户自己设了 Gemini API key 时必须原样保留：覆盖成占位值会让 Hub 认为
    /// 已在 API-key 模式，自定义模型仍然可用但原生模型鉴权语义会变。
    #[test]
    fn launch_command_preserves_an_existing_gemini_api_key() {
        let command = build_hub_command(
            Path::new(r"C:\fake\Antigravity.exe"),
            "http://127.0.0.1:43122",
            true,
        );
        let envs = collect_envs(&command);
        assert!(
            !envs.contains_key(std::ffi::OsStr::new("GEMINI_API_KEY")),
            "an existing GEMINI_API_KEY must not be overridden by the placeholder"
        );
    }
}
