//! Windows 绿色免安装（portable）包在应用内替换与启动期收尾参数处理。
//!
//! 流程：
//! 1. 主进程把签名校验通过的新版 zip 解压到 `%TEMP%\haxsd-byok-portable-update-*`，
//!    连同配套 `WebView2Loader.dll` 一起放进暂存目录；
//! 2. 主进程拉起暂存目录里的 `haxsd-byok-desktop.exe --apply-portable-update <pid> <target_exe>`
//!    并调用 `mark_graceful_exit()` 后退出；
//! 3. 暂存子进程等待旧进程 `<pid>` 彻底退出释放文件锁后，带备份回滚地原子替换目标 exe 与 dll，
//!    并按需更新说明/许可文档（绝不触碰 `data\` 与 `portable.flag`），再拉起新版 `<target_exe>`
//!    并带上 `--cleanup-staged-update <stage_dir>`；
//! 4. 新版主进程在后台线程清理暂存目录并继续正常启动。

use std::{
    env,
    ffi::OsString,
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use zip::ZipArchive;

pub(crate) const APPLY_ARG: &str = "--apply-portable-update";
pub(crate) const CLEANUP_ARG: &str = "--cleanup-staged-update";
const STAGE_PREFIX: &str = "haxsd-byok-portable-update-";
pub(crate) const PRIMARY_EXE_NAME: &str = "haxsd-byok-desktop.exe";
const WEBVIEW2_LOADER_NAME: &str = "WebView2Loader.dll";
const PORTABLE_FLAG_NAME: &str = "portable.flag";
const EXTRA_DOCS: &[&str] = &["README.txt", "LICENSE", "THIRD_PARTY_NOTICES.md"];
const MAX_ARCHIVE_ENTRIES: usize = 32;
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_EXTRACTED_BYTES: u64 = 384 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
struct ArchiveLimits {
    max_entries: usize,
    max_entry_bytes: u64,
    max_total_bytes: u64,
}

const DEFAULT_ARCHIVE_LIMITS: ArchiveLimits = ArchiveLimits {
    max_entries: MAX_ARCHIVE_ENTRIES,
    max_entry_bytes: MAX_ENTRY_BYTES,
    max_total_bytes: MAX_TOTAL_EXTRACTED_BYTES,
};

#[derive(Debug)]
pub(crate) struct StagedUpdate {
    pub stage_dir: PathBuf,
    pub executable: PathBuf,
}

/// 在 `desktop::run()` 最早阶段拦截便携自更新接管/清理参数。
///
/// 返回 `Some(code)` 表示当前进程作为更新替身已完成替换或失败，应直接以 `code` 退出；
/// 返回 `None` 表示走正常桌面启动流程。
pub(crate) fn handle_startup_args() -> Option<i32> {
    let args: Vec<OsString> = env::args_os().collect();
    if args.len() == 4 && args[1] == APPLY_ARG {
        let Ok(pid_str) = args[2].to_str().ok_or(()) else {
            return Some(1);
        };
        let Ok(parent_pid) = pid_str.parse::<u32>() else {
            return Some(1);
        };
        let target_exe = PathBuf::from(&args[3]);
        return Some(match apply_and_relaunch(parent_pid, &target_exe) {
            Ok(()) => 0,
            Err(error) => {
                report_apply_failure(&target_exe, &error);
                // 若回滚后旧程序仍在，尽量重新拉起原应用，避免在 windows_subsystem=windows 下无声消失。
                if is_safe_portable_target(&target_exe) {
                    let mut relaunch = Command::new(&target_exe);
                    if let Ok(current_exe) = env::current_exe() {
                        if let Some(stage_dir) = current_exe.parent() {
                            if is_safe_stage_dir(stage_dir, &env::temp_dir()) {
                                relaunch.arg(CLEANUP_ARG).arg(stage_dir);
                            }
                        }
                    }
                    let _ = relaunch.spawn();
                }
                1
            }
        });
    }

    if args.len() == 3 && args[1] == CLEANUP_ARG {
        let stage_dir = PathBuf::from(&args[2]);
        let temp_dir = env::temp_dir();
        if is_safe_stage_dir(&stage_dir, &temp_dir) {
            let current_exe = env::current_exe().ok();
            thread::spawn(move || {
                cleanup_stage_dir(&stage_dir);
                if let Some(exe) = current_exe {
                    if let Some(dir) = exe.parent() {
                        cleanup_stale_backups(dir);
                    }
                }
            });
        }
    }

    None
}

fn report_apply_failure(target_exe: &Path, error: &str) {
    eprintln!("portable update failed: {error}");
    let message = format!("portable update failed: {error}\n");
    let log_dir = target_exe
        .parent()
        .map(|dir| dir.join(crate::portable::DATA_DIRECTORY_NAME).join("logs"))
        .unwrap_or_else(env::temp_dir);
    let main_written = fs::create_dir_all(&log_dir).is_ok()
        && fs::write(log_dir.join("portable-update-error.log"), &message).is_ok();
    if !main_written {
        let fallback = env::temp_dir().join("haxsd-byok-portable-update-error.log");
        let _ = fs::write(fallback, message);
    }
}

fn cleanup_stage_dir(stage_dir: &Path) {
    for _ in 0..20 {
        match fs::remove_dir_all(stage_dir) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn cleanup_stale_backups(install_dir: &Path) {
    let exe_prefix = format!("{PRIMARY_EXE_NAME}.");
    let loader_prefix = format!("{WEBVIEW2_LOADER_NAME}.");
    for attempt in 0..15 {
        let Ok(entries) = fs::read_dir(install_dir) else {
            return;
        };
        let mut pending = false;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.ends_with(".bak")
                && (name.starts_with(&exe_prefix) || name.starts_with(&loader_prefix))
                && fs::remove_file(entry.path()).is_err()
            {
                pending = true;
            }
        }
        if !pending || attempt == 14 {
            return;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn is_safe_stage_dir(candidate: &Path, temp_root: &Path) -> bool {
    let Some(name) = candidate.file_name().and_then(|value| value.to_str()) else {
        return false;
    };
    if !name.starts_with(STAGE_PREFIX) {
        return false;
    }
    let Ok(canonical_candidate) = fs::canonicalize(candidate) else {
        return false;
    };
    let Ok(canonical_temp) = fs::canonicalize(temp_root) else {
        return false;
    };
    canonical_candidate.starts_with(&canonical_temp) && canonical_candidate != canonical_temp
}

fn is_safe_portable_target(target_exe: &Path) -> bool {
    if !target_exe.is_absolute() {
        return false;
    }
    let Some(name) = target_exe.file_name().and_then(|value| value.to_str()) else {
        return false;
    };
    if !name.eq_ignore_ascii_case(PRIMARY_EXE_NAME) {
        return false;
    }
    let Some(parent) = target_exe.parent() else {
        return false;
    };
    parent.join(PORTABLE_FLAG_NAME).is_file()
}

fn apply_and_relaunch(parent_pid: u32, target_exe: &Path) -> Result<(), String> {
    let current_exe = env::current_exe().map_err(|error| error.to_string())?;
    let stage_dir = current_exe
        .parent()
        .ok_or_else(|| "staged update executable has no parent directory".to_string())?;
    if !is_safe_stage_dir(stage_dir, &env::temp_dir()) {
        return Err(format!(
            "staged update directory is not allowed: {}",
            stage_dir.display()
        ));
    }
    if !is_safe_portable_target(target_exe) {
        return Err(format!(
            "portable update target is not allowed: {}",
            target_exe.display()
        ));
    }

    wait_for_parent_exit(
        parent_pid,
        cursor_server::app::SHUTDOWN_BUDGET + Duration::from_secs(10),
    )?;

    let backups = apply_from_stage(stage_dir, target_exe)?;

    if let Err(error) = Command::new(target_exe)
        .arg(CLEANUP_ARG)
        .arg(stage_dir)
        .spawn()
    {
        let target_loader = target_exe.with_file_name(WEBVIEW2_LOADER_NAME);
        rollback_backup(&target_loader, backups.loader_backup.as_deref());
        rollback_backup(target_exe, backups.exe_backup.as_deref());
        return Err(format!("relaunch updated executable: {error}"));
    }
    Ok(())
}

#[cfg(windows)]
fn wait_for_parent_exit(pid: u32, timeout: Duration) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, WaitForSingleObject},
    };

    const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
    let handle = unsafe { OpenProcess(SYNCHRONIZE_ACCESS, 0, pid) };
    if handle.is_null() {
        return Ok(());
    }
    let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
    let wait_result = unsafe { WaitForSingleObject(handle, millis) };
    unsafe { CloseHandle(handle) };
    if wait_result == WAIT_OBJECT_0 {
        // 给文件系统一个极短喘息窗释放可执行文件映射句柄。
        thread::sleep(Duration::from_millis(120));
        Ok(())
    } else {
        Err(format!(
            "timed out waiting for parent process {pid} to exit"
        ))
    }
}

#[cfg(not(windows))]
fn wait_for_parent_exit(_pid: u32, _timeout: Duration) -> Result<(), String> {
    Ok(())
}

pub(crate) fn stage_archive(
    archive_bytes: &[u8],
    current_exe: &Path,
) -> Result<StagedUpdate, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stage_dir = env::temp_dir().join(format!("{STAGE_PREFIX}{}-{stamp}", std::process::id()));
    fs::create_dir_all(&stage_dir).map_err(|error| {
        format!(
            "create portable update stage {}: {error}",
            stage_dir.display()
        )
    })?;

    let result = stage_archive_into(archive_bytes, current_exe, &stage_dir);
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    result
}

fn stage_archive_into(
    archive_bytes: &[u8],
    current_exe: &Path,
    stage_dir: &Path,
) -> Result<StagedUpdate, String> {
    stage_archive_into_with_limits(
        archive_bytes,
        current_exe,
        stage_dir,
        DEFAULT_ARCHIVE_LIMITS,
    )
}

fn stage_archive_into_with_limits(
    archive_bytes: &[u8],
    current_exe: &Path,
    stage_dir: &Path,
    limits: ArchiveLimits,
) -> Result<StagedUpdate, String> {
    let mut archive = ZipArchive::new(Cursor::new(archive_bytes))
        .map_err(|error| format!("open portable update archive: {error}"))?;
    if archive.len() > limits.max_entries {
        return Err(format!(
            "portable archive contains too many entries ({} > {})",
            archive.len(),
            limits.max_entries
        ));
    }

    let mut found_exe = false;
    let mut found_loader = false;
    let mut total_extracted: u64 = 0;

    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("read archive entry #{index}: {error}"))?;
        let raw_name = entry.name().to_owned();
        if entry.is_dir() {
            let trimmed = raw_name.trim_end_matches('/').to_ascii_lowercase();
            let data_dir = crate::portable::DATA_DIRECTORY_NAME.to_ascii_lowercase();
            if trimmed == data_dir || trimmed.starts_with(&format!("{data_dir}/")) {
                return Err(format!(
                    "portable archive contains forbidden directory: {raw_name}"
                ));
            }
            continue;
        }
        let file_name = validate_archive_entry_name(&raw_name)?;
        if file_name.eq_ignore_ascii_case(PORTABLE_FLAG_NAME) {
            // 保留用户现场已有 portable.flag，避免改动状态或权限。
            continue;
        }
        let mut contents = Vec::new();
        (&mut entry)
            .take(limits.max_entry_bytes.saturating_add(1))
            .read_to_end(&mut contents)
            .map_err(|error| format!("extract {file_name}: {error}"))?;
        if contents.len() as u64 > limits.max_entry_bytes {
            return Err(format!(
                "portable archive entry {file_name} exceeds {} bytes",
                limits.max_entry_bytes
            ));
        }
        total_extracted = total_extracted.saturating_add(contents.len() as u64);
        if total_extracted > limits.max_total_bytes {
            return Err(format!(
                "portable archive extracted size exceeds {} bytes",
                limits.max_total_bytes
            ));
        }

        if file_name == PRIMARY_EXE_NAME {
            if found_exe {
                return Err(format!(
                    "duplicate {PRIMARY_EXE_NAME} entry in portable archive"
                ));
            }
            if contents.len() < 2 || &contents[..2] != b"MZ" {
                return Err(format!(
                    "{PRIMARY_EXE_NAME} is not a valid Windows executable"
                ));
            }
            found_exe = true;
        } else if file_name == WEBVIEW2_LOADER_NAME {
            if found_loader {
                return Err(format!(
                    "duplicate {WEBVIEW2_LOADER_NAME} entry in portable archive"
                ));
            }
            found_loader = true;
        }

        if file_name == PRIMARY_EXE_NAME
            || file_name == WEBVIEW2_LOADER_NAME
            || EXTRA_DOCS.contains(&file_name)
        {
            fs::write(stage_dir.join(file_name), &contents)
                .map_err(|error| format!("write staged {file_name}: {error}"))?;
        }
    }

    if !found_exe {
        return Err(format!("portable archive is missing {PRIMARY_EXE_NAME}"));
    }

    // 暂存目录需要能够独立运行替换逻辑；若最小测试归档未附带 WebView2Loader.dll，则从当前目录补充。
    let staged_loader = stage_dir.join(WEBVIEW2_LOADER_NAME);
    if !staged_loader.exists() {
        let sibling_loader = current_exe.with_file_name(WEBVIEW2_LOADER_NAME);
        if sibling_loader.is_file() {
            fs::copy(&sibling_loader, &staged_loader)
                .map_err(|error| format!("copy {WEBVIEW2_LOADER_NAME} to stage: {error}"))?;
        }
    }

    Ok(StagedUpdate {
        stage_dir: stage_dir.to_path_buf(),
        executable: stage_dir.join(PRIMARY_EXE_NAME),
    })
}

