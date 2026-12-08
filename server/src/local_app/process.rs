//! Terminates and relaunches the Cursor desktop process.
//!
//! 为什么要由我们启动它，而不是让用户自己双击：整条接管链路依赖 Cursor **启动那一刻**读到的
//! 代理信息。3.33.x 的 Agent Host 守护进程在 `UpdateAgentHostDaemonAuth` 首推里可能还不带
//! `proxySettings`（Electron 侧的路由表是异步加载的），这时守护进程只看环境变量；带
//! `HTTPS_PROXY` 启动它就会用代理兜底，不带就直连——直连到达不了本机代理，于是首轮请求被识别成
//! 「未知模型」。两个环境变量的差别用户既看不见也无法自己补，所以启动这一步必须由本应用完成。

use std::{path::Path, process::Stdio};

use tokio::process::Command;

use crate::{Error, Result};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 与 `CREATE_NO_WINDOW` 不同：新窗口独立于本进程，本进程退出不会顺手带走 Cursor。
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// 用户可以用它直接指定可执行文件，绕过安装登记探测（绿色版、非标准安装位置）。
const CURSOR_PATH_ENV: &str = "HAXSD_BYOK_CURSOR_PATH";

/// 本机代理地址必须直连：`NO_PROXY` 里留空的话，守护进程会把自己的 127.0.0.1 请求也送去
/// 那个正在被它请求的代理，端口不通时表现为超时而不是"没走代理"。
const LOCAL_NO_PROXY: &str = "127.0.0.1,localhost";

/// 环境变量的四种常见写法。上游 Electron 与 Node 的代理实现都分别认大小写两种拼法，
/// 只设一种等于在某些调用路径上等于没设。
const PROXY_ENV_KEYS: [&str; 4] = ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"];

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

pub async fn terminate_cursor() -> Result<()> {
    terminate_platform_cursor().await
}

/// 探测 Cursor（Grok Build）的可执行文件。
///
/// 顺序刻意是"用户指定 → 安装登记 → 约定路径"：登记表里有 `DisplayName` 和
/// `InstallLocation`，能跟着安装位置变；写死的默认路径只覆盖了默认安装方式。
/// 返回 `None` 表示这台机器上找不到，由调用方决定是报错还是让用户手动启动。
pub fn detect_cursor_executable() -> Option<std::path::PathBuf> {
    if let Some(configured) = std::env::var_os(CURSOR_PATH_ENV) {
        let configured = std::path::PathBuf::from(configured);
        if configured.is_file() {
            return Some(configured);
        }
    }
    detect_platform_cursor().or_else(|| {
        well_known_cursor_paths()
            .into_iter()
            .find(|candidate| candidate.is_file())
    })
}

/// 各平台上"安装登记"那一层探测。
#[cfg(windows)]
fn detect_platform_cursor() -> Option<std::path::PathBuf> {
    const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
    // 当前用户装的最优先，再看全机安装；同一个产品在两处都有登记时取先命中的。
    [
        &windows_registry::CURRENT_USER,
        &windows_registry::LOCAL_MACHINE,
    ]
    .into_iter()
    .find_map(|root| {
        let uninstall = root.open(UNINSTALL).ok()?;
        uninstall
            .keys()
            .ok()?
            .filter_map(|name| uninstall.open(&name).ok())
            .find_map(|entry| installed_cursor_from_entry(&entry))
    })
}

/// 一条卸载登记项是不是 Cursor（也可能是换了品牌的 Grok Build）。
#[cfg(windows)]
fn installed_cursor_from_entry(entry: &windows_registry::Key) -> Option<std::path::PathBuf> {
    let display_name = entry.get_string("DisplayName").unwrap_or_default();
    let name = display_name.to_ascii_lowercase();
    let is_cursor = name.contains("cursor") || name.contains("grok build");
    // 同机上可能还装着同类接管工具，它们也会登记一个名字里带 Cursor 的项。认错了启动的
    // 就变成对方，用户看到的是"按了重启却打开了另一个程序"。
    if !is_cursor || name.contains("byok") || name.contains("haxsd") {
        return None;
    }
    if let Ok(location) = entry.get_string("InstallLocation") {
        let candidate = Path::new(location.trim()).join(cursor_executable_name());
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let icon = entry.get_string("DisplayIcon").ok()?;
    parse_display_icon_path(&icon).filter(|candidate| candidate.is_file())
}

/// `DisplayIcon` 通常是 `"C:\path\Cursor.exe",0`，也可能只是裸路径。
fn parse_display_icon_path(raw: &str) -> Option<std::path::PathBuf> {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| trimmed.split(',').next().unwrap_or(trimmed))
        .trim();
    if unquoted.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(unquoted))
}

