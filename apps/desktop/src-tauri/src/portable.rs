//! 绿色免安装（portable）分发模式。
//!
//! 启用条件只有一个：可执行文件同目录存在 `portable.flag`。安装版不会带这个文件，
//! 所以同一份 exe 不会因为用户碰巧在旁边建了 `data` 目录就误用便携模式。
//!
//! 便携模式下所有可写状态都落在 `<exe 目录>\data`：
//! - 服务端数据库、日志、插件运行时与 CA：`HAXSD_BYOK_DATA_DIR`；
//! - WebView2 缓存：`WEBVIEW2_USER_DATA_FOLDER`（在 WebView 创建前设置才生效）。
//!
//! 先于 `StartupDiagnostics::initialize()` 调用；日志路径本身也依赖数据目录。
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

pub(crate) const FLAG_FILE_NAME: &str = "portable.flag";
pub(crate) const DATA_DIRECTORY_NAME: &str = "data";
const PORTABLE_ENV_NAME: &str = "HAXSD_BYOK_PORTABLE";
const DATA_DIR_ENV_NAME: &str = "HAXSD_BYOK_DATA_DIR";
const WEBVIEW2_DATA_ENV_NAME: &str = "WEBVIEW2_USER_DATA_FOLDER";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PortableLayout {
    pub data_dir: PathBuf,
    pub webview2_dir: PathBuf,
}

/// 只做纯路径判定，便于用例覆盖；读取环境与建目录在 `activate` 里。
fn layout_for(
    executable_dir: &Path,
    flag_present: bool,
    explicit: bool,
    data_override: Option<&Path>,
) -> Result<Option<PortableLayout>, String> {
    if !flag_present && !explicit {
        return Ok(None);
    }
    let data_dir = match data_override {
        Some(directory) if directory.is_absolute() => directory.to_owned(),
        // 相对路径会被解析到当前工作目录，绿色版的数据就会跟着启动方式乱跑。
        Some(directory) => {
            return Err(format!(
                "{DATA_DIR_ENV_NAME} must be an absolute path: {}",
                directory.display()
            ));
        }
        None => executable_dir.join(DATA_DIRECTORY_NAME),
    };
    let webview2_dir = data_dir.join("webview2");
    Ok(Some(PortableLayout {
        data_dir,
        webview2_dir,
    }))
}

/// 环境变量里的布尔值：空串、`0`、`false`、`no`、`off` 视为假（不区分大小写），其余视为真。
/// 与服务端 `config::portable_mode` 的口径一致。
fn flag_truthy(value: &std::ffi::OsStr) -> bool {
    let Some(value) = value.to_str() else {
        return true;
    };
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

fn create_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|error| format!("cannot create {}: {error}", path.display()))
}

/// 写一个探测文件确认目录可写。服务端启动时建库失败只会体现在日志里，用户看到的是"什么都没发生"，
/// 所以这里先失败并告诉用户目录不可写。
fn probe_writable(directory: &Path) -> Result<(), String> {
    // 主进程和退出清理助手可能同时激活便携模式；固定文件名会互相删除探测文件。
    let probe = directory.join(format!(".write-probe-{}", std::process::id()));
    fs::write(&probe, b"")
        .map_err(|error| format!("{} is not writable: {error}", directory.display()))?;
    fs::remove_file(&probe).map_err(|error| {
        format!(
            "cannot remove probe file in {}: {error}",
            directory.display()
        )
    })
}

fn io_error(error: io::Error) -> String {
    error.to_string()
}

pub(crate) fn is_active() -> bool {
    env::var_os(PORTABLE_ENV_NAME).is_some_and(|value| flag_truthy(&value))
}

