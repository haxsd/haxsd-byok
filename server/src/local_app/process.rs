//! Terminates and relaunches the Cursor desktop process.
//!
//! 为什么要由我们启动它，而不是让用户自己双击：整条接管链路依赖 Cursor **启动那一刻**读到的
//! 代理信息。3.33.x 的 Agent Host 守护进程在 `UpdateAgentHostDaemonAuth` 首推里可能还不带
//! `proxySettings`（Electron 侧的路由表是异步加载的），这时守护进程只看环境变量；带
//! `HTTPS_PROXY` 启动它就会用代理兜底，不带就直连——直连到达不了本机代理，于是首轮请求被识别成
//! 「未知模型」。两个环境变量的差别用户既看不见也无法自己补，所以启动这一步必须由本应用完成。

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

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

/// 每条外部命令（`tasklist` / `taskkill` / `powershell.exe` WMI / `ps` / `kill`）的硬上限。
///
/// 整条终止链在 `CursorHarness::transition` 互斥锁里执行，而状态页每 ~2 秒就要拿同一把锁；
/// 单次 WMI、PowerShell 或 `taskkill` 挂起没有任何返回值就会让状态页永久卡住。
/// 超时只放弃这一次核验/终止并记一条告警，调用方仍会继续后面的清理步骤。
const PROCESS_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// 跑一条只读检查命令，超时直接杀掉子进程，绝不无限等。
async fn output_with_timeout(command: &mut Command, label: &str) -> Result<std::process::Output> {
    output_with_limit(command, label, PROCESS_CMD_TIMEOUT).await
}

/// 跑一条修改状态的命令（`taskkill` / `kill`），同样带硬上限。
async fn status_with_timeout(
    command: &mut Command,
    label: &str,
) -> Result<std::process::ExitStatus> {
    status_with_limit(command, label, PROCESS_CMD_TIMEOUT).await
}

async fn output_with_limit(
    command: &mut Command,
    label: &str,
    limit: Duration,
) -> Result<std::process::Output> {
    command.kill_on_drop(true);
    match tokio::time::timeout(limit, command.output()).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(timeout_error(label, limit)),
    }
}

async fn status_with_limit(
    command: &mut Command,
    label: &str,
    limit: Duration,
) -> Result<std::process::ExitStatus> {
    command.kill_on_drop(true);
    match tokio::time::timeout(limit, command.status()).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(timeout_error(label, limit)),
    }
}

fn timeout_error(label: &str, limit: Duration) -> Error {
    Error::Config(format!("{label} timed out after {}s", limit.as_secs()))
}

pub async fn terminate_cursor() -> Result<()> {
    let cursor_result = terminate_platform_cursor().await;
    // Cursor 3.33+（Grok Build）会把 agent-host-daemon 以 detached node.exe 进程拉起并保活 60 秒；
    // 只杀 Cursor.exe 会让随后新拉起的客户端直接复用旧 daemon，继续沿用旧代理/直连环境。
    // daemon 清理**不因主进程终止失败而跳过**：两个进程互不依赖，跳过只会留下更隐蔽的残留。
    terminate_agent_host_daemons().await;
    cursor_result
}

enum DaemonPidFile {
    DaemonJson(PathBuf),
    MoltenPid(PathBuf),
}

impl DaemonPidFile {
    fn path(&self) -> &Path {
        match self {
            Self::DaemonJson(path) | Self::MoltenPid(path) => path,
        }
    }

    fn parse_pid(&self, raw: &str) -> Option<u32> {
        match self {
            Self::DaemonJson(_) => parse_daemon_pid(raw),
            Self::MoltenPid(_) => parse_molten_daemon_pid(raw),
        }
    }
}

/// 官方 `engine.cjs`（3.33.34）的 backend 目录表：`@1752657` 的 `bIs` 给出三个根名，
/// `@1613085` 的 `Zxt` 正则给出 profile 后缀与 `backends/<hash>` 变体。三个根分别是
/// `~/.grok/agent-host-daemon`、`~/.molten-glass`、`~/.cursor-agents`，都可能带 profile
/// 后缀（如 `agent-host-daemon-beta`），并可能在下面再挂一层 `backends/<hash>`。
/// 只认 `.cursor/agent-host-daemon` 会漏掉除 Grok 之外的全部变体。
const GROK_ROOT: &str = ".grok";
const GROK_DAEMON_PREFIX: &str = "agent-host-daemon";
const MOLTEN_GLASS_ROOT: &str = ".molten-glass";
const CURSOR_AGENTS_ROOT: &str = ".cursor-agents";

