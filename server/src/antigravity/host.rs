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
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for fixed in [
            "/usr/bin/antigravity",
            "/usr/local/bin/antigravity",
            "/opt/antigravity/antigravity",
            "/opt/Antigravity/antigravity",
        ] {
            candidates.push(PathBuf::from(fixed));
        }
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join(".local/bin/antigravity"));
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                candidates.push(dir.join("antigravity"));
            }
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn matches_hub_exe_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("Antigravity.exe") || name.eq_ignore_ascii_case("Antigravity")
}

fn normalize_exe_path(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy();
    let trimmed = text.strip_prefix(r"\\?\").unwrap_or(&text);
    #[cfg(windows)]
    {
        trimmed.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_owned()
    }
}

fn paths_match_hub(candidate: &Path, hub: &Path) -> bool {
    normalize_exe_path(candidate) == normalize_exe_path(hub)
}

#[cfg(any(target_os = "linux", test))]
fn strip_deleted_executable_suffix(path: &str) -> &str {
    path.strip_suffix(" (deleted)").unwrap_or(path)
}

/// 枚举当前运行中、归属于本机 Antigravity Hub 的进程 PID。
///
/// 当 `detect_hub()` 能定位安装路径时，优先按完整可执行路径精确比对（避免误伤同名无关程序）；
/// 若无法查询某进程路径或宿主未在已知路径安装，再回退到精确文件名匹配，并始终排除当前进程自身。
fn matching_hub_pids(hub_exe: Option<&Path>) -> Vec<u32> {
    let self_pid = std::process::id();
    let mut pids = find_hub_pids(hub_exe);
    pids.retain(|&pid| pid != 0 && pid != self_pid);
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// 检查本机是否仍有 Antigravity Hub 实况进程在运行。
///
/// 不再读取 `~/.gemini/antigravity/daemon/hub_*.json` 里的陈旧 PID：旧会话残留文件在
/// Windows PID 复用后常与无关系统/日常进程撞号，导致退出 Hub 后仍长期误报未退出。
pub(crate) fn detect_running_hub() -> bool {
    let hub_exe = detect_hub();
    !matching_hub_pids(hub_exe.as_deref()).is_empty()
}

#[cfg(windows)]
fn windows_process_image_path(pid: u32) -> Option<PathBuf> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };

    // SAFETY: 标准只读进程查询句柄；函数退出前必然 CloseHandle。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buffer = vec![0_u16; 1024];
    let mut len = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 || len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(
        &buffer[..len as usize],
    )))
}

#[cfg(windows)]
fn windows_pid_matches_hub(hub_exe: Option<&Path>, image_path: Option<&Path>) -> bool {
    match hub_exe {
        Some(hub) => image_path.is_some_and(|path| paths_match_hub(path, hub)),
        None => true,
    }
}

#[cfg(windows)]
fn find_hub_pids(hub_exe: Option<&Path>) -> Vec<u32> {
    let mut pids = Vec::new();
    for_each_windows_process(|pid, name| {
        if !matches_hub_exe_name(name) {
            return;
        }
        if hub_exe.is_some() {
            let image_path = windows_process_image_path(pid);
            if !windows_pid_matches_hub(hub_exe, image_path.as_deref()) {
                return;
            }
        }
        pids.push(pid);
    });
    pids
}

#[cfg(windows)]
fn for_each_windows_process(mut visit: impl FnMut(u32, &str)) {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
    };

    // SAFETY: 标准 Toolhelp 进程快照枚举，结束时关闭快照句柄。
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return;
    }

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut has_next = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while has_next {
        let len = entry
            .szExeFile
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        visit(entry.th32ProcessID, &name);
        has_next = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }

    unsafe {
        CloseHandle(snapshot);
    }
}

#[cfg(all(test, windows))]
fn has_process_matching(mut matches: impl FnMut(&str) -> bool) -> bool {
    let mut found = false;
    for_each_windows_process(|_, name| {
        if !found && matches(name) {
            found = true;
        }
    });
    found
}

