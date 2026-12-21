//! Claude Desktop 的 3P profile 接管。
//!
//! Claude Desktop 在 `%LOCALAPPDATA%\Claude-3p\configLibrary` 里保存第三方推理配置：
//! `_meta.json` 是条目表与当前 `appliedId`，每个条目对应一个 `<uuid>.json` profile。
//! 本模块只追加/更新自己的条目与 profile，其它条目、profile 与未知字段原样保留。
use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{Error, Result};

use super::recovery::{self, PendingUpdate};
use super::GatewayValues;
use super::{
    atomic_write, backup_once, content_hash, parse_json, read_optional, remove_file_if_exists,
    same_path, ConfigSource, DesktopTakeoverStatus, Family, TakeoverConflict, TakeoverState,
    DESKTOP_ENTRY_NAME, RECEIPT_VERSION,
};
use crate::anthropic::models::{discovery_hash, discovery_id};

const RECEIPT_FILE: &str = "desktop.json";
const ENTRIES_KEY: &str = "entries";
const APPLIED_ID_KEY: &str = "appliedId";
/// Claude Desktop 3P Gateway 会把该字段转成 Claude Code 的
/// `CLAUDE_STREAM_IDLE_TIMEOUT_MS`（上限 1800s），否则 Bun `fetch` 在 300s 断开。
pub const STREAM_IDLE_TIMEOUT_SEC: u64 = 1800;

/// 测试专用的确定性阻塞点：在写前日志落盘后、profile 替换前触发。
///
/// 只按 `state_dir` 匹配，允许并发测试各自注册自己的 hook，不共享全局单槽。
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        sync::{Arc, Mutex, OnceLock},
    };

    pub(crate) type AfterJournal = Arc<dyn Fn(&Path) + Send + Sync>;

    static HOOKS: OnceLock<Mutex<HashMap<PathBuf, AfterJournal>>> = OnceLock::new();

    fn hooks() -> &'static Mutex<HashMap<PathBuf, AfterJournal>> {
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(crate) fn set_after_journal(state_dir: &Path, hook: AfterJournal) {
        hooks()
            .lock()
            .unwrap()
            .insert(state_dir.to_path_buf(), hook);
    }

    pub(crate) fn clear_after_journal(state_dir: &Path) {
        hooks().lock().unwrap().remove(state_dir);
    }

    pub(crate) fn after_journal(state_dir: &Path) {
        let hook = hooks().lock().unwrap().get(state_dir).cloned();
        if let Some(hook) = hook {
            // 不持锁调用，避免 hook 内注册/清理时死锁。
            hook(state_dir);
        }
    }
}

#[derive(Clone, Debug)]
pub struct DesktopPaths {
    pub local_app_data: PathBuf,
    /// `%LOCALAPPDATA%\Claude`：官方 1P 数据目录。
    pub data_dir: PathBuf,
    /// `%LOCALAPPDATA%\Claude-3p`：第三方推理数据目录。
    pub three_p_dir: PathBuf,
    /// `Claude-3p\configLibrary`。
    pub library: PathBuf,
    pub meta: PathBuf,
    /// `Claude\claude_desktop_config.json`：旧版入口配置，写前备份。
    pub legacy_config: PathBuf,
    pub installed: bool,
}

impl DesktopPaths {
    pub fn discover() -> Result<Self> {
        Ok(Self::at_local_app_data(local_app_data_root()?))
    }

    /// 注入用的构造：调用方给出 `%LOCALAPPDATA%` 根目录。
    pub fn at_local_app_data(root: PathBuf) -> Self {
        let data_dir = root.join("Claude");
        let three_p_dir = root.join("Claude-3p");
        let library = three_p_dir.join("configLibrary");
        let meta = library.join("_meta.json");
        let legacy_config = data_dir.join("claude_desktop_config.json");
        let installed = data_dir.is_dir() || three_p_dir.is_dir();
        Self {
            local_app_data: root,
            data_dir,
            three_p_dir,
            library,
            meta,
            legacy_config,
            installed,
        }
    }

    pub fn profile(&self, uuid: &str) -> PathBuf {
        self.library.join(uuid.to_owned() + ".json")
    }
}