#[cfg(target_os = "macos")]
fn detect_platform_cursor() -> Option<std::path::PathBuf> {
    None
}

#[cfg(target_os = "linux")]
fn detect_platform_cursor() -> Option<std::path::PathBuf> {
    None
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn detect_platform_cursor() -> Option<std::path::PathBuf> {
    None
}

#[cfg(windows)]
fn cursor_executable_name() -> &'static str {
    "Cursor.exe"
}

#[cfg(not(windows))]
fn cursor_executable_name() -> &'static str {
    "Cursor"
}

/// 没有安装登记时的兜底路径。只覆盖各家安装器的默认位置。
fn well_known_cursor_paths() -> Vec<std::path::PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(
                Path::new(&local)
                    .join("Programs")
                    .join("cursor")
                    .join("Cursor.exe"),
            );
        }
        if let Some(program_files) = std::env::var_os("ProgramFiles") {
            candidates.push(Path::new(&program_files).join("cursor").join("Cursor.exe"));
            candidates.push(Path::new(&program_files).join("Cursor").join("Cursor.exe"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(
                Path::new(&home)
                    .join("Applications")
                    .join("Cursor.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("Cursor"),
            );
        }
        candidates.push(
            Path::new("/Applications")
                .join("Cursor.app")
                .join("Contents")
                .join("MacOS")
                .join("Cursor"),
        );
    }
    #[cfg(target_os = "linux")]
    {
        candidates.push(Path::new("/usr/bin/cursor").to_path_buf());
        candidates.push(Path::new("/usr/local/bin/cursor").to_path_buf());
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(Path::new(&home).join(".local").join("bin").join("cursor"));
        }
    }
    candidates
}

/// 组出"以某个代理启动 Cursor"的命令行。
///
/// `proxy_url` 为 `None` 时（官方模式）反而要**显式删掉**这几个变量：从桌面快捷方式启动
/// 时它们可能来自用户自己的 shell，接管撤销之后还留着的话，客户端会继续找本机代理。
/// 子进程的输出一律丢弃：`DETACHED_PROCESS` 的继承句柄若指回我们的管道，应用退出后
/// 日志写失败会让 Cursor 侧报一堆无关的 IO 错误。
pub(crate) fn build_launch_command(exe: &Path, proxy_url: Option<&str>) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // 从 Electron 里被当成 node 拉起过的环境可能残留这个变量，带着它启动 Cursor
        // 只会跑成一个没有窗口的 node 进程。
        .env_remove("ELECTRON_RUN_AS_NODE");
    match proxy_url {
        Some(url) => {
            for key in PROXY_ENV_KEYS {
                command.env(key, url);
            }
            command
                .env("NO_PROXY", LOCAL_NO_PROXY)
                .env("no_proxy", LOCAL_NO_PROXY);
        }
        None => {
            for key in PROXY_ENV_KEYS {
                command.env_remove(key);
            }
        }
    }
    #[cfg(windows)]
    command.creation_flags(DETACHED_PROCESS);
    command
}

/// 以 `proxy_url`（`None` = 官方模式，不带代理）启动 Cursor，返回实际启动的可执行文件。
pub async fn launch_cursor(proxy_url: Option<&str>) -> Result<std::path::PathBuf> {
    let exe = detect_cursor_executable().ok_or_else(|| {
        Error::Config(
            "could not find the Cursor / Grok Build executable; set HAXSD_BYOK_CURSOR_PATH or start it manually"
                .into(),
        )
    })?;
    launch_executable(&exe, proxy_url).await?;
    Ok(exe)
}

async fn launch_executable(exe: &Path, proxy_url: Option<&str>) -> Result<()> {
    let mut command = tokio::process::Command::from(build_launch_command(exe, proxy_url));
    command.kill_on_drop(false);
    command
        .spawn()
        .map_err(|error| Error::Config(format!("failed to launch {}: {error}", exe.display())))?;
    Ok(())
}

#[cfg(target_os = "macos")]
async fn terminate_platform_cursor() -> Result<()> {
    terminate_unix_process("Cursor").await
}