fn validate_archive_entry_name(raw_name: &str) -> Result<&str, String> {
    if raw_name.is_empty()
        || raw_name.contains('\\')
        || raw_name.contains('/')
        || raw_name.starts_with('.')
        || raw_name.contains("..")
    {
        return Err(format!("unsafe archive entry path: {raw_name}"));
    }
    if raw_name.eq_ignore_ascii_case(crate::portable::DATA_DIRECTORY_NAME) {
        return Err(format!(
            "portable archive contains forbidden entry: {raw_name}"
        ));
    }
    Ok(raw_name)
}

#[derive(Debug)]
pub(crate) struct AppliedBackups {
    pub exe_backup: Option<PathBuf>,
    pub loader_backup: Option<PathBuf>,
}

pub(crate) fn apply_from_stage(
    stage_dir: &Path,
    target_exe: &Path,
) -> Result<AppliedBackups, String> {
    let target_dir = target_exe
        .parent()
        .ok_or_else(|| format!("target executable has no parent: {}", target_exe.display()))?;
    let staged_exe = stage_dir.join(PRIMARY_EXE_NAME);
    if !staged_exe.is_file() {
        return Err(format!(
            "staged executable missing: {}",
            staged_exe.display()
        ));
    }

    let exe_backup = replace_file_with_backup(&staged_exe, target_exe)?;

    let staged_loader = stage_dir.join(WEBVIEW2_LOADER_NAME);
    let target_loader = target_dir.join(WEBVIEW2_LOADER_NAME);
    let mut loader_backup = None;
    if staged_loader.is_file() {
        match replace_file_with_backup(&staged_loader, &target_loader) {
            Ok(backup) => loader_backup = backup,
            Err(error) => {
                rollback_backup(target_exe, exe_backup.as_deref());
                return Err(error);
            }
        }
    }

    for doc in EXTRA_DOCS {
        let staged_doc = stage_dir.join(doc);
        if staged_doc.is_file() {
            let _ = fs::copy(&staged_doc, target_dir.join(doc));
        }
    }

    Ok(AppliedBackups {
        exe_backup,
        loader_backup,
    })
}