#[cfg(target_os = "linux")]
fn find_hub_pids(hub_exe: Option<&Path>) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid_str) = file_name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let raw_target = std::fs::read_link(entry.path().join("exe"));
        let Ok(raw_target) = raw_target else {
            continue;
        };
        let target = PathBuf::from(strip_deleted_executable_suffix(
            &raw_target.to_string_lossy(),
        ));
        let matched = match hub_exe {
            Some(hub) => paths_match_hub(&target, hub),
            None => target
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(matches_hub_exe_name),
        };
        if matched {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(all(test, target_os = "linux"))]
fn has_process_matching(mut matches: impl FnMut(&str) -> bool) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid_str) = file_name.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(target) = std::fs::read_link(entry.path().join("exe")) else {
            continue;
        };
        if let Some(name) = target.file_name().and_then(|value| value.to_str()) {
            if matches(name) {
                return true;
            }
        }
    }
    false
}

#[cfg(all(unix, not(target_os = "linux")))]
fn find_hub_pids(hub_exe: Option<&Path>) -> Vec<u32> {
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,comm="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_ps_pids(&String::from_utf8_lossy(&output.stdout), hub_exe)
}

#[cfg(any(all(test, not(windows)), all(unix, not(target_os = "linux"))))]
fn parse_ps_pids(output: &str, hub_exe: Option<&Path>) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(pid) = parts.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(comm) = parts
            .next()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let path = Path::new(comm);
        let matched = match hub_exe {
            Some(hub) => {
                paths_match_hub(path, hub)
                    || (!comm.contains('/')
                        && hub
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.eq_ignore_ascii_case(comm)))
            }
            None => {
                matches_hub_exe_name(comm)
                    || path
                        .file_name()
                        .and_then(|value| value.to_str())
                        .is_some_and(matches_hub_exe_name)
            }
        };
        if matched {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(windows)]
