//! Terminates the Cursor desktop process and any detached Agent Host daemon.
//!
//! 客户端接管仍由 `settings.json` 驱动，不再由本应用带 `HTTP_PROXY` / `HTTPS_PROXY` 环境变量
//! 拉起 `Cursor.exe`：全局覆盖代理环境变量和 `NO_PROXY` 会污染整个子进程树，影响 MCP/CDP 工具
//! 与内置终端。

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::process::Command;

use crate::{Error, Result};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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