fn agent_host_daemon_pid_files() -> Vec<DaemonPidFile> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    agent_host_daemon_pid_files_in(&home)
}

fn agent_host_daemon_pid_files_in(home: &Path) -> Vec<DaemonPidFile> {
    let mut dirs = Vec::new();
    // `~/.grok` 下只有 agent-host-daemon* 是 daemon 根，同级的 tool 缓存不能扫。
    if let Ok(entries) = std::fs::read_dir(home.join(GROK_ROOT)) {
        let mut candidates = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(daemon_root_name_matches)
            })
            .collect::<Vec<_>>();
        candidates.sort();
        for candidate in candidates {
            collect_daemon_dirs(candidate, &mut dirs);
        }
    }
    // `.molten-glass` 与 `.cursor-agents*` 直接挂在 home 下。
    if let Ok(entries) = std::fs::read_dir(home) {
        let mut candidates = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(home_daemon_root_name_matches)
            })
            .collect::<Vec<_>>();
        candidates.sort();
        for candidate in candidates {
            collect_daemon_dirs(candidate, &mut dirs);
        }
    }
    let mut seen = HashSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs.into_iter()
        .flat_map(|dir| {
            [
                DaemonPidFile::DaemonJson(dir.join("daemon.json")),
                DaemonPidFile::MoltenPid(dir.join("molten-daemon.pid")),
            ]
        })
        .collect()
}

fn daemon_root_name_matches(name: &str) -> bool {
    name == GROK_DAEMON_PREFIX || name.starts_with("agent-host-daemon-")
}

fn home_daemon_root_name_matches(name: &str) -> bool {
    name == MOLTEN_GLASS_ROOT || name == CURSOR_AGENTS_ROOT || name.starts_with(".cursor-agents-")
}

/// daemon 根目录本身，外加它下面 `backends/<hash>` 的每个变体。
fn collect_daemon_dirs(dir: PathBuf, out: &mut Vec<PathBuf>) {
    out.push(dir.clone());
    let backends = dir.join("backends");
    let Ok(entries) = std::fs::read_dir(&backends) else {
        return;
    };
    let mut children = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    out.extend(children);
}

fn parse_daemon_pid(raw: &str) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let pid = value.get("pid")?.as_u64()?;
    u32::try_from(pid).ok().filter(|pid| *pid != 0)
}

fn parse_molten_daemon_pid(raw: &str) -> Option<u32> {
    let token = raw.split_whitespace().next()?;
    token.parse::<u32>().ok().filter(|pid| *pid != 0)
}

fn is_agent_host_daemon_command_line(cmdline: &str) -> bool {
    let normalized = cmdline.to_ascii_lowercase();
    normalized.contains("agent-host-daemon") || normalized.contains("daemon.cjs")
}

async fn terminate_agent_host_daemons() {
    let mut seen = HashSet::new();
    for file in agent_host_daemon_pid_files() {
        let Ok(raw) = tokio::fs::read_to_string(file.path()).await else {
            continue;
        };
        let Some(pid) = file.parse_pid(&raw) else {
            continue;
        };
        if !seen.insert(pid) {
            continue;
        }
        if let Err(error) = terminate_daemon_if_verified(pid).await {
            tracing::warn!(
                pid,
                path = %file.path().display(),
                error = %error,
                "failed to terminate detached agent-host-daemon"
            );
        }
    }
}