/// 激活便携模式并返回布局；未带 `portable.flag`（也不是显式便携启动）时返回 `Ok(None)`。
///
/// 用户明确要求便携、但目录建不了或不可写时返回 `Err`：静默退回安装模式会让数据写到用户主目录，
/// 而用户以为都在 U 盘里，这是比启动失败更糟的结果。
pub(crate) fn activate() -> Result<Option<PortableLayout>, String> {
    let executable = env::current_exe().map_err(io_error)?;
    let executable_dir = executable
        .parent()
        .ok_or_else(|| format!("executable path has no parent: {}", executable.display()))?;
    let explicit = env::var_os(PORTABLE_ENV_NAME).is_some_and(|value| flag_truthy(&value));
    let flag_present = executable_dir.join(FLAG_FILE_NAME).is_file();
    let data_override = env::var_os(DATA_DIR_ENV_NAME).map(PathBuf::from);
    let Some(layout) = layout_for(
        executable_dir,
        flag_present,
        explicit,
        data_override.as_deref(),
    )?
    else {
        return Ok(None);
    };
    create_dir(&layout.data_dir)?;
    create_dir(&layout.webview2_dir)?;
    probe_writable(&layout.data_dir)?;

    // 供服务端 `/app-info` 和前端能力判断读取；只在本次进程内生效。
    env::set_var(PORTABLE_ENV_NAME, "1");
    if env::var_os(DATA_DIR_ENV_NAME).is_none() {
        env::set_var(DATA_DIR_ENV_NAME, &layout.data_dir);
    }
    if env::var_os(WEBVIEW2_DATA_ENV_NAME).is_none() {
        env::set_var(WEBVIEW2_DATA_ENV_NAME, &layout.webview2_dir);
    }
    Ok(Some(layout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_flag_and_no_explicit_mode_stays_installed() {
        assert_eq!(
            layout_for(Path::new(r"C:\apps\byok"), false, false, None).unwrap(),
            None
        );
    }

    #[test]
    fn flag_puts_data_next_to_the_executable() {
        let root = std::env::temp_dir().join("byok");
        let layout = layout_for(&root, true, false, None).unwrap().unwrap();
        assert_eq!(layout.data_dir, root.join("data"));
        assert_eq!(layout.webview2_dir, root.join("data").join("webview2"));
    }

    #[test]
    fn explicit_data_override_wins_and_webview_cache_follows_it() {
        let root = std::env::temp_dir().join("byok");
        let override_dir = std::env::temp_dir().join("byok-data");
        let layout = layout_for(&root, false, true, Some(&override_dir))
            .unwrap()
            .unwrap();
        assert_eq!(layout.data_dir, override_dir);
        assert_eq!(layout.webview2_dir, override_dir.join("webview2"));
    }

    #[test]
    fn relative_data_override_is_rejected_instead_of_being_resolved_against_cwd() {
        let error = layout_for(
            Path::new(r"C:\apps\byok"),
            true,
            false,
            Some(Path::new("data")),
        )
        .unwrap_err();
        assert!(error.contains(DATA_DIR_ENV_NAME), "{error}");
    }

    #[test]
    fn explicit_portable_launch_works_without_the_flag_for_automation() {
        let root = std::env::temp_dir().join("byok");
        let layout = layout_for(&root, false, true, None).unwrap().unwrap();
        assert_eq!(layout.data_dir, root.join("data"));
    }

    #[test]
    fn falsey_portable_env_does_not_enable_portable_mode() {
        use std::ffi::OsStr;
        for falsey in ["", "0", "false", "off"] {
            assert!(!flag_truthy(OsStr::new(falsey)), "{falsey:?}");
        }
        assert!(flag_truthy(OsStr::new("1")));
    }

    #[test]
    fn unwritable_data_directory_is_an_error_instead_of_a_silent_fallback() {
        // 父路径是文件时 `create_dir_all` 必定失败，等价于只读介质。
        let root = std::env::temp_dir().join(format!("byok-probe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let blocker = root.join("blocker");
        fs::write(&blocker, b"").unwrap();
        let error = create_dir(&blocker.join("data")).unwrap_err();
        assert!(error.contains("cannot create"), "{error}");
        let _ = fs::remove_dir_all(&root);
    }
}