#[derive(Clone, Debug)]
pub struct DesktopModel {
    pub model_hash: String,
    pub label: Option<String>,
    pub tier: Option<Family>,
    /// 模型真实输入窗口。大于 200K 时 profile 声明 1M 变体，Claude Code
    /// 再按这个值设置自动压缩窗口，避免把 1M 当成真实窗口。
    pub context_window_tokens: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct DesktopRoute {
    pub base_url: String,
    pub token: String,
    pub models: Vec<DesktopModel>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Receipt {
    version: u32,
    uuid: String,
    meta_path: String,
    profile_path: String,
    /// `_meta.json` 原本有没有 `appliedId`；没有时撤销要删掉这个键。
    applied_id_present: bool,
    /// 原本的 `appliedId`（可能是 null）。
    #[serde(default)]
    original_applied_id: Option<Value>,
    applied_profile_hash: String,
    /// 只把网关令牌替换成占位符后的 profile 哈希。Claude Desktop 启动后会把令牌
    /// 密封成 `__sealed__:`，这个指纹允许在没有当前令牌的强杀清理路径里仍认出
    /// 这份 profile；旧收据没有该字段时回退到令牌重建。
    #[serde(default)]
    applied_profile_keyless_hash: String,
    applied_meta_hash: String,
}

pub fn inspect(
    paths: &DesktopPaths,
    state_dir: &Path,
    policy: &super::ownership::DesktopPolicy,
    running: bool,
    gateway: Option<&GatewayValues>,
) -> Result<DesktopTakeoverStatus> {
    let config_source = if policy.machine() {
        ConfigSource::MachinePolicy
    } else if policy.user() {
        ConfigSource::UserPolicy
    } else if paths.installed {
        ConfigSource::Local
    } else {
        ConfigSource::None
    };
    let guided = policy.machine() || policy.user();
    let mut conflicts = Vec::new();
    // 上一次 apply 可能停在 profile/meta/收据之间。先按写前日志收敛；运行中不写
    // 客户端文件，只做只读判断并如实报告状态。
    let receipt_path = state_dir.join(RECEIPT_FILE);
    let pending = recovery::pending(state_dir, &paths.meta, &paths.library)?;
    let committed = pending
        .as_ref()
        .map(|pending| pending.is_committed(&receipt_path))
        .transpose()?
        .unwrap_or(false);
    let interrupted = pending.is_some() && running && !committed;
    // 受管策略下可以收回自己的半写，但不能替用户完成一次新的 apply。
    let allow_commit = !policy.machine() && !policy.user();
    if let Some(outcome) = if pending.is_some() && !running {
        recovery::recover(
            state_dir,
            &receipt_path,
            &paths.meta,
            &paths.library,
            allow_commit,
        )?
    } else {
        None
    } {
        let (code, message) = match outcome {
            recovery::Recovery::Committed => (
                "apply_committed",
                "a completed Claude Desktop update left a pending log; it will be cleaned up",
            ),
            recovery::Recovery::Completed => (
                "apply_completed",
                "an interrupted Claude Desktop update finished committing",
            ),
            recovery::Recovery::RolledBack => (
                "apply_rolled_back",
                "an interrupted Claude Desktop update was reverted",
            ),
            recovery::Recovery::Preserved => (
                "apply_preserved",
                "an interrupted Claude Desktop update was discarded; recovery did not change client files",
            ),
        };
        conflicts.push(TakeoverConflict::new(code, message, false));
    }
    if committed && running {
        // 运行中只读：已提交的事务保持 applied/stale，日志等退出后再清理。
        conflicts.push(TakeoverConflict::new(
            "apply_committed",
            "a completed Claude Desktop update left a pending log; it will be cleaned up",
            false,
        ));
    }
    if interrupted {
        conflicts.push(TakeoverConflict::new(
            "apply_interrupted",
            "an interrupted Claude Desktop update is waiting to be recovered; quit Claude Desktop completely to finish it",
            true,
        ));
    }
    if policy.machine() {
        conflicts.push(TakeoverConflict::new(
            "machine_policy",
            "Claude Desktop is managed by HKLM\\SOFTWARE\\Policies\\Claude; profile settings are ignored",
            true,
        ));
        if policy.user() {
            conflicts.push(TakeoverConflict::new(
                "user_policy_overridden",
                "HKCU\\SOFTWARE\\Policies\\Claude is also set, but the machine policy takes precedence",
                false,
            ));
        }
    } else if policy.user() {
        conflicts.push(TakeoverConflict::new(
            "user_policy",
            "Claude Desktop has HKCU\\SOFTWARE\\Policies\\Claude settings; remove them before applying a profile",
            true,
        ));
    }

    let receipt = match read_receipt(state_dir) {
        Ok(receipt) => receipt,
        Err(error) => {
            conflicts.push(TakeoverConflict::new(
                "receipt_unreadable",
                format!("cannot read the Claude Desktop takeover receipt: {error}"),
                true,
            ));
            None
        }
    };
    let profile_path = receipt
        .as_ref()
        .map(|receipt| receipt.profile_path.clone())
        .unwrap_or_default();
    let meta_backup = super::backup_path(&paths.meta);
    let backup_path = if meta_backup.is_file() {
        meta_backup.display().to_string()
    } else {
        String::new()
    };
    let mut profile_present = false;
    let mut profile_matches = false;
    let mut profile_gateway_matches = true;
    let mut receipt_mismatch = false;
    if let Some(receipt) = &receipt {
        if !same_path(Path::new(&receipt.meta_path), &paths.meta) {
            receipt_mismatch = true;
        }
        let profile = Path::new(&receipt.profile_path);
        if profile
            .parent()
            .is_some_and(|parent| same_path(parent, &paths.library))
        {
            if let Some(text) = read_optional(profile)? {
                profile_present = true;
                let exact_match = content_hash(&text) == receipt.applied_profile_hash;
                let sealed_match = !exact_match
                    && profile_matches_sealed(
                        &text,
                        &receipt.applied_profile_hash,
                        &receipt.applied_profile_keyless_hash,
                        gateway.map(|gateway| gateway.token),
                    );
                profile_matches = exact_match || sealed_match;
                if profile_matches {
                    if let Some(gateway) = gateway {
                        if exact_match {
                            profile_gateway_matches = profile_points_at(&text, gateway);
                        } else if let Some(normalized) = sealed_profile_text(&text, gateway.token) {
                            profile_gateway_matches = profile_points_at(&normalized, gateway);
                        }
                    }
                }
            }
        } else {
            receipt_mismatch = true;
        }
    }
    if receipt_mismatch {
        conflicts.push(TakeoverConflict::new(
            "receipt_mismatch",
            "the Claude Desktop takeover receipt belongs to another installation; undo will not touch this one",
            true,
        ));
    }

    let meta_raw = read_optional(&paths.meta)?;
    let mut meta_broken = false;
    let meta = match meta_raw.as_deref() {
        Some(text) => match parse_json(text) {
            Ok(meta) => Some(meta),
            Err(error) => {
                meta_broken = true;
                conflicts.push(TakeoverConflict::new(
                    "meta_invalid",
                    format!("cannot parse {}: {error}", paths.meta.display()),
                    true,
                ));
                None
            }
        },
        None => None,
    };
    let (entry_present, applied_id_matches) = match (&receipt, &meta) {
        (Some(receipt), Some(meta)) => (
            meta_has_entry(meta, &receipt.uuid),
            meta.get(APPLIED_ID_KEY).and_then(Value::as_str) == Some(receipt.uuid.as_str()),
        ),
        _ => (false, false),
    };
    if receipt.is_some() && !receipt_mismatch && !meta_broken {
        match &meta {
            Some(_) => {
                if !applied_id_matches {
                    conflicts.push(TakeoverConflict::new(
                        "applied_id_changed",
                        "appliedId in _meta.json no longer points at this takeover",
                        false,
                    ));
                }
                if !entry_present {
                    conflicts.push(TakeoverConflict::new(
                        "entry_missing",
                        "the configLibrary entry for this takeover is missing; apply again",
                        false,
                    ));
                }
            }
            None => conflicts.push(TakeoverConflict::new(
                "meta_missing",
                "_meta.json is missing; apply again to recreate the entry",
                false,
            )),
        }
        if !profile_present {
            conflicts.push(TakeoverConflict::new(
                "profile_missing",
                "the gateway profile is missing; apply again",
                false,
            ));
        } else if !profile_matches && !interrupted {
            conflicts.push(TakeoverConflict::new(
                "profile_modified",
                "the gateway profile was modified after the takeover; applying would overwrite it",
                true,
            ));
        }
    }
    if running {
        conflicts.push(TakeoverConflict::new(
            "desktop_running",
            "quit Claude Desktop before changing its configuration",
            true,
        ));
    }

    let applied = receipt.is_some()
        && !meta_broken
        && !receipt_mismatch
        && entry_present
        && applied_id_matches
        && profile_matches;
    // profile 仍是收据写下的那一份，但它指向的网关已经变了：令牌轮换、换端口、
    // 停用网关或删掉已接管的模型。撤销依据还在，所以仍算 restorable。
    let stale =
        applied && gateway.is_some_and(|gateway| !gateway.available || !profile_gateway_matches);
    if stale {
        conflicts.push(TakeoverConflict::new(
            "takeover_stale",
            "the gateway settings or model list changed after the takeover; apply again to update the client",
            false,
        ));
    }
    let state = if policy.machine() {
        TakeoverState::Managed
    } else if policy.user()
        || meta_broken
        || receipt_mismatch
        || interrupted
        || conflicts
            .iter()
            .any(|conflict| conflict.code == "profile_modified")
    {
        TakeoverState::Conflict
    } else if !paths.installed {
        TakeoverState::Missing
    } else if receipt.is_some() {
        if applied {
            if stale {
                TakeoverState::Stale
            } else {
                TakeoverState::Applied
            }
        } else {
            TakeoverState::Conflict
        }
    } else {
        TakeoverState::Ready
    };

    Ok(DesktopTakeoverStatus {
        state,
        config_source,
        profile_path,
        backup_path,
        restorable: receipt.is_some() && !receipt_mismatch && !meta_broken,
        running,
        conflicts,
        guided,
    })
}

pub fn apply(
    paths: &DesktopPaths,
    state_dir: &Path,
    policy: &super::ownership::DesktopPolicy,
    running: bool,
    route: &DesktopRoute,
) -> Result<DesktopTakeoverStatus> {
    apply_with_force(paths, state_dir, policy, running, route, false)
}

pub fn apply_with_force(
    paths: &DesktopPaths,
    state_dir: &Path,
    policy: &super::ownership::DesktopPolicy,
    running: bool,
    route: &DesktopRoute,
    force: bool,
) -> Result<DesktopTakeoverStatus> {
    if !paths.installed {
        return Err(Error::Config(
            "Claude Desktop is not installed; install it and sign in once before applying".into(),
        ));
    }
    if policy.machine() {
        return Err(Error::Config(
            "Claude Desktop is managed by HKLM\\SOFTWARE\\Policies\\Claude; remove the policy before applying"
                .into(),
        ));
    }
    if policy.user() {
        return Err(Error::Config(
            "Claude Desktop has HKCU\\SOFTWARE\\Policies\\Claude settings; remove them before applying"
                .into(),
        ));
    }
    if running {
        return Err(Error::Config(
            "quit Claude Desktop before applying the gateway profile".into(),
        ));
    }
    if route.models.is_empty() {
        return Err(Error::Config(
            "select at least one model for Claude Desktop".into(),
        ));
    }
    validate_route(route)?;

    // 上一次停在写入间隙的 apply 先按日志收敛；后面的 previous 才是已提交基线。
    recovery::recover(
        state_dir,
        &state_dir.join(RECEIPT_FILE),
        &paths.meta,
        &paths.library,
        true,
    )?;

    let previous = read_receipt(state_dir)?;
    if let Some(receipt) = &previous {
        if !same_path(Path::new(&receipt.meta_path), &paths.meta) {
            return Err(Error::Config(format!(
                "the Claude Desktop takeover receipt belongs to {}; undo will not touch this installation",
                receipt.meta_path
            )));
        }
    }
    let meta_raw = read_optional(&paths.meta)?;
    let mut meta = match meta_raw.as_deref() {
        Some(text) => parse_json(text).map_err(|error| {
            Error::Config(format!("cannot parse {}: {error}", paths.meta.display()))
        })?,
        None => Value::Object(Map::new()),
    };
    validate_meta(&meta, &paths.meta)?;
    let uuid = previous
        .as_ref()
        .map(|receipt| receipt.uuid.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if !is_safe_profile_id(&uuid) {
        return Err(Error::Config(
            "the Claude Desktop takeover receipt contains an invalid profile id".into(),
        ));
    }
    let profile_path = paths.profile(&uuid);
    if !profile_path
        .parent()
        .is_some_and(|parent| same_path(parent, &paths.library))
    {
        return Err(Error::Config(
            "the Claude Desktop takeover receipt points outside the configLibrary".into(),
        ));
    }
    let before_profile = read_optional(&profile_path)?;
    if let Some(receipt) = &previous {
        if let Some(text) = &before_profile {
            if !force
                && content_hash(text) != receipt.applied_profile_hash
                && !profile_matches_sealed(
                    text,
                    &receipt.applied_profile_hash,
                    &receipt.applied_profile_keyless_hash,
                    Some(&route.token),
                )
            {
                return Err(Error::Config(
                    "the gateway profile was modified after the takeover; undo before applying again"
                        .into(),
                ));
            }
        }
    }
    let (applied_id_present, original_applied_id) = match &previous {
        Some(receipt) => (
            receipt.applied_id_present,
            receipt.original_applied_id.clone(),
        ),
        None => {
            let object = meta
                .as_object()
                .ok_or_else(|| Error::Config("_meta.json must be a JSON object".into()))?;
            (
                object.contains_key(APPLIED_ID_KEY),
                object.get(APPLIED_ID_KEY).cloned(),
            )
        }
    };

    // 备份只留一次：_meta.json、目标 profile、旧版入口配置。
    backup_once(&paths.meta)?;
    backup_once(&profile_path)?;
    backup_once(&paths.legacy_config)?;

    let profile = profile_value(route)?;
    let profile_text = pretty(&profile)?;
    update_meta(&mut meta, &uuid)?;
    let meta_text = pretty(&meta)?;

    fs::create_dir_all(&paths.library)?;
    let receipt = Receipt {
        version: RECEIPT_VERSION,
        uuid,
        meta_path: paths.meta.display().to_string(),
        profile_path: profile_path.display().to_string(),
        applied_id_present,
        original_applied_id,
        applied_profile_hash: content_hash(&profile_text),
        applied_profile_keyless_hash: profile_keyless_hash(&profile)?,
        applied_meta_hash: content_hash(&meta_text),
    };
    let pending = PendingUpdate::new(
        paths.meta.display().to_string(),
        profile_path.display().to_string(),
        before_profile,
        profile_text,
        meta_raw.clone(),
        meta_text,
        serde_json::to_value(&receipt)?,
    );
    // 先把日志落盘，再改客户端文件；任意一步中断，下一次读取都能收敛。
    pending.begin(state_dir)?;
    #[cfg(test)]
    test_hooks::after_journal(state_dir);
    if read_optional(&paths.meta)? != meta_raw {
        return Err(Error::Config(
            "_meta.json changed while preparing the update".into(),
        ));
    }
    // 读取 before_profile 到真正替换之间还有一个 prepare 窗口；写 profile 前再核对
    // 一次，避免用户在这段时间的修改被静默覆盖。日志里的 before 就是核对基准。
    if read_optional(&profile_path)?.as_deref() != pending.before_profile.as_deref() {
        return Err(Error::Config(
            "the gateway profile changed while preparing the update".into(),
        ));
    }
    pending.write_profile()?;
    if read_optional(&paths.meta)? != meta_raw {
        return Err(Error::Config(
            "_meta.json changed before replacement; the previous receipt is retained".into(),
        ));
    }
    pending.write_meta()?;
    pending.commit(state_dir, &state_dir.join(RECEIPT_FILE))?;
    inspect(paths, state_dir, policy, false, None)
}

pub fn undo(
    paths: &DesktopPaths,
    state_dir: &Path,
    policy: &super::ownership::DesktopPolicy,
    running: bool,
    gateway: Option<&GatewayValues>,
) -> Result<DesktopTakeoverStatus> {
    if running {
        // 运行中不写客户端文件，也不做中断恢复；有收据或写前日志时都要求先退出。
        if read_receipt(state_dir)?.is_some()
            || recovery::pending(state_dir, &paths.meta, &paths.library)?.is_some()
        {
            return Err(Error::Config(
                "quit Claude Desktop before restoring its native configuration".into(),
            ));
        }
        return inspect(paths, state_dir, policy, true, None);
    }
    // 上一次中断的 apply 先收敛，再按已提交的收据撤销。undo 不替用户完成新 apply：
    // 未提交时只把本应用写下的内容收回。
    recovery::recover(
        state_dir,
        &state_dir.join(RECEIPT_FILE),
        &paths.meta,
        &paths.library,
        false,
    )?;
    let Some(receipt) = read_receipt(state_dir)? else {
        return inspect(paths, state_dir, policy, false, None);
    };
    // 与 apply 同一把锁：收据必须属于这套安装，否则撤销会碰到别处的文件。
    if !same_path(Path::new(&receipt.meta_path), &paths.meta) {
        return Err(Error::Config(format!(
            "the Claude Desktop takeover receipt belongs to {}; undo will not touch this installation",
            receipt.meta_path
        )));
    }
    let profile = Path::new(&receipt.profile_path);
    if !profile
        .parent()
        .is_some_and(|parent| same_path(parent, &paths.library))
    {
        return Err(Error::Config(
            "the Claude Desktop takeover receipt points outside the configLibrary; undo will not touch it"
                .into(),
        ));
    }

    let mut kept = Vec::new();
    // profile 被用户改过就不再是我们的文件：保留它和条目，只报告，不静默删除。
    // Claude Desktop 自己把令牌密封不算用户改动，和 inspect 使用同一判定。
    if let Some(text) = read_optional(profile)? {
        let exact_match = content_hash(&text) == receipt.applied_profile_hash;
        if !exact_match
            && !profile_matches_sealed(
                &text,
                &receipt.applied_profile_hash,
                &receipt.applied_profile_keyless_hash,
                gateway.map(|gateway| gateway.token),
            )
        {
            kept.push(TakeoverConflict::new(
                "undo_kept_profile",
                "the gateway profile changed after the takeover; undo kept it and the configLibrary entry",
                false,
            ));
            let mut status = inspect(paths, state_dir, policy, false, None)?;
            status.conflicts.extend(kept);
            return Ok(status);
        }
    }

    let meta_raw = read_optional(&paths.meta)?;
    if let Some(text) = meta_raw.as_deref() {
        let mut meta = parse_json(text).map_err(|error| {
            Error::Config(format!("cannot parse {}: {error}", paths.meta.display()))
        })?;
        let Some(object) = meta.as_object_mut() else {
            return Err(Error::Config("_meta.json must be a JSON object".into()));
        };
        let mut changed = false;
        if let Some(entries) = object.get_mut(ENTRIES_KEY).and_then(Value::as_array_mut) {
            let before = entries.len();
            entries.retain(|entry| {
                entry.get("id").and_then(Value::as_str) != Some(receipt.uuid.as_str())
            });
            changed |= entries.len() != before;
        }
        let current_applied = object
            .get(APPLIED_ID_KEY)
            .and_then(Value::as_str)
            .map(str::to_owned);
        if current_applied.as_deref() == Some(receipt.uuid.as_str()) {
            if receipt.applied_id_present {
                object.insert(
                    APPLIED_ID_KEY.to_owned(),
                    receipt.original_applied_id.clone().unwrap_or(Value::Null),
                );
            } else {
                object.remove(APPLIED_ID_KEY);
            }
            changed = true;
        } else if current_applied.is_some() {
            kept.push(TakeoverConflict::new(
                "applied_id_changed",
                "appliedId now points at another entry; it was left unchanged",
                false,
            ));
        }
        if changed {
            let updated = pretty(&meta)?;
            if read_optional(&paths.meta)? != meta_raw {
                return Err(Error::Config(
                    "_meta.json changed during the restore".into(),
                ));
            }
            atomic_write(&paths.meta, updated.as_bytes())?;
        }
    }

    remove_file_if_exists(profile)?;
    remove_file_if_exists(&state_dir.join(RECEIPT_FILE))?;
    let mut status = inspect(paths, state_dir, policy, false, None)?;
    status.conflicts.extend(kept);
    Ok(status)
}

/// 只读查询 `claude.exe` 是否在运行；查询失败时按运行中保守拒写。
///
/// `cowork-svc.exe` 是 Claude 包里的 LocalSystem 服务，安装后可能一直驻留，
/// 即使桌面主进程已经退出；把它当成桌面运行中会让 apply/undo 永远失败。
pub async fn process_running() -> bool {
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(windows_claude_desktop_running)
            .await
            .unwrap_or(true)
    }
    #[cfg(target_os = "macos")]
    {
        match tokio::process::Command::new("pgrep")
            .args(["-x", "Claude"])
            .status()
            .await
        {
            Ok(status) if status.success() => true,
            Ok(status) if status.code() == Some(1) => false,
            Ok(status) => {
                tracing::warn!(%status, "cannot inspect the Claude Desktop process");
                true
            }
            Err(error) => {
                tracing::warn!(%error, "cannot inspect the Claude Desktop process");
                true
            }
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        false
    }
}

#[cfg(windows)]
fn windows_claude_desktop_running() -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
    };

    // SAFETY: 标准 Toolhelp 只读进程快照枚举；快照句柄在函数返回前关闭。
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        tracing::warn!("cannot inspect the Claude Desktop process");
        return true;
    }

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut found = false;
    let mut has_next = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while has_next {
        let len = entry
            .szExeFile
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        if is_claude_desktop_process_name(&name) {
            found = true;
            break;
        }
        has_next = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }

    unsafe {
        CloseHandle(snapshot);
    }
    found
}

#[cfg(windows)]
fn is_claude_desktop_process_name(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("claude.exe")
}

fn local_app_data_root() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(root) = std::env::var_os("LOCALAPPDATA") {
            Ok(PathBuf::from(root))
        } else {
            let home = dirs::home_dir()
                .ok_or_else(|| Error::Config("cannot resolve the user home directory".into()))?;
            Ok(home.join("AppData").join("Local"))
        }
    }
    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir()
            .ok_or_else(|| Error::Config("cannot resolve the user home directory".into()))?;
        Ok(home.join("Library").join("Application Support"))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        dirs::data_local_dir().ok_or_else(|| {
            Error::Config("cannot resolve the local application data directory".into())
        })
    }
}

fn read_receipt(state_dir: &Path) -> Result<Option<Receipt>> {
    let Some(text) = read_optional(&state_dir.join(RECEIPT_FILE))? else {
        return Ok(None);
    };
    let receipt: Receipt = serde_json::from_str(&text)?;
    if receipt.version != RECEIPT_VERSION {
        return Err(Error::Config(
            "unsupported Claude Desktop takeover receipt".into(),
        ));
    }
    Ok(Some(receipt))
}

fn is_safe_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn validate_meta(meta: &Value, path: &Path) -> Result<()> {
    let Some(object) = meta.as_object() else {
        return Err(Error::Config(format!(
            "{} must be a JSON object",
            path.display()
        )));
    };
    if object
        .get(ENTRIES_KEY)
        .is_some_and(|entries| !entries.is_array())
    {
        return Err(Error::Config(format!(
            "{} in {} is not an array",
            ENTRIES_KEY,
            path.display()
        )));
    }
    Ok(())
}