fn replace_file_with_backup(source: &Path, target: &Path) -> Result<Option<PathBuf>, String> {
    let file_name = target
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| format!("invalid target path: {}", target.display()))?;
    let backup = target.with_file_name(format!("{file_name}.{}.bak", std::process::id()));
    let _ = fs::remove_file(&backup);

    let had_existing = target.exists();
    if had_existing {
        rename_with_retry(target, &backup)
            .map_err(|error| format!("backup {}: {error}", target.display()))?;
    }

    if let Err(error) = copy_with_retry(source, target) {
        if had_existing {
            rollback_backup(target, Some(&backup));
        }
        return Err(format!("replace {}: {error}", target.display()));
    }

    Ok(had_existing.then_some(backup))
}

fn rollback_backup(target: &Path, backup: Option<&Path>) {
    let Some(backup) = backup else {
        return;
    };
    if !backup.exists() {
        return;
    }
    let Some(file_name) = target.file_name().and_then(|value| value.to_str()) else {
        eprintln!(
            "portable update rollback failed: invalid target {}",
            target.display()
        );
        return;
    };
    let failed = target.with_file_name(format!("{file_name}.{}.failed", std::process::id()));
    let _ = fs::remove_file(&failed);
    let moved_failed = if target.exists() {
        match rename_with_retry(target, &failed) {
            Ok(()) => true,
            Err(error) => {
                eprintln!(
                    "portable update rollback failed to move aside {}: {error}",
                    target.display()
                );
                false
            }
        }
    } else {
        false
    };
    match rename_with_retry(backup, target) {
        Ok(()) => {
            if moved_failed {
                let _ = fs::remove_file(&failed);
            }
        }
        Err(error) => {
            eprintln!(
                "portable update rollback failed to restore {}: {error}",
                target.display()
            );
            if moved_failed {
                if let Err(restore_error) = rename_with_retry(&failed, target) {
                    eprintln!(
                        "portable update rollback failed to restore prior file {}: {restore_error}",
                        failed.display()
                    );
                }
            }
        }
    }
}

fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    for attempt in 0..20 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) if attempt < 19 && retryable_windows_lock(&error) => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

fn copy_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    for attempt in 0..20 {
        match fs::copy(from, to) {
            Ok(_) => return Ok(()),
            Err(error) if attempt < 19 && retryable_windows_lock(&error) => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

fn retryable_windows_lock(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
        || error.kind() == std::io::ErrorKind::PermissionDenied
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zip::{write::SimpleFileOptions, ZipWriter};

    use super::*;

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            for (name, bytes) in entries {
                writer
                    .start_file(*name, SimpleFileOptions::default())
                    .expect("start zip entry");
                writer.write_all(bytes).expect("write zip entry");
            }
            writer.finish().expect("finish zip");
        }
        cursor.into_inner()
    }

    #[test]
    fn stages_valid_portable_archive_and_preserves_user_flag() {
        let temp = tempfile::tempdir().unwrap();
        let current_exe = temp.path().join(PRIMARY_EXE_NAME);
        fs::write(&current_exe, b"MZold").unwrap();

        let archive = build_zip(&[
            (PRIMARY_EXE_NAME, b"MZnew-binary"),
            (WEBVIEW2_LOADER_NAME, b"MZdll"),
            ("README.txt", b"new readme"),
            (PORTABLE_FLAG_NAME, b""),
        ]);

        let staged = stage_archive(&archive, &current_exe).unwrap();
        assert!(staged.executable.is_file());
        assert_eq!(fs::read(&staged.executable).unwrap(), b"MZnew-binary");
        assert_eq!(
            fs::read(staged.stage_dir.join(WEBVIEW2_LOADER_NAME)).unwrap(),
            b"MZdll"
        );
        assert_eq!(
            fs::read(staged.stage_dir.join("README.txt")).unwrap(),
            b"new readme"
        );
        assert!(!staged.stage_dir.join(PORTABLE_FLAG_NAME).exists());

        let _ = fs::remove_dir_all(&staged.stage_dir);
    }

    #[test]
    fn rejects_invalid_or_unsafe_portable_archives() {
        let temp = tempfile::tempdir().unwrap();
        let current_exe = temp.path().join(PRIMARY_EXE_NAME);

        let missing_exe = build_zip(&[("README.txt", b"hello")]);
        assert!(stage_archive(&missing_exe, &current_exe)
            .unwrap_err()
            .contains("missing"));

        let bad_magic = build_zip(&[(PRIMARY_EXE_NAME, b"ELF-not-mz")]);
        assert!(stage_archive(&bad_magic, &current_exe)
            .unwrap_err()
            .contains("not a valid Windows executable"));

        let traversal = build_zip(&[("../evil.exe", b"MZ"), (PRIMARY_EXE_NAME, b"MZok")]);
        assert!(stage_archive(&traversal, &current_exe)
            .unwrap_err()
            .contains("unsafe archive entry"));

        let data_dir = build_zip(&[(PRIMARY_EXE_NAME, b"MZok"), ("data", b"x")]);
        assert!(stage_archive(&data_dir, &current_exe)
            .unwrap_err()
            .contains("forbidden"));

        let nested = build_zip(&[
            ("nested/haxsd-byok-desktop.exe", b"MZ1"),
            (PRIMARY_EXE_NAME, b"MZ2"),
        ]);
        assert!(stage_archive(&nested, &current_exe)
            .unwrap_err()
            .contains("unsafe archive entry"));
    }

    #[test]
    fn apply_from_stage_replaces_binary_and_preserves_data_dir() {
        let install_dir = tempfile::tempdir().unwrap();
        let stage_dir = tempfile::tempdir().unwrap();

        let target_exe = install_dir.path().join(PRIMARY_EXE_NAME);
        let target_loader = install_dir.path().join(WEBVIEW2_LOADER_NAME);
        let flag = install_dir.path().join(PORTABLE_FLAG_NAME);
        let user_db = install_dir.path().join("data/server.db");
        fs::create_dir_all(user_db.parent().unwrap()).unwrap();
        fs::write(&target_exe, b"MZold").unwrap();
        fs::write(&target_loader, b"old-dll").unwrap();
        fs::write(&flag, b"keep-me").unwrap();
        fs::write(&user_db, b"user-data").unwrap();

        fs::write(stage_dir.path().join(PRIMARY_EXE_NAME), b"MZnew").unwrap();
        fs::write(stage_dir.path().join(WEBVIEW2_LOADER_NAME), b"new-dll").unwrap();
        fs::write(stage_dir.path().join("README.txt"), b"updated-doc").unwrap();

        let backups = apply_from_stage(stage_dir.path(), &target_exe).unwrap();
        let exe_backup = backups
            .exe_backup
            .expect("exe backup must be kept until cleanup");
        let loader_backup = backups
            .loader_backup
            .expect("loader backup must be kept until cleanup");
        assert!(exe_backup.is_file());
        assert!(loader_backup.is_file());
        assert_eq!(fs::read(&exe_backup).unwrap(), b"MZold");
        assert_eq!(fs::read(&loader_backup).unwrap(), b"old-dll");

        assert_eq!(fs::read(&target_exe).unwrap(), b"MZnew");
        assert_eq!(fs::read(&target_loader).unwrap(), b"new-dll");
        assert_eq!(
            fs::read(install_dir.path().join("README.txt")).unwrap(),
            b"updated-doc"
        );
        assert_eq!(fs::read(&flag).unwrap(), b"keep-me");
        assert_eq!(fs::read(&user_db).unwrap(), b"user-data");

        cleanup_stale_backups(install_dir.path());
        assert!(!exe_backup.exists());
        assert!(!loader_backup.exists());
    }

    #[test]
    fn apply_from_stage_rolls_back_executable_if_loader_replacement_fails() {
        let install_dir = tempfile::tempdir().unwrap();
        let stage_dir = tempfile::tempdir().unwrap();

        let target_exe = install_dir.path().join(PRIMARY_EXE_NAME);
        let target_loader = install_dir.path().join(WEBVIEW2_LOADER_NAME);
        fs::write(&target_exe, b"MZoriginal").unwrap();
        fs::write(&target_loader, b"dll-original").unwrap();
        // 预先在备份路径放一个非空目录，强制后续 `target_loader -> backup` 改名失败并触发 exe 回滚。
        let blocker_backup = install_dir
            .path()
            .join(format!("{WEBVIEW2_LOADER_NAME}.{}.bak", std::process::id()));
        fs::create_dir_all(blocker_backup.join("nested")).unwrap();
        fs::write(blocker_backup.join("nested/keep"), b"1").unwrap();

        fs::write(stage_dir.path().join(PRIMARY_EXE_NAME), b"MZnew").unwrap();
        fs::write(stage_dir.path().join(WEBVIEW2_LOADER_NAME), b"new-dll").unwrap();

        let error = apply_from_stage(stage_dir.path(), &target_exe).unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(fs::read(&target_exe).unwrap(), b"MZoriginal");
        assert_eq!(fs::read(&target_loader).unwrap(), b"dll-original");
    }

    #[test]
    fn safe_stage_dir_rejects_paths_outside_temp_or_without_prefix() {
        let temp_root = tempfile::tempdir().unwrap();
        let valid = temp_root.path().join(format!("{STAGE_PREFIX}123"));
        let wrong_prefix = temp_root.path().join("other-dir");
        let outside = tempfile::tempdir().unwrap();
        let outside_prefixed = outside.path().join(format!("{STAGE_PREFIX}123"));
        fs::create_dir_all(&valid).unwrap();
        fs::create_dir_all(&wrong_prefix).unwrap();
        fs::create_dir_all(&outside_prefixed).unwrap();

        assert!(is_safe_stage_dir(&valid, temp_root.path()));
        assert!(!is_safe_stage_dir(&wrong_prefix, temp_root.path()));
        assert!(!is_safe_stage_dir(&outside_prefixed, temp_root.path()));
        assert!(!is_safe_stage_dir(temp_root.path(), temp_root.path()));
    }

    #[test]
    fn safe_portable_target_requires_flag_and_expected_exe_name() {
        let install_dir = tempfile::tempdir().unwrap();
        let target_exe = install_dir.path().join(PRIMARY_EXE_NAME);
        fs::write(&target_exe, b"MZold").unwrap();
        assert!(
            !is_safe_portable_target(&target_exe),
            "missing portable.flag must be rejected"
        );

        fs::write(install_dir.path().join(PORTABLE_FLAG_NAME), b"").unwrap();
        assert!(is_safe_portable_target(&target_exe));

        let other_name = install_dir.path().join("other.exe");
        fs::write(&other_name, b"MZold").unwrap();
        assert!(!is_safe_portable_target(&other_name));

        assert!(!is_safe_portable_target(Path::new(PRIMARY_EXE_NAME)));
    }

    #[test]
    fn rollback_backup_restores_old_content_without_failed_residue() {
        let install_dir = tempfile::tempdir().unwrap();
        let target = install_dir.path().join(PRIMARY_EXE_NAME);
        let backup = install_dir
            .path()
            .join(format!("{PRIMARY_EXE_NAME}.{}.bak", std::process::id()));
        fs::write(&target, b"MZnew").unwrap();
        fs::write(&backup, b"MZold").unwrap();

        rollback_backup(&target, Some(&backup));

        assert_eq!(fs::read(&target).unwrap(), b"MZold");
        assert!(!backup.exists(), "backup should be consumed by rollback");
        let failed = install_dir
            .path()
            .join(format!("{PRIMARY_EXE_NAME}.{}.failed", std::process::id()));
        assert!(
            !failed.exists(),
            "intermediate .failed file must be removed"
        );
    }

    #[test]
    fn report_apply_failure_falls_back_to_temp_log_when_main_path_blocked() {
        let install_dir = tempfile::tempdir().unwrap();
        fs::write(
            install_dir
                .path()
                .join(crate::portable::DATA_DIRECTORY_NAME),
            b"block",
        )
        .unwrap();
        let target_exe = install_dir.path().join(PRIMARY_EXE_NAME);
        let fallback = env::temp_dir().join("haxsd-byok-portable-update-error.log");
        let _ = fs::remove_file(&fallback);

        report_apply_failure(&target_exe, "fallback-marker");

        let written = fs::read_to_string(&fallback).unwrap_or_default();
        assert!(
            written.contains("fallback-marker"),
            "fallback log should capture failure: {written}"
        );
        let _ = fs::remove_file(&fallback);
    }

    #[test]
    fn rejects_case_insensitive_data_entries_and_preserves_flag_variants() {
        let temp = tempfile::tempdir().unwrap();
        let current_exe = temp.path().join(PRIMARY_EXE_NAME);

        let mixed_case_data = build_zip(&[(PRIMARY_EXE_NAME, b"MZok"), ("Data", b"x")]);
        assert!(stage_archive(&mixed_case_data, &current_exe)
            .unwrap_err()
            .contains("forbidden"));

        let flag_variant = build_zip(&[(PRIMARY_EXE_NAME, b"MZok"), ("PORTABLE.FLAG", b"x")]);
        let staged = stage_archive(&flag_variant, &current_exe).unwrap();
        assert!(!staged.stage_dir.join("PORTABLE.FLAG").exists());
        assert!(!staged.stage_dir.join(PORTABLE_FLAG_NAME).exists());
        let _ = fs::remove_dir_all(&staged.stage_dir);
    }

    #[test]
    fn rejects_archives_exceeding_entry_or_size_limits() {
        let temp = tempfile::tempdir().unwrap();
        let current_exe = temp.path().join(PRIMARY_EXE_NAME);
        let stage_dir = temp.path().join("stage");
        fs::create_dir_all(&stage_dir).unwrap();

        let too_many_entries = build_zip(&[
            (PRIMARY_EXE_NAME, b"MZok"),
            ("a.txt", b"1"),
            ("b.txt", b"2"),
        ]);
        let error = stage_archive_into_with_limits(
            &too_many_entries,
            &current_exe,
            &stage_dir,
            ArchiveLimits {
                max_entries: 2,
                max_entry_bytes: 64,
                max_total_bytes: 64,
            },
        )
        .unwrap_err();
        assert!(error.contains("too many entries"), "{error}");

        let oversized_entry =
            build_zip(&[(PRIMARY_EXE_NAME, b"MZok"), ("README.txt", b"1234567890")]);
        let error = stage_archive_into_with_limits(
            &oversized_entry,
            &current_exe,
            &stage_dir,
            ArchiveLimits {
                max_entries: 4,
                max_entry_bytes: 5,
                max_total_bytes: 64,
            },
        )
        .unwrap_err();
        assert!(error.contains("exceeds 5 bytes"), "{error}");

        let oversized_total = build_zip(&[
            (PRIMARY_EXE_NAME, b"MZok"),
            ("README.txt", b"12345"),
            ("LICENSE", b"67890"),
        ]);
        let error = stage_archive_into_with_limits(
            &oversized_total,
            &current_exe,
            &stage_dir,
            ArchiveLimits {
                max_entries: 4,
                max_entry_bytes: 5,
                max_total_bytes: 6,
            },
        )
        .unwrap_err();
        assert!(error.contains("extracted size exceeds 6 bytes"), "{error}");
    }
}
