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
    env, fs,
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
) -> Option<PortableLayout> {
    if !flag_present && !explicit {
        return None;
    }
    let data_dir = match data_override {
        Some(directory) if directory.is_absolute() => directory.to_owned(),
        Some(_) => return None,
        None => executable_dir.join(DATA_DIRECTORY_NAME),
    };
    let webview2_dir = data_dir.join("webview2");
    Some(PortableLayout {
        data_dir,
        webview2_dir,
    })
}

/// 激活便携模式并返回布局；未带 `portable.flag`（也不是显式便携启动）时返回 None。
pub(crate) fn activate() -> Option<PortableLayout> {
    let executable = env::current_exe().ok()?;
    let executable_dir = executable.parent()?;
    let explicit = env::var_os(PORTABLE_ENV_NAME).is_some();
    let flag_present = executable_dir.join(FLAG_FILE_NAME).is_file();
    let data_override = env::var_os(DATA_DIR_ENV_NAME).map(PathBuf::from);
    let layout = layout_for(
        executable_dir,
        flag_present,
        explicit,
        data_override.as_deref(),
    )?;
    fs::create_dir_all(&layout.webview2_dir).ok()?;

    // 供服务端 `/app-info` 和前端能力判断读取；只在本次进程内生效。
    env::set_var(PORTABLE_ENV_NAME, "1");
    if env::var_os(DATA_DIR_ENV_NAME).is_none() {
        env::set_var(DATA_DIR_ENV_NAME, &layout.data_dir);
    }
    if env::var_os(WEBVIEW2_DATA_ENV_NAME).is_none() {
        env::set_var(WEBVIEW2_DATA_ENV_NAME, &layout.webview2_dir);
    }
    Some(layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_flag_and_no_explicit_mode_stays_installed() {
        assert_eq!(
            layout_for(Path::new(r"C:\apps\byok"), false, false, None),
            None
        );
    }

    #[test]
    fn flag_puts_data_next_to_the_executable() {
        let layout = layout_for(Path::new(r"C:\apps\byok"), true, false, None).unwrap();
        assert_eq!(layout.data_dir, PathBuf::from(r"C:\apps\byok\data"));
        assert_eq!(
            layout.webview2_dir,
            PathBuf::from(r"C:\apps\byok\data\webview2")
        );
    }

    #[test]
    fn explicit_data_override_wins_and_webview_cache_follows_it() {
        let layout = layout_for(
            Path::new(r"C:\apps\byok"),
            false,
            true,
            Some(Path::new(r"D:\byok-data")),
        )
        .unwrap();
        assert_eq!(layout.data_dir, PathBuf::from(r"D:\byok-data"));
        assert_eq!(layout.webview2_dir, PathBuf::from(r"D:\byok-data\webview2"));
    }

    #[test]
    fn relative_data_override_is_rejected_instead_of_being_resolved_against_cwd() {
        assert_eq!(
            layout_for(
                Path::new(r"C:\apps\byok"),
                true,
                false,
                Some(Path::new("data"))
            ),
            None
        );
    }

    #[test]
    fn explicit_portable_launch_works_without_the_flag_for_automation() {
        let layout = layout_for(Path::new(r"C:\apps\byok"), false, true, None).unwrap();
        assert_eq!(layout.data_dir, PathBuf::from(r"C:\apps\byok\data"));
    }
}