fn update_meta(meta: &mut Value, uuid: &str) -> Result<()> {
    let Some(object) = meta.as_object_mut() else {
        return Err(Error::Config("_meta.json must be a JSON object".into()));
    };
    let entries = object
        .entry(ENTRIES_KEY.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(entries) = entries.as_array_mut() else {
        return Err(Error::Config(
            "entries in _meta.json must be an array".into(),
        ));
    };
    if let Some(entry) = entries
        .iter_mut()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(uuid))
    {
        if let Some(entry) = entry.as_object_mut() {
            entry.insert(
                "name".to_owned(),
                Value::String(DESKTOP_ENTRY_NAME.to_owned()),
            );
        } else {
            *entry = serde_json::json!({"id": uuid, "name": DESKTOP_ENTRY_NAME});
        }
    } else {
        entries.push(serde_json::json!({"id": uuid, "name": DESKTOP_ENTRY_NAME}));
    }
    object.insert(APPLIED_ID_KEY.to_owned(), Value::String(uuid.to_owned()));
    Ok(())
}

fn meta_has_entry(meta: &Value, uuid: &str) -> bool {
    meta.get(ENTRIES_KEY)
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.get("id").and_then(Value::as_str) == Some(uuid))
        })
}

fn profile_value(route: &DesktopRoute) -> Result<Value> {
    let models = route
        .models
        .iter()
        .map(|model| {
            let mut entry = Map::new();
            entry.insert(
                "name".to_owned(),
                Value::String(discovery_id(&model.model_hash)),
            );
            if let Some(label) = model
                .label
                .as_deref()
                .map(str::trim)
                .filter(|label| !label.is_empty())
            {
                entry.insert("labelOverride".to_owned(), Value::String(label.to_owned()));
            }
            if let Some(tier) = model.tier {
                entry.insert(
                    "anthropicFamilyTier".to_owned(),
                    Value::String(tier.tier().to_owned()),
                );
            }
            entry.insert(
                "behavesAs".to_owned(),
                Value::String(
                    model
                        .tier
                        .map_or(super::DEFAULT_BEHAVES_AS, Family::behaves_as)
                        .to_owned(),
                ),
            );
            // Desktop 只支持 200K 默认窗口或 1M 变体；真实窗口由 Claude Code
            // 的 autoCompactWindow 控制，见 code_settings。没有真实大窗口的模型
            // 不能声明 1M，否则会诱使客户端按 1M 发送。
            if model
                .context_window_tokens
                .is_some_and(|window| window > 200_000)
            {
                entry.insert("supports1m".to_owned(), Value::Bool(true));
                entry.insert("prefer1m".to_owned(), Value::Bool(true));
            }
            Value::Object(entry)
        })
        .collect::<Vec<_>>();
    // 不写 coworkEgressAllowedHosts：它会把 Desktop 的出网范围放开，与本地网关无关。
    Ok(serde_json::json!({
        "inferenceProvider": "gateway",
        "inferenceGatewayBaseUrl": route.base_url.clone(),
        "inferenceGatewayApiKey": route.token.clone(),
        "inferenceGatewayAuthScheme": "bearer",
        "inferenceStreamIdleTimeoutSec": STREAM_IDLE_TIMEOUT_SEC,
        "inferenceModels": models,
        "modelDiscoveryEnabled": false,
        "disableDeploymentModeChooser": true,
        "isClaudeCodeForDesktopEnabled": true,
    }))
}

/// Claude Desktop 启动后会把我们写入的明文网关令牌替换成 `__sealed__:` 加密值。
/// 这是客户端自己的规范化，不是用户修改 profile；只要其余字段与接管时完全一致，
/// 重新用当前令牌替换密封值后应该得到原来的 profile。
fn sealed_profile_text(text: &str, token: &str) -> Option<String> {
    let mut profile = parse_json(text).ok()?;
    let key = profile
        .get("inferenceGatewayApiKey")
        .and_then(Value::as_str)?;
    if !key.starts_with("__sealed__:") {
        return None;
    }
    profile.as_object_mut()?.insert(
        "inferenceGatewayApiKey".to_owned(),
        Value::String(token.to_owned()),
    );
    pretty(&profile).ok()
}

/// 只把令牌替换为固定占位符后的哈希，不依赖当前网关令牌。
fn profile_keyless_hash(profile: &Value) -> Result<String> {
    let mut copy = profile.clone();
    copy.as_object_mut()
        .ok_or_else(|| Error::Config("Claude profile must be a JSON object".into()))?
        .insert(
            "inferenceGatewayApiKey".to_owned(),
            Value::String("__haxsd_byok_profile_key__".into()),
        );
    Ok(content_hash(&pretty(&copy)?))
}

fn keyless_profile_hash(text: &str) -> Option<String> {
    let mut profile = parse_json(text).ok()?;
    let key = profile
        .get("inferenceGatewayApiKey")
        .and_then(Value::as_str)?;
    if !key.starts_with("__sealed__:") {
        return None;
    }
    profile.as_object_mut()?.insert(
        "inferenceGatewayApiKey".to_owned(),
        Value::String("__haxsd_byok_profile_key__".into()),
    );
    pretty(&profile).ok().map(|text| content_hash(&text))
}

/// 旧收据没有 keyless 指纹时仍可用当前令牌重建；新收据不依赖令牌。
fn profile_matches_sealed(
    text: &str,
    applied_hash: &str,
    keyless_hash: &str,
    token: Option<&str>,
) -> bool {
    if let Some(actual) = keyless_profile_hash(text) {
        if !keyless_hash.is_empty() && actual == keyless_hash {
            return true;
        }
    }
    let Some(token) = token else {
        return false;
    };
    sealed_profile_text(text, token)
        .is_some_and(|reconstructed| content_hash(&reconstructed) == applied_hash)
}

/// profile 里的网关入口、令牌与模型列表是否仍对应当前网关。解析失败按不匹配处理：
/// 文件哈希仍对得上时它只可能是损坏或手改，状态会显示 stale 让用户重新应用。
fn profile_points_at(text: &str, gateway: &GatewayValues) -> bool {
    let Ok(profile) = parse_json(text) else {
        return false;
    };
    if profile
        .get("inferenceGatewayBaseUrl")
        .and_then(Value::as_str)
        != Some(gateway.base_url)
        || profile
            .get("inferenceGatewayApiKey")
            .and_then(Value::as_str)
            != Some(gateway.token)
        || profile
            .get("inferenceStreamIdleTimeoutSec")
            .and_then(Value::as_u64)
            != Some(STREAM_IDLE_TIMEOUT_SEC)
    {
        return false;
    }
    // 列表里每一项都是本产品签发的精确发现 ID；模型被正常删除后，这里必须失败，
    // 接管状态转为 stale。别名设置里未列入 profile 的模型不影响这里。
    let Some(models) = profile.get("inferenceModels").and_then(Value::as_array) else {
        return false;
    };
    !models.is_empty()
        && models.iter().all(|entry| {
            entry
                .get("name")
                .and_then(Value::as_str)
                .and_then(discovery_hash)
                .is_some_and(|hash| gateway.model_hashes.contains(&hash))
        })
}

fn validate_route(route: &DesktopRoute) -> Result<()> {
    let url = url::Url::parse(&route.base_url)
        .map_err(|error| Error::Config(format!("invalid Claude gateway URL: {error}")))?;
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") || url.path() != "/" {
        return Err(Error::Config(
            "the Claude gateway URL must be http://127.0.0.1:<port>".into(),
        ));
    }
    if url.port().is_none_or(|port| port == 0) {
        return Err(Error::Config(
            "the Claude gateway URL must include a non-zero port".into(),
        ));
    }
    if route.token.trim().is_empty() {
        return Err(Error::Config("the Claude gateway token is empty".into()));
    }
    Ok(())
}