#[cfg(windows)]
async fn terminate_daemon_if_verified(pid: u32) -> Result<()> {
    let script = format!(
        "(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}' -ErrorAction SilentlyContinue).CommandLine"
    );
    let mut inspect = Command::new("powershell.exe");
    hide_console(&mut inspect);
    let output = output_with_timeout(
        inspect.args(["-NoProfile", "-NonInteractive", "-Command", &script]),
        "agent-host-daemon command line inspection",
    )
    .await?;
    // 退出码非 0 说明核验本身失败（WMI 不可用、PowerShell 被策略拦下、超时被强制结束……）。
    // 绝不能当成"进程不属于 daemon"静默放过：那会留下一个仍指着旧代理的 daemon。
    if !output.status.success() {
        return Err(Error::Config(format!(
            "failed to inspect daemon pid {pid} (status {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let cmdline = String::from_utf8_lossy(&output.stdout);
    if !is_agent_host_daemon_command_line(&cmdline) {
        return Ok(());
    }
    let mut kill = Command::new("taskkill");
    hide_console(&mut kill);
    let terminated = status_with_timeout(
        kill.args(["/F", "/T", "/PID", &pid.to_string()]),
        "taskkill agent-host-daemon",
    )
    .await?;
    if terminated.success() || terminated.code() == Some(128) {
        tracing::info!(pid, "terminated detached agent-host-daemon");
        Ok(())
    } else {
        Err(Error::Config(format!(
            "taskkill exited with {:?} for daemon pid {pid}",
            terminated.code()
        )))
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn terminate_daemon_if_verified(pid: u32) -> Result<()> {
    let output = output_with_timeout(
        Command::new("ps").args(["-p", &pid.to_string(), "-o", "command="]),
        "agent-host-daemon command line inspection",
    )
    .await?;
    if !output.status.success() {
        // `ps` 对不存在的 PID 固定退出 1，那才是"本来就没有这个进程"。
        return match output.status.code() {
            Some(1) => Ok(()),
            code => Err(Error::Config(format!(
                "failed to inspect daemon pid {pid} (status {code:?}): {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))),
        };
    }
    let cmdline = String::from_utf8_lossy(&output.stdout);
    if !is_agent_host_daemon_command_line(&cmdline) {
        return Ok(());
    }
    let terminated = status_with_timeout(
        Command::new("kill").args(["-TERM", &pid.to_string()]),
        "kill agent-host-daemon",
    )
    .await?;
    if terminated.success() || terminated.code() == Some(1) {
        tracing::info!(pid, "terminated detached agent-host-daemon");
        Ok(())
    } else {
        Err(Error::Config(format!(
            "kill exited with {:?} for daemon pid {pid}",
            terminated.code()
        )))
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
async fn terminate_daemon_if_verified(_pid: u32) -> Result<()> {
    Ok(())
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
        let trimmed = location.trim().trim_matches('"');
        if !trimmed.is_empty() {
            let candidate = Path::new(trimmed).join(cursor_executable_name());
            if candidate.is_file() {
                return Some(candidate);
            }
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

/// 解析出要启动的可执行文件。
///
/// 与 `launch_executable` 分开，是为了让调用方能在**结束正在运行的 Cursor 之前**就失败：
/// 先杀后探测的话，探测失败（绿色版、非标准安装位置、`HAXSD_BYOK_CURSOR_PATH` 指错）就变成
/// "已经关掉、没能启动"，用户手上什么都不剩。
pub fn resolve_cursor_executable() -> Result<std::path::PathBuf> {
    detect_cursor_executable().ok_or_else(|| {
        Error::Config(
            "could not find the Cursor / Grok Build executable; set HAXSD_BYOK_CURSOR_PATH or start it manually"
                .into(),
        )
    })
}

pub async fn launch_executable(exe: &Path, proxy_url: Option<&str>) -> Result<()> {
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
    let running = status_with_timeout(Command::new("pgrep").args(["-x", name]), "pgrep").await?;
    if !running.success() {
        return match running.code() {
            Some(1) => Ok(()),
            _ => Err(Error::Config(format!(
                "failed to inspect the {name} process"
            ))),
        };
    }
    let terminated = status_with_timeout(Command::new("pkill").args(["-x", name]), "pkill").await?;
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
    let processes = output_with_timeout(
        list.args(["/FI", "IMAGENAME eq Cursor.exe", "/NH", "/FO", "CSV"]),
        "tasklist Cursor.exe",
    )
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
    let terminated = status_with_timeout(
        kill.args(["/F", "/T", "/IM", "Cursor.exe"]),
        "taskkill Cursor.exe",
    )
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
            parse_display_icon_path(
                r#""C:\Users\alice\AppData\Local\Programs\cursor\Cursor.exe",0"#
            ),
            Some(std::path::PathBuf::from(
                r"C:\Users\alice\AppData\Local\Programs\cursor\Cursor.exe"
            ))
        );
        assert_eq!(
            parse_display_icon_path(r"C:\Program Files\cursor\Cursor.exe,0"),
            Some(std::path::PathBuf::from(
                r"C:\Program Files\cursor\Cursor.exe"
            ))
        );
        assert_eq!(parse_display_icon_path("   "), None);
    }

    #[test]
    fn daemon_pid_parses_only_valid_positive_pids() {
        assert_eq!(
            parse_daemon_pid(r#"{"pid":20028,"cursorVersion":"3.33.34"}"#),
            Some(20028)
        );
        assert_eq!(parse_daemon_pid(r#"{"pid":0}"#), None);
        assert_eq!(parse_daemon_pid(r#"{"cursorVersion":"3.33.34"}"#), None);
        assert_eq!(parse_daemon_pid("not json"), None);
    }

    #[test]
    fn molten_daemon_pid_parses_only_valid_positive_pids() {
        assert_eq!(
            parse_molten_daemon_pid("7192 134412054707694630\n"),
            Some(7192)
        );
        assert_eq!(parse_molten_daemon_pid("7192"), Some(7192));
        assert_eq!(parse_molten_daemon_pid("0 134412054707694630"), None);
        assert_eq!(parse_molten_daemon_pid("   "), None);
        assert_eq!(parse_molten_daemon_pid("not-a-pid 123"), None);
    }

    /// 官方 `engine.cjs` backend 表里的三处根目录都要被扫到，且都要覆盖 profile 后缀与
    /// `backends/<hash>` 变体；不在表里的目录（旧的 `.cursor/agent-host-daemon`、
    /// `~/.grok` 下同级的其它目录）一个都不许出现。
    #[test]
    fn daemon_pid_file_discovery_covers_all_backend_roots_profiles_and_backends_subdirs() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let daemon_dirs = [
            ".grok/agent-host-daemon",
            ".grok/agent-host-daemon-beta/backends/abc123",
            ".molten-glass",
            ".molten-glass/backends/glass01",
            ".cursor-agents",
            ".cursor-agents-dev/backends/def456",
        ];
        for relative in daemon_dirs {
            let dir = root.join(relative);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("daemon.json"), r#"{"pid":1}"#).unwrap();
            std::fs::write(dir.join("molten-daemon.pid"), "1 1344\n").unwrap();
        }
        // 干扰项：旧的错误目录名，以及 `.grok` 下与 daemon 无关的子目录。
        let unrelated = [".cursor/agent-host-daemon", ".grok/tool-cache"];
        for relative in unrelated {
            let dir = root.join(relative);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("daemon.json"), r#"{"pid":2}"#).unwrap();
            std::fs::write(dir.join("molten-daemon.pid"), "2 1344\n").unwrap();
        }

        let discovered = agent_host_daemon_pid_files_in(root)
            .into_iter()
            .map(|file| {
                let path = file.path().strip_prefix(root).unwrap().to_path_buf();
                (path, matches!(file, DaemonPidFile::DaemonJson(_)))
            })
            .collect::<Vec<_>>();

        for relative in daemon_dirs {
            let dir = Path::new(relative);
            assert!(
                discovered.contains(&(dir.join("daemon.json"), true)),
                "missing {relative}/daemon.json in {discovered:?}"
            );
            assert!(
                discovered.contains(&(dir.join("molten-daemon.pid"), false)),
                "missing {relative}/molten-daemon.pid in {discovered:?}"
            );
        }
        for relative in unrelated {
            let dir = Path::new(relative);
            assert!(
                !discovered.iter().any(|(path, _)| path.starts_with(dir)),
                "{relative} must not be scanned: {discovered:?}"
            );
        }
    }

    /// 超时必须让调用方拿到错误而不是一直等：整条终止链跑在 `transition` 锁里，
    /// 一次挂住的外部命令就会让状态页永久卡死。
    #[tokio::test]
    async fn command_timeout_helper_aborts_hung_process() {
        #[cfg(windows)]
        let mut command = {
            let mut command = Command::new("powershell.exe");
            hide_console(&mut command);
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = Command::new("sleep");
            command.arg("30");
            command
        };

        let started = std::time::Instant::now();
        let error = output_with_limit(&mut command, "sleep", Duration::from_millis(200))
            .await
            .expect_err("a hung command must hit the timeout");
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the timeout must fire promptly, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn daemon_command_line_matcher_rejects_unrelated_node_processes() {
        assert!(is_agent_host_daemon_command_line(
            r"C:\Users\alice\AppData\Local\Programs\cursor\resources\app\resources\helpers\node.exe --disable-sigusr1 C:\Users\alice\AppData\Local\Programs\cursor\resources\app\extensions\cursor-agent-host\dist\agent-host-daemon\dist\bin\daemon.cjs --listen unix://\\.\pipe\grok-build-desktop-example"
        ));
        assert!(is_agent_host_daemon_command_line(
            "/Applications/Cursor.app/Contents/Resources/app/extensions/cursor-agent-host/dist/agent-host-daemon/dist/bin/daemon.cjs"
        ));
        assert!(!is_agent_host_daemon_command_line(
            r#""C:\Program Files\nodejs\node.exe" "npx-cli.js" "-y" "@upstash/context7-mcp""#
        ));
    }
}