#[cfg(target_os = "linux")]
async fn terminate_platform_cursor() -> Result<()> {
    terminate_unix_process("cursor").await?;
    terminate_unix_process("Cursor").await
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn terminate_unix_process(name: &str) -> Result<()> {
    let running = Command::new("pgrep").args(["-x", name]).status().await?;
    if !running.success() {
        return match running.code() {
            Some(1) => Ok(()),
            _ => Err(Error::Config(format!(
                "failed to inspect the {name} process"
            ))),
        };
    }
    let terminated = Command::new("pkill").args(["-x", name]).status().await?;
    if terminated.success() || terminated.code() == Some(1) {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "failed to terminate the {name} process"
        )))
    }
}

#[cfg(target_os = "windows")]
async fn terminate_platform_cursor() -> Result<()> {
    let mut list = Command::new("tasklist");
    hide_console(&mut list);
    let processes = list
        .args(["/FI", "IMAGENAME eq Cursor.exe", "/NH", "/FO", "CSV"])
        .output()
        .await?;
    if !processes.status.success() {
        return Err(Error::Config(
            "failed to inspect the Cursor.exe process".into(),
        ));
    }
    if !String::from_utf8_lossy(&processes.stdout)
        .to_ascii_lowercase()
        .contains("cursor.exe")
    {
        return Ok(());
    }
    let mut kill = Command::new("taskkill");
    hide_console(&mut kill);
    let terminated = kill
        .args(["/F", "/T", "/IM", "Cursor.exe"])
        .status()
        .await?;
    if terminated.success() || terminated.code() == Some(128) {
        Ok(())
    } else {
        Err(Error::Config(
            "failed to terminate the Cursor.exe process".into(),
        ))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
async fn terminate_platform_cursor() -> Result<()> {
    Err(Error::Config(format!(
        "terminating Cursor is unsupported on {}",
        std::env::consts::OS
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `None` = 命令里没有提到这个变量；`Some(None)` = 显式删除；`Some(Some(v))` = 赋值为 `v`。
    ///
    /// 大小写口径跟着平台走：Windows 的环境块本身不分大小写，`Command` 会把 `https_proxy`
    /// 归一成 `HTTPS_PROXY`，四个拼法在表里合并成两个键；Unix 上它们是四个独立的键。
    /// 这里按平台真实规则比较，否则测的是操作系统的行为而不是我们的赋值逻辑。
    fn env_value(command: &std::process::Command, key: &str) -> Option<Option<String>> {
        let windows = cfg!(windows);
        command
            .get_envs()
            .find(|(name, _)| {
                let name = name.to_string_lossy();
                if windows {
                    name.eq_ignore_ascii_case(key)
                } else {
                    name == key
                }
            })
            .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
    }

    #[test]
    fn launch_command_injects_proxy_env_in_takeover_mode() {
        let command =
            build_launch_command(Path::new("/tmp/Cursor"), Some("http://127.0.0.1:61997"));
        for key in PROXY_ENV_KEYS {
            assert_eq!(
                env_value(&command, key),
                Some(Some("http://127.0.0.1:61997".to_string())),
                "{key} should carry the local proxy"
            );
        }
        assert_eq!(
            env_value(&command, "NO_PROXY"),
            Some(Some(LOCAL_NO_PROXY.to_string()))
        );
        assert_eq!(
            env_value(&command, "no_proxy"),
            Some(Some(LOCAL_NO_PROXY.to_string()))
        );
    }

    #[test]
    fn launch_command_clears_proxy_env_in_official_mode() {
        let command = build_launch_command(Path::new("/tmp/Cursor"), None);
        for key in PROXY_ENV_KEYS {
            // 显式删除 == 不继承父进程可能残留的值。
            assert_eq!(
                env_value(&command, key),
                Some(None),
                "{key} should be removed for the official mode"
            );
        }
        assert_eq!(env_value(&command, "NO_PROXY"), None);
    }

    #[test]
    fn display_icon_paths_drop_quotes_and_resource_index() {
        assert_eq!(
            parse_display_icon_path(r#""F:\app\cursor-app\cursor\Cursor.exe",0"#),
            Some(std::path::PathBuf::from(
                r"F:\app\cursor-app\cursor\Cursor.exe"
            ))
        );
        assert_eq!(
            parse_display_icon_path(r"F:\app\cursor\Cursor.exe,0"),
            Some(std::path::PathBuf::from(r"F:\app\cursor\Cursor.exe"))
        );
        assert_eq!(parse_display_icon_path("   "), None);
    }
}