fn pretty(document: &Value) -> Result<String> {
    Ok(format!("{}\n", serde_json::to_string_pretty(document)?))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs};

    use super::*;
    use crate::claude_client::ownership::DesktopPolicy;

    #[cfg(windows)]
    #[test]
    fn cowork_service_does_not_count_as_the_desktop_process() {
        assert!(is_claude_desktop_process_name("claude.exe"));
        assert!(is_claude_desktop_process_name("Claude.exe"));
        assert!(!is_claude_desktop_process_name("cowork-svc.exe"));
    }

    struct Fixture {
        _root: tempfile::TempDir,
        state: tempfile::TempDir,
        paths: DesktopPaths,
    }

    impl Fixture {
        fn installed() -> Self {
            let root = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            fs::create_dir_all(root.path().join("Claude")).unwrap();
            let paths = DesktopPaths::at_local_app_data(root.path().to_path_buf());
            Self {
                _root: root,
                state,
                paths,
            }
        }

        fn missing() -> Self {
            let root = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let paths = DesktopPaths::at_local_app_data(root.path().to_path_buf());
            Self {
                _root: root,
                state,
                paths,
            }
        }

        fn apply(&self, models: Vec<DesktopModel>) -> DesktopTakeoverStatus {
            apply(
                &self.paths,
                self.state.path(),
                &DesktopPolicy::default(),
                false,
                &route(models),
            )
            .unwrap()
        }

        fn undo(&self) -> DesktopTakeoverStatus {
            undo(
                &self.paths,
                self.state.path(),
                &DesktopPolicy::default(),
                false,
                None,
            )
            .unwrap()
        }

        fn meta(&self) -> Value {
            serde_json::from_str(&fs::read_to_string(&self.paths.meta).unwrap()).unwrap()
        }

        fn write_meta(&self, meta: &Value) {
            fs::create_dir_all(&self.paths.library).unwrap();
            fs::write(&self.paths.meta, serde_json::to_vec_pretty(meta).unwrap()).unwrap();
        }

        fn applied_uuid(&self) -> String {
            self.meta()["appliedId"].as_str().unwrap().to_owned()
        }

        fn profile(&self, uuid: &str) -> Value {
            serde_json::from_str(&fs::read_to_string(self.paths.profile(uuid)).unwrap()).unwrap()
        }
    }

    fn model(hash: &str, label: &str, tier: Option<Family>) -> DesktopModel {
        DesktopModel {
            model_hash: hash.into(),
            label: Some(label.into()),
            tier,
            context_window_tokens: None,
        }
    }

    fn route(models: Vec<DesktopModel>) -> DesktopRoute {
        DesktopRoute {
            base_url: "http://127.0.0.1:43121".into(),
            token: "local-test-token".into(),
            models,
        }
    }

    fn two_models() -> Vec<DesktopModel> {
        vec![
            model("sonnet-hash", "Claude Sonnet", Some(Family::Sonnet)),
            model("opus-hash", "Claude Opus", Some(Family::Opus)),
        ]
    }

    fn model_hashes(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn the_profile_declares_the_local_gateway_and_the_ordered_models() {
        let fixture = Fixture::installed();
        let status = fixture.apply(two_models());
        assert_eq!(status.state, TakeoverState::Applied);
        assert_eq!(status.config_source, ConfigSource::Local);
        assert_eq!(status.conflicts.len(), 0);

        let uuid = fixture.applied_uuid();
        assert_eq!(
            status.profile_path,
            fixture.paths.profile(&uuid).display().to_string()
        );
        let profile = fixture.profile(&uuid);
        assert_eq!(profile["inferenceProvider"], "gateway");
        assert_eq!(profile["inferenceGatewayBaseUrl"], "http://127.0.0.1:43121");
        assert_eq!(profile["inferenceGatewayApiKey"], "local-test-token");
        assert_eq!(profile["inferenceGatewayAuthScheme"], "bearer");
        assert_eq!(
            profile["inferenceStreamIdleTimeoutSec"],
            STREAM_IDLE_TIMEOUT_SEC
        );
        assert_eq!(profile["modelDiscoveryEnabled"], false);
        assert_eq!(profile["disableDeploymentModeChooser"], true);
        assert_eq!(profile["isClaudeCodeForDesktopEnabled"], true);
        assert!(profile.get("coworkEgressAllowedHosts").is_none());
        let models = profile["inferenceModels"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["name"], "claude-sonnet-hash");
        assert_eq!(models[0]["labelOverride"], "Claude Sonnet");
        assert_eq!(models[0]["anthropicFamilyTier"], "sonnet");
        assert_eq!(models[0]["behavesAs"], "claude-sonnet-5");
        assert_eq!(models[1]["name"], "claude-opus-hash");
        assert_eq!(models[1]["anthropicFamilyTier"], "opus");
        assert_eq!(models[1]["behavesAs"], "claude-opus-4-8");
    }

    #[test]
    fn non_family_models_receive_the_default_behaves_as_profile() {
        let fixture = Fixture::installed();
        fixture.apply(vec![
            model("deepseek-hash", "deepseek-flash", None),
            model("haiku-hash", "Claude Haiku", Some(Family::Haiku)),
        ]);

        let profile = fixture.profile(&fixture.applied_uuid());
        let models = profile["inferenceModels"].as_array().unwrap();
        assert!(models[0].get("anthropicFamilyTier").is_none());
        assert_eq!(models[0]["behavesAs"], "claude-opus-4-8");
        assert_eq!(models[1]["behavesAs"], "claude-haiku-5-5");
    }

    #[test]
    fn only_models_with_a_real_long_window_advertise_one_million_context() {
        let fixture = Fixture::installed();
        let mut models = two_models();
        models[0].context_window_tokens = Some(600_000);
        fixture.apply(models);

        let profile = fixture.profile(&fixture.applied_uuid());
        let models = profile["inferenceModels"].as_array().unwrap();
        assert_eq!(models[0]["supports1m"], true);
        assert_eq!(models[0]["prefer1m"], true);
        assert!(models[1].get("supports1m").is_none());
    }

    #[test]
    fn claude_sealing_the_gateway_key_is_not_a_profile_conflict_and_undo_still_works() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile_path = fixture.paths.profile(&uuid);
        let mut sealed = fixture.profile(&uuid);
        sealed["inferenceGatewayApiKey"] = serde_json::json!("__sealed__:v1:test-sealed-value");
        fs::write(
            &profile_path,
            format!("{}\n", serde_json::to_string_pretty(&sealed).unwrap()),
        )
        .unwrap();

        let hashes = model_hashes(&["sonnet-hash", "opus-hash"]);
        let gateway = GatewayValues {
            base_url: "http://127.0.0.1:43121",
            token: "local-test-token",
            available: true,
            model_hashes: &hashes,
        };
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            Some(&gateway),
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        assert!(
            !status
                .conflicts
                .iter()
                .any(|conflict| conflict.code == "profile_modified"),
            "Claude sealing the token must not be treated as a user edit"
        );

        let status = undo(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            Some(&gateway),
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Ready);
        assert!(
            !profile_path.exists(),
            "undo removes the sealed profile we wrote"
        );
    }

    #[test]
    fn a_sealed_profile_can_be_reapplied_and_tracks_gateway_changes() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile_path = fixture.paths.profile(&uuid);
        let mut sealed = fixture.profile(&uuid);
        sealed["inferenceGatewayApiKey"] = serde_json::json!("__sealed__:v1:reapply");
        fs::write(
            &profile_path,
            format!("{}\n", serde_json::to_string_pretty(&sealed).unwrap()),
        )
        .unwrap();

        let status = fixture.apply(two_models());
        assert_eq!(status.state, TakeoverState::Applied);

        let mut sealed = fixture.profile(&uuid);
        sealed["inferenceGatewayApiKey"] = serde_json::json!("__sealed__:v1:stale");
        fs::write(
            &profile_path,
            format!("{}\n", serde_json::to_string_pretty(&sealed).unwrap()),
        )
        .unwrap();
        let hashes = model_hashes(&["sonnet-hash"]);
        let gateway = GatewayValues {
            base_url: "http://127.0.0.1:43121",
            token: "local-test-token",
            available: true,
            model_hashes: &hashes,
        };
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            Some(&gateway),
        )
        .unwrap();
        assert_eq!(
            status.state,
            TakeoverState::Stale,
            "a sealed profile must still reveal a removed model"
        );
    }

    #[test]
    fn a_sealed_profile_can_be_undone_without_the_current_token() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile_path = fixture.paths.profile(&uuid);
        let mut sealed = fixture.profile(&uuid);
        sealed["inferenceGatewayApiKey"] = serde_json::json!("__sealed__:v1:forced-exit");
        fs::write(
            &profile_path,
            format!("{}\n", serde_json::to_string_pretty(&sealed).unwrap()),
        )
        .unwrap();

        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        let status = undo(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Ready);
        assert!(!profile_path.exists());
    }

    #[test]
    fn meta_keeps_other_entries_and_undo_restores_the_original_applied_id() {
        let fixture = Fixture::installed();
        fixture.write_meta(&serde_json::json!({
            "entries": [
                {"id": "other", "name": "Other provider"},
            ],
            "appliedId": "other",
            "unknown": {"keep": true},
        }));
        fixture.apply(two_models());

        let meta = fixture.meta();
        assert_eq!(meta["unknown"]["keep"], true);
        let entries = meta["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["id"], "other");
        assert_eq!(entries[1]["name"], DESKTOP_ENTRY_NAME);
        assert_eq!(meta["appliedId"], fixture.applied_uuid());

        let status = fixture.undo();
        assert_eq!(status.state, TakeoverState::Ready);
        let meta = fixture.meta();
        assert_eq!(meta["appliedId"], "other");
        assert_eq!(meta["entries"].as_array().unwrap().len(), 1);
        assert_eq!(meta["entries"][0]["id"], "other");
        assert!(!fixture.paths.profile("other").exists());
    }

    #[test]
    fn undo_deletes_applied_id_when_it_was_absent_before() {
        let fixture = Fixture::installed();
        fixture.write_meta(&serde_json::json!({"entries": []}));
        fixture.apply(two_models());
        assert!(fixture.meta().get("appliedId").is_some());
        fixture.undo();
        assert!(fixture.meta().get("appliedId").is_none());
    }

    #[test]
    fn appended_uuid_stays_stable_across_repeated_applies() {
        let fixture = Fixture::installed();
        let first = fixture.apply(two_models());
        let first_uuid = fixture.applied_uuid();
        let second = fixture.apply(two_models());
        assert_eq!(second.profile_path, first.profile_path);
        assert_eq!(second.state, TakeoverState::Applied);
        assert_eq!(fixture.meta()["entries"].as_array().unwrap().len(), 1);
        assert_eq!(fixture.applied_uuid(), first_uuid);
        assert!(fixture.paths.profile(&first_uuid).is_file());
    }

    #[test]
    fn machine_policy_is_managed_and_only_guided() {
        let fixture = Fixture::installed();
        let policy = DesktopPolicy {
            machine_values: vec!["AllowedProviders".into()],
            user_values: vec!["UserSetting".into()],
        };
        let status = inspect(&fixture.paths, fixture.state.path(), &policy, false, None).unwrap();
        assert_eq!(status.state, TakeoverState::Managed);
        assert_eq!(status.config_source, ConfigSource::MachinePolicy);
        assert!(status.guided);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "machine_policy" && conflict.blocking));
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "user_policy_overridden" && !conflict.blocking));

        let error = apply(
            &fixture.paths,
            fixture.state.path(),
            &policy,
            false,
            &route(two_models()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("managed"), "{error}");
        assert!(!fixture.paths.meta.exists());
    }

    #[test]
    fn user_policy_is_a_conflict() {
        let fixture = Fixture::installed();
        let policy = DesktopPolicy {
            machine_values: Vec::new(),
            user_values: vec!["AllowedProviders".into()],
        };
        let status = inspect(&fixture.paths, fixture.state.path(), &policy, false, None).unwrap();
        assert_eq!(status.state, TakeoverState::Conflict);
        assert_eq!(status.config_source, ConfigSource::UserPolicy);
        assert!(status.guided);
        assert!(apply(
            &fixture.paths,
            fixture.state.path(),
            &policy,
            false,
            &route(two_models())
        )
        .is_err());
    }

    #[test]
    fn a_running_desktop_keeps_the_configuration_state_and_refuses_writes() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());

        // 运行状态不覆盖配置所有权：已应用的接管还是 applied，只是不能写。
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            true,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        assert!(status.running);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "desktop_running" && conflict.blocking));

        let error = apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            true,
            &route(two_models()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("quit Claude Desktop"), "{error}");

        let error = undo(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            true,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("quit Claude Desktop"), "{error}");

        // 没有接管时运行中也只是 ready，不能显示成另一种配置状态。
        let fresh = Fixture::installed();
        let status = inspect(
            &fresh.paths,
            fresh.state.path(),
            &DesktopPolicy::default(),
            true,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Ready);
        assert!(apply(
            &fresh.paths,
            fresh.state.path(),
            &DesktopPolicy::default(),
            true,
            &route(two_models())
        )
        .is_err());
        assert!(!fresh.paths.meta.exists());
    }

    #[test]
    fn a_missing_desktop_is_reported_without_writing() {
        let fixture = Fixture::missing();
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Missing);
        assert_eq!(status.config_source, ConfigSource::None);
        assert!(status.profile_path.is_empty());
        assert!(apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &route(two_models())
        )
        .is_err());
    }

    #[test]
    fn undo_keeps_other_profiles() {
        let fixture = Fixture::installed();
        fixture.write_meta(&serde_json::json!({
            "entries": [{"id": "other", "name": "Other"}],
            "appliedId": "other",
        }));
        let other = fixture.paths.profile("other");
        fs::create_dir_all(&fixture.paths.library).unwrap();
        fs::write(&other, "{}").unwrap();

        fixture.apply(two_models());
        fixture.undo();
        assert!(other.is_file());
        assert_eq!(fixture.meta()["appliedId"], "other");
    }

    #[test]
    fn the_legacy_desktop_config_is_backed_up_once() {
        let fixture = Fixture::installed();
        fs::create_dir_all(&fixture.paths.data_dir).unwrap();
        fs::write(&fixture.paths.legacy_config, "{\"mcpServers\": {}}").unwrap();
        fixture.apply(two_models());
        let backup = super::super::backup_path(&fixture.paths.legacy_config);
        assert_eq!(fs::read_to_string(backup).unwrap(), "{\"mcpServers\": {}}");
        fixture.undo();
        assert!(fixture.paths.legacy_config.is_file());
    }

    #[test]
    fn an_unparseable_meta_file_disables_undo_until_it_is_fixed() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        fs::write(&fixture.paths.meta, "{ not json").unwrap();

        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Conflict);
        assert!(
            !status.restorable,
            "undo would fail on the same parse error, so it must not be offered"
        );
    }

    #[test]
    fn a_modified_profile_blocks_reapplying_and_undo_keeps_it() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile = fixture.paths.profile(&uuid);
        let edited = "{\"inferenceProvider\": \"gateway\", \"userNote\": true}\n";
        fs::write(&profile, edited).unwrap();

        let error = apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &route(two_models()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("modified"), "{error}");

        // 撤销不删用户改过的 profile，也不拆条目：报告后让用户自己决定。
        let status = fixture.undo();
        assert_eq!(status.state, TakeoverState::Conflict);
        assert!(status.restorable);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "undo_kept_profile" && !conflict.blocking));
        assert_eq!(fs::read_to_string(&profile).unwrap(), edited);
        assert_eq!(fixture.meta()["appliedId"], uuid.as_str());
        assert!(fixture.state.path().join("desktop.json").is_file());
    }

    #[test]
    fn undo_refuses_a_receipt_from_another_installation() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let receipt_path = fixture.state.path().join("desktop.json");
        let mut receipt: Value =
            serde_json::from_str(&fs::read_to_string(&receipt_path).unwrap()).unwrap();
        receipt["meta_path"] =
            Value::String("D:\\Other\\Claude-3p\\configLibrary\\_meta.json".into());
        fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();

        let error = undo(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("belongs to"), "{error}");
        assert!(fixture.paths.profile(&uuid).is_file());
        assert_eq!(fixture.meta()["appliedId"], uuid.as_str());
    }

    #[test]
    fn a_meta_with_a_non_array_entries_field_is_not_replaced() {
        let fixture = Fixture::installed();
        fixture.write_meta(&serde_json::json!({"entries": "legacy"}));
        let error = apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &route(two_models()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("not an array"), "{error}");
        assert_eq!(fixture.meta()["entries"], "legacy");
    }

    fn inspect_with_gateway(
        fixture: &Fixture,
        gateway: Option<&GatewayValues>,
    ) -> DesktopTakeoverStatus {
        inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            gateway,
        )
        .unwrap()
    }

    #[test]
    fn a_rotated_gateway_token_marks_an_applied_desktop_takeover_stale() {
        let fixture = Fixture::installed();
        assert_eq!(fixture.apply(two_models()).state, TakeoverState::Applied);

        let models = model_hashes(&["sonnet-hash", "opus-hash"]);
        let gateway = GatewayValues {
            base_url: "http://127.0.0.1:43121",
            token: "rotated-token",
            available: true,
            model_hashes: &models,
        };
        let status = inspect_with_gateway(&fixture, Some(&gateway));
        assert_eq!(status.state, TakeoverState::Stale);
        assert!(status.restorable, "stale 之后仍然可以撤销");
        let stale = status
            .conflicts
            .iter()
            .find(|conflict| conflict.code == "takeover_stale")
            .expect("stale 必须带一条提示");
        assert!(!stale.blocking);
        assert_eq!(
            stale.message,
            "the gateway settings or model list changed after the takeover; apply again to update the client"
        );

        // 撤销仍然可用：profile 与条目都按收据还原。
        let status = fixture.undo();
        assert_eq!(status.state, TakeoverState::Ready);
        assert!(fixture.meta().get("appliedId").is_none());
    }

    #[test]
    fn a_stopped_gateway_marks_an_applied_desktop_takeover_stale() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());

        let models = model_hashes(&["sonnet-hash", "opus-hash"]);
        let gateway = GatewayValues {
            base_url: "http://127.0.0.1:43121",
            token: "local-test-token",
            available: false,
            model_hashes: &models,
        };
        assert_eq!(
            inspect_with_gateway(&fixture, Some(&gateway)).state,
            TakeoverState::Stale
        );
    }

    #[test]
    fn a_deleted_profile_model_marks_an_applied_takeover_stale() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());

        // 默认模型、地址、令牌都没变，只是 profile 列出的一个精确模型被删除了。
        let models = model_hashes(&["sonnet-hash"]);
        let gateway = GatewayValues {
            base_url: "http://127.0.0.1:43121",
            token: "local-test-token",
            available: true,
            model_hashes: &models,
        };
        let status = inspect_with_gateway(&fixture, Some(&gateway));
        assert_eq!(status.state, TakeoverState::Stale);
        assert!(status.restorable);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "takeover_stale" && !conflict.blocking));

        // 过期不影响撤销：只按收据清理客户端内容。
        assert_eq!(fixture.undo().state, TakeoverState::Ready);
    }

    #[test]
    fn a_desktop_takeover_without_a_receipt_is_never_stale() {
        let fixture = Fixture::installed();
        let models = model_hashes(&["sonnet-hash", "opus-hash"]);
        let gateway = GatewayValues {
            base_url: "http://127.0.0.1:9",
            token: "other-token",
            available: false,
            model_hashes: &models,
        };
        let status = inspect_with_gateway(&fixture, Some(&gateway));
        assert_eq!(status.state, TakeoverState::Ready);
        assert!(!status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "takeover_stale"));
    }

    #[test]
    fn a_profile_without_stream_idle_timeout_is_marked_stale() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile_path = fixture.paths.profile(&uuid);
        let mut legacy_profile = fixture.profile(&uuid);
        legacy_profile
            .as_object_mut()
            .unwrap()
            .remove("inferenceStreamIdleTimeoutSec");
        let legacy_text = pretty(&legacy_profile).unwrap();
        fs::write(&profile_path, &legacy_text).unwrap();

        let receipt_path = fixture.state.path().join(RECEIPT_FILE);
        let mut receipt = read_receipt(fixture.state.path()).unwrap().unwrap();
        receipt.applied_profile_hash = content_hash(&legacy_text);
        receipt.applied_profile_keyless_hash = profile_keyless_hash(&legacy_profile).unwrap();
        atomic_write(
            &receipt_path,
            pretty(&serde_json::to_value(&receipt).unwrap())
                .unwrap()
                .as_bytes(),
        )
        .unwrap();

        let models = model_hashes(&["sonnet-hash", "opus-hash"]);
        let gateway = GatewayValues {
            base_url: "http://127.0.0.1:43121",
            token: "local-test-token",
            available: true,
            model_hashes: &models,
        };
        let status = inspect_with_gateway(&fixture, Some(&gateway));
        assert_eq!(status.state, TakeoverState::Stale);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "takeover_stale" && !conflict.blocking));
    }

    /// 写前日志：任何一次 apply 都必须先落这份日志，再改客户端文件。
    #[cfg(windows)]
    fn pending_journal(fixture: &Fixture) -> PathBuf {
        fixture.state.path().join("desktop.pending.json")
    }

    #[cfg(windows)]
    fn readonly(path: &Path, value: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(value);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn journal(fixture: &Fixture) -> PathBuf {
        fixture.state.path().join(recovery::JOURNAL_FILE)
    }

    fn different_route() -> DesktopRoute {
        route(vec![model("new-hash", "New Model", Some(Family::Opus))])
    }

    #[cfg(windows)]
    #[test]
    fn an_apply_interrupted_at_the_profile_write_rolls_back_to_the_previous_takeover() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile = fixture.paths.profile(&uuid);
        let profile_before = fs::read_to_string(&profile).unwrap();
        let receipt_before = read_receipt(fixture.state.path()).unwrap().unwrap();

        // 收据已写好、profile 原子替换失败：旧实现的半写状态。
        readonly(&profile, true);
        apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &different_route(),
        )
        .unwrap_err();
        readonly(&profile, false);

        assert!(
            pending_journal(&fixture).is_file(),
            "中断的更新必须留下可恢复的写前日志"
        );
        // 第一次状态读取负责收敛自身半写，而不是把它当成用户手改。
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        assert!(!status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "profile_modified"));
        assert_eq!(fs::read_to_string(&profile).unwrap(), profile_before);
        let receipt = read_receipt(fixture.state.path()).unwrap().unwrap();
        assert_eq!(
            receipt.applied_profile_hash,
            receipt_before.applied_profile_hash
        );
        assert!(!pending_journal(&fixture).exists());
        assert_eq!(fixture.undo().state, TakeoverState::Ready);
    }

    #[cfg(windows)]
    #[test]
    fn an_apply_interrupted_at_the_meta_write_completes_the_update() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();

        readonly(&fixture.paths.meta, true);
        apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &different_route(),
        )
        .unwrap_err();
        readonly(&fixture.paths.meta, false);

        assert!(
            pending_journal(&fixture).is_file(),
            "中断的更新必须留下可恢复的写前日志"
        );
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        assert_eq!(
            fixture.profile(&uuid)["inferenceModels"][0]["name"],
            "claude-new-hash"
        );
        assert!(!pending_journal(&fixture).exists());
        assert_eq!(fixture.undo().state, TakeoverState::Ready);
    }

    #[cfg(windows)]
    #[test]
    fn an_apply_interrupted_at_the_receipt_commit_completes_the_update() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let receipt_path = fixture.state.path().join("desktop.json");

        readonly(&receipt_path, true);
        apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &different_route(),
        )
        .unwrap_err();
        readonly(&receipt_path, false);

        assert!(
            pending_journal(&fixture).is_file(),
            "中断的更新必须留下可恢复的写前日志"
        );
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        assert_eq!(
            fixture.profile(&uuid)["inferenceModels"][0]["name"],
            "claude-new-hash"
        );
        let receipt = read_receipt(fixture.state.path()).unwrap().unwrap();
        let profile = fs::read_to_string(fixture.paths.profile(&uuid)).unwrap();
        assert_eq!(receipt.applied_profile_hash, content_hash(&profile));
        assert!(!pending_journal(&fixture).exists());
    }

    #[cfg(windows)]
    #[test]
    fn an_interrupted_apply_never_overwrites_a_profile_the_user_changed() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile = fixture.paths.profile(&uuid);

        readonly(&fixture.paths.meta, true);
        apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &different_route(),
        )
        .unwrap_err();
        readonly(&fixture.paths.meta, false);

        // 用户在失败的更新之后真正改了 profile：恢复不能覆盖它。
        let edited = "{\"inferenceProvider\": \"user\"}\n";
        fs::write(&profile, edited).unwrap();
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&profile).unwrap(), edited);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "profile_modified" && conflict.blocking));

        let status = fixture.undo();
        assert_eq!(fs::read_to_string(&profile).unwrap(), edited);
        assert!(status.restorable);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "undo_kept_profile"));
    }

    fn write_pending(
        fixture: &Fixture,
        uuid: &str,
        before_profile: &str,
        after_profile: &str,
        before_meta: &str,
        after_meta: &str,
        next_receipt: &Receipt,
    ) {
        PendingUpdate::new(
            fixture.paths.meta.display().to_string(),
            fixture.paths.profile(uuid).display().to_string(),
            Some(before_profile.to_owned()),
            after_profile.to_owned(),
            Some(before_meta.to_owned()),
            after_meta.to_owned(),
            serde_json::to_value(next_receipt).unwrap(),
        )
        .begin(fixture.state.path())
        .unwrap();
    }

    fn rewrite_receipt(fixture: &Fixture, receipt: &Receipt) {
        fs::write(
            fixture.state.path().join(RECEIPT_FILE),
            serde_json::to_vec_pretty(receipt).unwrap(),
        )
        .unwrap();
    }

    /// A 已提交 → 应用 B 成功 → 重新留下 B 的写前日志。这是“收据已提交、日志尚未
    /// 删除”的真实磁盘状态，不依赖在 apply 内部注入失败。
    struct AppliedUpdate {
        uuid: String,
        profile_before: String,
        profile_after: String,
        meta_before: String,
        meta_after: String,
        receipt_before: Receipt,
        receipt_after: Receipt,
    }

    fn apply_b_and_leave_committed_log(fixture: &Fixture) -> AppliedUpdate {
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile = fixture.paths.profile(&uuid);
        let profile_before = fs::read_to_string(&profile).unwrap();
        let meta_before = fs::read_to_string(&fixture.paths.meta).unwrap();
        let receipt_before = read_receipt(fixture.state.path()).unwrap().unwrap();

        apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &different_route(),
        )
        .unwrap();

        let profile_after = fs::read_to_string(&profile).unwrap();
        let meta_after = fs::read_to_string(&fixture.paths.meta).unwrap();
        let receipt_after = read_receipt(fixture.state.path()).unwrap().unwrap();
        write_pending(
            fixture,
            &uuid,
            &profile_before,
            &profile_after,
            &meta_before,
            &meta_after,
            &receipt_after,
        );

        AppliedUpdate {
            uuid,
            profile_before,
            profile_after,
            meta_before,
            meta_after,
            receipt_before,
            receipt_after,
        }
    }

    #[test]
    fn a_committed_update_is_not_rolled_back_when_the_user_changes_meta() {
        let fixture = Fixture::installed();
        let update = apply_b_and_leave_committed_log(&fixture);

        // 收据已经提交后，用户只改了 meta：不能把 profile 拉回 A。
        let mut meta: Value = serde_json::from_str(&update.meta_after).unwrap();
        meta["userNote"] = serde_json::json!(true);
        let meta_edited = serde_json::to_string_pretty(&meta).unwrap();
        fs::write(&fixture.paths.meta, &meta_edited).unwrap();

        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();

        assert_eq!(status.state, TakeoverState::Applied);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "apply_committed"));
        assert!(!status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "apply_rolled_back"));
        assert!(!status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "profile_modified"));
        assert_eq!(
            fs::read_to_string(fixture.paths.profile(&update.uuid)).unwrap(),
            update.profile_after
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.meta).unwrap(),
            meta_edited
        );
        assert!(!journal(&fixture).exists());
        assert_eq!(
            read_receipt(fixture.state.path())
                .unwrap()
                .unwrap()
                .applied_profile_hash,
            update.receipt_after.applied_profile_hash
        );
    }

    #[test]
    fn a_committed_update_is_not_rolled_back_when_the_user_changes_the_profile() {
        let fixture = Fixture::installed();
        let update = apply_b_and_leave_committed_log(&fixture);

        let edited = "{\"inferenceProvider\": \"user\"}\n";
        fs::write(fixture.paths.profile(&update.uuid), edited).unwrap();

        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();

        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "apply_committed"));
        assert!(!status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "apply_rolled_back"));
        assert_eq!(
            fs::read_to_string(fixture.paths.profile(&update.uuid)).unwrap(),
            edited
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.meta).unwrap(),
            update.meta_after
        );
        assert!(!journal(&fixture).exists());
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "profile_modified" && conflict.blocking));
    }

    #[test]
    fn managed_policy_only_cleans_a_committed_log_and_never_rolls_it_back() {
        let fixture = Fixture::installed();
        let update = apply_b_and_leave_committed_log(&fixture);
        let policy = DesktopPolicy {
            machine_values: vec!["AllowedProviders".into()],
            user_values: Vec::new(),
        };

        let status = inspect(&fixture.paths, fixture.state.path(), &policy, false, None).unwrap();

        assert_eq!(status.state, TakeoverState::Managed);
        assert_eq!(
            fs::read_to_string(fixture.paths.profile(&update.uuid)).unwrap(),
            update.profile_after
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.meta).unwrap(),
            update.meta_after
        );
        assert!(!journal(&fixture).exists());
        assert_eq!(
            read_receipt(fixture.state.path())
                .unwrap()
                .unwrap()
                .applied_profile_hash,
            update.receipt_after.applied_profile_hash
        );
    }

    #[test]
    fn managed_policy_rolls_back_an_uncommitted_update_instead_of_completing_it() {
        let fixture = Fixture::installed();
        let update = apply_b_and_leave_committed_log(&fixture);
        // 把收据退回 A：profile/meta 已是 B，收据尚未提交，这是未提交的半写。
        rewrite_receipt(&fixture, &update.receipt_before);
        assert_eq!(
            read_receipt(fixture.state.path())
                .unwrap()
                .unwrap()
                .applied_profile_hash,
            update.receipt_before.applied_profile_hash
        );
        let policy = DesktopPolicy {
            machine_values: vec!["AllowedProviders".into()],
            user_values: Vec::new(),
        };

        let status = inspect(&fixture.paths, fixture.state.path(), &policy, false, None).unwrap();

        assert_eq!(status.state, TakeoverState::Managed);
        assert_eq!(
            fs::read_to_string(fixture.paths.profile(&update.uuid)).unwrap(),
            update.profile_before
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.meta).unwrap(),
            update.meta_before
        );
        assert!(!journal(&fixture).exists());
        let receipt = read_receipt(fixture.state.path()).unwrap().unwrap();
        assert_eq!(
            receipt.applied_profile_hash,
            update.receipt_before.applied_profile_hash
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_committed_log_that_cannot_be_deleted_is_retried_without_rolling_back() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x0000_0001;

        let fixture = Fixture::installed();
        let update = apply_b_and_leave_committed_log(&fixture);

        // 独占删除权限之外的其他共享模式：文件仍可读，但 DeleteFile 会失败。
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(journal(&fixture))
            .unwrap();
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        let committed = status
            .conflicts
            .iter()
            .find(|conflict| conflict.code == "apply_committed")
            .expect("删不掉的提交后日志仍应给出已提交提示");
        assert!(
            !committed.message.contains("removed"),
            "删除失败时不能声称日志已移除：{}",
            committed.message
        );
        assert_eq!(
            fs::read_to_string(fixture.paths.profile(&update.uuid)).unwrap(),
            update.profile_after
        );
        assert!(
            journal(&fixture).is_file(),
            "删不掉的提交后日志不能反过来导致回滚"
        );

        drop(held);
        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        assert!(!journal(&fixture).exists());
    }

    #[test]
    fn profile_after_meta_before_rolls_back_profile_without_touching_meta() {
        let fixture = Fixture::installed();
        let update = apply_b_and_leave_committed_log(&fixture);
        // 退回未提交状态：收据 A、meta 回到 A，profile 仍是 B。
        rewrite_receipt(&fixture, &update.receipt_before);
        fs::write(&fixture.paths.meta, &update.meta_before).unwrap();
        let mut after_meta: Value = serde_json::from_str(&update.meta_after).unwrap();
        after_meta["recoveryCase"] = serde_json::json!("after");
        let after_meta = serde_json::to_string_pretty(&after_meta).unwrap();
        assert_ne!(
            after_meta, update.meta_before,
            "本用例要求 after_meta 与 before_meta 不同"
        );
        write_pending(
            &fixture,
            &update.uuid,
            &update.profile_before,
            &update.profile_after,
            &update.meta_before,
            &after_meta,
            &update.receipt_after,
        );

        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();

        assert_eq!(status.state, TakeoverState::Applied);
        assert_eq!(
            fs::read_to_string(fixture.paths.profile(&update.uuid)).unwrap(),
            update.profile_before
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.meta).unwrap(),
            update.meta_before
        );
        assert!(!journal(&fixture).exists());
        let receipt = read_receipt(fixture.state.path()).unwrap().unwrap();
        assert_eq!(
            receipt.applied_profile_hash,
            update.receipt_before.applied_profile_hash
        );
    }

    #[test]
    fn a_committed_log_while_running_stays_applied_or_stale_without_writing() {
        let fixture = Fixture::installed();
        let update = apply_b_and_leave_committed_log(&fixture);

        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            true,
            None,
        )
        .unwrap();
        assert_eq!(status.state, TakeoverState::Applied);
        assert!(status.running);
        let committed = status
            .conflicts
            .iter()
            .find(|conflict| conflict.code == "apply_committed")
            .expect("已提交的残留日志必须给出非阻断提示");
        assert!(!committed.blocking);
        assert!(!committed.message.contains("removed"));
        assert!(!status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "apply_interrupted"));
        assert!(!status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "profile_modified"));
        assert_eq!(
            fs::read_to_string(fixture.paths.profile(&update.uuid)).unwrap(),
            update.profile_after
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.meta).unwrap(),
            update.meta_after
        );
        assert!(journal(&fixture).is_file(), "运行中只读，不能清理日志");

        let models = model_hashes(&["new-hash"]);
        let gateway = GatewayValues {
            base_url: "http://127.0.0.1:43121",
            token: "rotated-token",
            available: true,
            model_hashes: &models,
        };
        let stale = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            true,
            Some(&gateway),
        )
        .unwrap();
        assert_eq!(stale.state, TakeoverState::Stale);
        assert!(stale
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "apply_committed" && !conflict.blocking));
        assert!(!stale
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "apply_interrupted"));
        assert!(journal(&fixture).is_file());
    }

    #[test]
    fn a_first_apply_recovery_does_not_claim_a_previous_receipt() {
        let fixture = Fixture::installed();
        let profile = fixture.paths.profile("first-apply");
        PendingUpdate::new(
            fixture.paths.meta.display().to_string(),
            profile.display().to_string(),
            None,
            "{\"inferenceProvider\": \"gateway\"}\n".into(),
            None,
            "{}\n".into(),
            serde_json::json!({"version": 1}),
        )
        .begin(fixture.state.path())
        .unwrap();

        let status = inspect(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        let preserved = status
            .conflicts
            .iter()
            .find(|conflict| conflict.code == "apply_preserved")
            .expect("首次 apply 的日志恢复必须给出提示");
        assert!(!preserved.blocking);
        for forbidden in ["previous", "kept", "removed"] {
            assert!(
                !preserved.message.contains(forbidden),
                "首次 apply 的提示不能声称保留上一收据：{}",
                preserved.message
            );
        }
        assert!(!journal(&fixture).exists());
    }

    #[test]
    fn a_profile_changed_after_the_journal_write_is_not_overwritten() {
        let fixture = Fixture::installed();
        fixture.apply(two_models());
        let uuid = fixture.applied_uuid();
        let profile = fixture.paths.profile(&uuid);
        let edited = "{\"inferenceProvider\": \"user\", \"stage\": \"prepare\"}\n";
        let state_dir = fixture.state.path().to_path_buf();
        let hook_profile = profile.clone();
        let hook_edited = edited.to_owned();
        test_hooks::set_after_journal(
            &state_dir,
            std::sync::Arc::new(move |_| {
                fs::write(&hook_profile, &hook_edited).unwrap();
            }),
        );

        let error = apply(
            &fixture.paths,
            &state_dir,
            &DesktopPolicy::default(),
            false,
            &different_route(),
        )
        .unwrap_err();
        test_hooks::clear_after_journal(&state_dir);

        assert!(
            error
                .to_string()
                .contains("changed while preparing the update"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&profile).unwrap(), edited);
        let status = inspect(
            &fixture.paths,
            &state_dir,
            &DesktopPolicy::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&profile).unwrap(), edited);
        assert!(status
            .conflicts
            .iter()
            .any(|conflict| conflict.code == "profile_modified" && conflict.blocking));
        assert!(!journal(&fixture).exists());
    }

    #[test]
    fn apply_rejects_receipt_uuid_with_path_traversal() {
        let fixture = Fixture::installed();
        let outside = fixture._root.path().join("outside.json");
        fs::write(&outside, "{\"keep\":true}\n").unwrap();
        let malicious = Receipt {
            version: RECEIPT_VERSION,
            uuid: "../outside".into(),
            meta_path: fixture.paths.meta.display().to_string(),
            profile_path: outside.display().to_string(),
            applied_id_present: false,
            original_applied_id: None,
            applied_profile_hash: "deadbeef".into(),
            applied_profile_keyless_hash: String::new(),
            applied_meta_hash: "deadbeef".into(),
        };
        fs::create_dir_all(fixture.state.path()).unwrap();
        fs::write(
            fixture.state.path().join(RECEIPT_FILE),
            serde_json::to_vec_pretty(&malicious).unwrap(),
        )
        .unwrap();

        let error = apply(
            &fixture.paths,
            fixture.state.path(),
            &DesktopPolicy::default(),
            false,
            &different_route(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("invalid profile id"), "{error}");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "{\"keep\":true}\n");
    }
}