async fn terminate_hub_pids(pids: &[u32], force: bool) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    for &pid in pids {
        let mut command = tokio::process::Command::new("taskkill");
        if force {
            command.arg("/F");
        }
        command
            .args(["/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let status =
            match tokio::time::timeout(std::time::Duration::from_secs(5), command.status()).await {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => {
                    tracing::warn!(pid, %error, "failed to close Antigravity Hub pid");
                    continue;
                }
                Err(_) => {
                    tracing::warn!(pid, "timed out waiting for taskkill on Antigravity Hub pid");
                    continue;
                }
            };
        // 0 = 成功结束；128 = 进程在此刻已自行退出；优雅关闭未带 /F 时可能返回 1（无窗口或拒绝 WM_CLOSE），交由后续强制阶段兜底。
        if force && !status.success() && status.code() != Some(128) {
            tracing::warn!(pid, %status, "force close Antigravity Hub pid failed");
        }
    }
}

#[cfg(unix)]
async fn terminate_hub_pids(pids: &[u32], force: bool) {
    let signal = if force { "-KILL" } else { "-TERM" };
    for &pid in pids {
        let mut command = tokio::process::Command::new("kill");
        command
            .args([signal, &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status =
            match tokio::time::timeout(std::time::Duration::from_secs(5), command.status()).await {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => {
                    tracing::warn!(pid, signal, %error, "failed to signal Antigravity Hub pid");
                    continue;
                }
                Err(_) => {
                    tracing::warn!(
                        pid,
                        signal,
                        "timed out waiting for kill on Antigravity Hub pid"
                    );
                    continue;
                }
            };
        // kill 在进程已退出时返回 1，不当作致命错误。
        if force && !status.success() && status.code() != Some(1) {
            tracing::warn!(pid, signal, %status, "force close Antigravity Hub pid failed");
        }
    }
}

async fn scan_hub_pids(hub_exe: Option<PathBuf>) -> Vec<u32> {
    tokio::task::spawn_blocking(move || matching_hub_pids(hub_exe.as_deref()))
        .await
        .unwrap_or_default()
}

/// 先尝试按精确 PID 优雅关闭 Antigravity Hub，超时仍存活时再强制结束，并等待其释放单实例锁。
pub(crate) async fn force_stop_hub() -> crate::Result<()> {
    let hub_exe = detect_hub();
    let pids = scan_hub_pids(hub_exe.clone()).await;
    if pids.is_empty() {
        return Ok(());
    }

    terminate_hub_pids(&pids, false).await;
    for _ in 0..25 {
        if scan_hub_pids(hub_exe.clone()).await.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let remaining = scan_hub_pids(hub_exe.clone()).await;
    if remaining.is_empty() {
        return Ok(());
    }
    terminate_hub_pids(&remaining, true).await;

    for _ in 0..20 {
        if scan_hub_pids(hub_exe.clone()).await.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    Err(crate::Error::Config(
        "Antigravity Hub did not exit after force close; quit it manually and retry".into(),
    ))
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
    if has_gemini_api_key {
        tracing::info!(
            "preserving existing GEMINI_API_KEY from environment when launching Antigravity Hub"
        );
    }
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

    #[test]
    fn hub_exe_name_matching_rejects_unrelated_system_processes() {
        assert!(matches_hub_exe_name("Antigravity.exe"));
        assert!(matches_hub_exe_name("antigravity.exe"));
        assert!(matches_hub_exe_name("Antigravity"));
        assert!(!matches_hub_exe_name("svchost.exe"));
        assert!(!matches_hub_exe_name("cmd.exe"));
        assert!(!matches_hub_exe_name("IntelGraphicsSoftware.Service.exe"));
        assert!(!matches_hub_exe_name("haxsd-byok-desktop.exe"));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn live_process_enumeration_matches_current_exe_only() {
        let exe = std::env::current_exe().unwrap();
        let exe_name = exe.file_name().unwrap().to_str().unwrap();
        assert!(has_process_matching(
            |name| name.eq_ignore_ascii_case(exe_name)
        ));
        assert!(!has_process_matching(|name| {
            name.eq_ignore_ascii_case("__definitely_not_running_antigravity_test__.exe")
        }));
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

    #[test]
    fn hub_path_matching_is_exact_and_excludes_unrelated_locations() {
        #[cfg(windows)]
        {
            assert!(paths_match_hub(
                Path::new(r"C:\Users\Alice\AppData\Local\Programs\antigravity\Antigravity.exe"),
                Path::new(r"c:/users/alice/appdata/local/programs/antigravity/antigravity.exe"),
            ));
            assert!(!paths_match_hub(
                Path::new(r"C:\Temp\Antigravity.exe"),
                Path::new(r"C:\Users\Alice\AppData\Local\Programs\antigravity\Antigravity.exe"),
            ));
        }
        #[cfg(not(windows))]
        {
            assert!(paths_match_hub(
                Path::new("/opt/Antigravity/antigravity"),
                Path::new("/opt/Antigravity/antigravity"),
            ));
            assert!(!paths_match_hub(
                Path::new("/tmp/antigravity"),
                Path::new("/opt/Antigravity/antigravity"),
            ));
        }
    }

    #[test]
    fn matching_hub_pids_never_includes_current_process() {
        let current = std::env::current_exe().unwrap();
        let pids = matching_hub_pids(Some(&current));
        assert!(!pids.contains(&std::process::id()));
    }

    #[test]
    fn strips_deleted_executable_suffix() {
        assert_eq!(
            strip_deleted_executable_suffix("/opt/antigravity/antigravity (deleted)"),
            "/opt/antigravity/antigravity"
        );
        assert_eq!(
            strip_deleted_executable_suffix("/opt/antigravity/antigravity"),
            "/opt/antigravity/antigravity"
        );
    }

    #[test]
    fn parses_ps_output_by_exact_hub_path() {
        #[cfg(not(windows))]
        {
            let output = "  100 /opt/Antigravity/antigravity\n  200 /tmp/unrelated/Antigravity\n  300 Antigravity\n";
            let hub = Path::new("/opt/Antigravity/antigravity");
            assert_eq!(parse_ps_pids(output, Some(hub)), vec![100, 300]);
            assert_eq!(parse_ps_pids(output, None), vec![100, 200, 300]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn known_hub_path_requires_a_matching_image_path() {
        let hub = Path::new(r"C:\Users\Alice\AppData\Local\Programs\antigravity\Antigravity.exe");
        assert!(!windows_pid_matches_hub(Some(hub), None));
        assert!(windows_pid_matches_hub(None, None));
        assert!(windows_pid_matches_hub(Some(hub), Some(hub)));
    }
}
