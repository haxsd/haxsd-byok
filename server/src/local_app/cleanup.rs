//! 应用被强杀后的收尾：替它撤掉写进 Cursor 的代理配置、注入的本地账号、Codex 路由与
//! Devin 宿主插件补丁。
//!
//! 正常退出会走 `CursorHarness::disable()`、`CodexGateway::shutdown()` 与界面上的「恢复
//! 原文件」；`taskkill /F`、崩溃、断电都没有那个机会，而痕迹一旦留在那里，Cursor 就会
//! 一直对着一个没人监听的端口报"连不上代理"，Codex CLI 与 Devin 客户端则每个请求都连接
//! 失败。桌面壳因此另起一个**独立进程**（同一个可执行文件加 `--cleanup-after-exit`）守着：
//! 它等实例锁被释放（= 应用真的没了），把这些痕迹撤掉，然后自己退出。
//!
//! 判定"还在不在"用实例锁而不是进程句柄或心跳：锁跟着内核句柄走，强杀也会立刻释放，
//! 不需要额外的进程 API，也不会因为探活失败误判成"已经死了"。

/// 等待锁被释放时，优雅退出留下的标记：助手看到它就不再撤销 Devin 接管。
const GRACEFUL_EXIT_FILE: &str = "graceful-exit.json";

/// 正常退出时写一份"这次是优雅退出"的标记。
///
/// 收尾助手只能看到实例锁被释放，无法区分正常退出与强杀。没有这个标记时，用户从托盘
/// 正常退出也会被助手当成强杀，Devin 的配置和扩展补丁被自动还原——下一次启动用户还得
/// 重新应用。强杀时没人写标记，助手照旧兜底。
pub fn mark_graceful_exit() {
    let Ok(directory) = crate::config::managed_data_dir() else {
        return;
    };
    let Some(owner) = crate::instance::read_owner(&directory) else {
        return;
    };
    let payload = serde_json::json!({
        "pid": owner.pid,
        "started_at_ms": owner.started_at_ms,
    });
    if let Err(error) = std::fs::write(directory.join(GRACEFUL_EXIT_FILE), payload.to_string()) {
        tracing::warn!(
            %error,
            "failed to record a graceful exit; the cleanup helper may undo the Devin takeover"
        );
    }
}

/// 消费优雅退出标记：匹配本次守护的实例才返回 true。无论是否匹配都删掉，
/// 陈旧的标记不能影响下一次判断。
fn take_graceful_exit(directory: &Path, owner: &Owner) -> bool {
    let path = directory.join(GRACEFUL_EXIT_FILE);
    let matched = std::fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|value| {
            let pid = value.get("pid")?.as_u64()? as u32;
            let started_at_ms = value
                .get("started_at_ms")
                .and_then(serde_json::Value::as_i64);
            Some(Owner { pid, started_at_ms }).filter(|recorded| recorded.is_same_process(owner))
        })
        .is_some();
    let _ = std::fs::remove_file(path);
    matched
}

use std::{path::Path, time::Duration};

use crate::{
    instance::{InstanceLock, Owner},
    store::Store,
    Result,
};

/// 探测间隔：一秒一次，代价可以忽略，而"应用死了到配置被撤掉"最多晚一秒。
const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// Claude Desktop 在应用退出后仍然开着的等待节奏：第一次一秒后再看，之后翻倍到十秒。
///
/// 用户很可能先退出本应用、几分钟后才关 Claude。只试一次的旧行为留下了永远指向死端口
/// 的 profile，直到用户下次手动启动应用。退避让常见的"晚几秒关掉"立刻被收掉，又不会
/// 让长时间挂着的助手每秒去探一次进程与 profile。
const CLAUDE_POLL_INITIAL: Duration = Duration::from_secs(1);
const CLAUDE_POLL_MAX_INTERVAL: Duration = Duration::from_secs(10);
/// 等待上限：过了这一段就不再等，免得一个被遗忘的助手进程整夜挂在用户机器上。
const CLAUDE_POLL_MAX_WAIT: Duration = Duration::from_secs(30 * 60);

/// 等应用退出，然后撤掉它留在用户机器上的接管痕迹。返回是否真的改动了文件。
///
/// "我守的那个实例"取自启动时读到的 `app.lock.owner.json`（`pid` + `started_at_ms`）：
/// 如果等锁期间发现**另一个**进程接管了数据目录（用户重启、自动更新），就什么都不做
/// 直接退出——那些文件归新实例管。
pub async fn cleanup_after_exit() -> Result<bool> {
    let directory = crate::config::managed_data_dir()?;
    let Some(owner) = crate::instance::read_owner(&directory) else {
        // 读不到归属就证明不了"这些痕迹是我守的实例留下的"。按本项目的约定，不能证明是
        // 自己的东西不碰；真被强杀时，下一次启动的 `cleanup_stale_settings` 仍会兜底。
        tracing::warn!("no instance owner record; the exit cleanup helper stands down");
        return Ok(false);
    };
    if !instance_has_exited(&directory, &owner, PROBE_INTERVAL).await? {
        return Ok(false);
    }
    // 确认死亡到动手之间已经有新实例接管（用户重启、自动更新）：那些文件归它管，
    // 助手这时候写只会擦掉它刚写好的东西。清理本身只有几毫秒到一秒，这里挡住的就是
    // "重启恰好落在这一刻"。
    if crate::instance::read_owner(&directory)
        .is_some_and(|current| !current.is_same_process(&owner))
    {
        tracing::info!("a new instance took over; the exit cleanup helper stands down");
        return Ok(false);
    }
    // 正常退出：收尾已在 app 的 shutdown 路径里做过，Devin 接管按产品约定保留。
    if take_graceful_exit(&directory, &owner) {
        tracing::info!(
            "the app exited gracefully; the exit cleanup helper leaves the Devin takeover intact"
        );
        return Ok(false);
    }
    clean_leftovers(&directory, &owner).await
}

/// 等锁被释放，**确认**旧实例真的没了，然后把锁还回去。
///
/// 锁只用来确认死亡，不覆盖清理：清理要打开 Cursor 的 `state.vscdb`（Cursor 自己也在
/// 写那个库，最坏要等它的写锁）并改 `settings.json`。把这段算进持锁时间，新实例那
/// 5 秒的锁重试窗口就会被吃光，用户"退出后马上重开"拿到的是 "another instance is
/// already running"——一次静默的启动失败（`desktop.rs` 的 setup 把它变成 panic）。
/// 这里不把 `InstanceLock` 交出去，类型上就不可能有人握着它去清理。
async fn instance_has_exited(directory: &Path, owner: &Owner, interval: Duration) -> Result<bool> {
    match wait_for_lock(directory, owner, interval).await? {
        Some(lock) => {
            drop(lock);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// 撤掉应用留在用户机器上的接管痕迹，返回是否真的改动了文件。
///
/// 账号先走、配置后走，与 `CursorHarness::disable()` 同一个顺序：配置撤不掉
/// （`settings.json` 被用户改出语法错误、文件被占）时不能再留下一个带着假 Token 的
/// 客户端——那是"登录着但什么都不通"，比一条撤不掉的代理配置难查得多。
///
/// 每一步失败都不该挡住后面的：能撤多少撤多少。
async fn clean_leftovers(directory: &Path, owner: &Owner) -> Result<bool> {
    // 每一步失败都不该挡住后面的：助手没有第二次机会，能撤多少撤多少。
    if let Err(error) = super::clear_injected_account().await {
        tracing::warn!(
            error = %crate::diagnostics::error_chain(&error),
            "exit cleanup could not clear the injected account"
        );
    }
    super::restore_statsig_bootstrap_best_effort().await;
    let mut changed = match super::settings::clear_proxy_settings() {
        Ok(changed) => changed,
        Err(error) => {
            tracing::warn!(
                error = %crate::diagnostics::error_chain(&error),
                "exit cleanup could not clear the Cursor proxy settings"
            );
            false
        }
    };
    match restore_codex_routing().await {
        Ok(restored) => changed |= restored,
        Err(error) => tracing::warn!(
            error = %crate::diagnostics::error_chain(&error),
            "exit cleanup could not restore the Codex route"
        ),
    }
    changed |= restore_devin_settings();
    match crate::antigravity_executor::cleanup::cleanup_custom_executor_settings_if_managed() {
        Ok(cleaned) => changed |= cleaned,
        Err(error) => tracing::warn!(
            error = %crate::diagnostics::error_chain(&error),
            "exit cleanup could not clear residual Antigravity executor config"
        ),
    }
    // Claude 放最后，而且它可以等：客户端常常比网关晚关，那时立即撤销会把一个还活着
    // 的客户端指向死端口。前面几步不跟着等——它们和 Claude 在不在跑无关。
    changed |= wait_and_restore_claude(directory, owner).await;
    Ok(changed)
}

/// 等 Claude Desktop 真正退出，然后把接管撤掉；返回是否真的改动了文件。
async fn wait_and_restore_claude(directory: &Path, owner: &Owner) -> bool {
    wait_and_restore_claude_with(
        || instance_taken_over(directory, owner),
        crate::control::claude::restore_on_forced_exit_status,
        CLAUDE_POLL_INITIAL,
        CLAUDE_POLL_MAX_INTERVAL,
        CLAUDE_POLL_MAX_WAIT,
    )
    .await
}

/// 新实例是否已经接管数据目录：是的话，这批文件归它管，助手必须立刻放手。
///
/// 拿到锁说明没有人在跑——那是一个"可以清理"的瞬间，不是接管，所以立刻还回去。
fn instance_taken_over(directory: &Path, owner: &Owner) -> bool {
    if crate::instance::read_owner(directory).is_some_and(|current| !current.is_same_process(owner))
    {
        return true;
    }
    match InstanceLock::try_acquire_in(directory) {
        Ok(Some(lock)) => {
            drop(lock);
            false
        }
        Ok(None) => true,
        Err(error) => {
            tracing::warn!(
                error = %crate::diagnostics::error_chain(&error),
                "cannot probe the instance lock while waiting for Claude Desktop to exit"
            );
            true
        }
    }
}

/// 有界退避等待：客户端还在跑就等一会儿再看，直到还原、放弃或新实例接管。
///
/// 每一步都要先问"新实例接管了吗"：用户在等待期间重启本应用时，那些 profile 归新实例
/// 管，助手再动手只会擦掉它刚写好的东西。
async fn wait_and_restore_claude_with<IsTakenOver, TryRestore, Fut>(
    mut is_taken_over: IsTakenOver,
    mut try_restore: TryRestore,
    initial_delay: Duration,
    max_delay: Duration,
    max_wait: Duration,
) -> bool
where
    IsTakenOver: FnMut() -> bool,
    TryRestore: FnMut() -> Fut,
    Fut: std::future::Future<Output = crate::control::claude::ForcedExitRestore>,
{
    use crate::control::claude::ForcedExitRestore;

    let started = std::time::Instant::now();
    let mut delay = initial_delay;
    loop {
        if is_taken_over() {
            tracing::info!(
                "a new instance took over; the exit cleanup helper stops waiting for Claude Desktop"
            );
            return false;
        }
        match try_restore().await {
            ForcedExitRestore::Restored => {
                tracing::info!("restored the Claude Desktop profile once it exited");
                return true;
            }
            ForcedExitRestore::NothingToRestore => {
                tracing::debug!("no Claude Desktop takeover was left behind");
                return false;
            }
            ForcedExitRestore::Failed => {
                tracing::warn!("cannot restore the Claude Desktop profile during exit cleanup");
                return false;
            }
            ForcedExitRestore::StillRunning => {
                let elapsed = started.elapsed();
                if elapsed >= max_wait {
                    tracing::warn!(
                        waited_secs = elapsed.as_secs(),
                        "Claude Desktop is still running; giving up on the deferred restore"
                    );
                    return false;
                }
                tokio::time::sleep(delay.min(max_wait - elapsed)).await;
                delay = delay.saturating_mul(2).min(max_delay);
            }
        }
    }
}

/// 把 Devin 用户设置里的两个端点与扩展读取开关还原回接管前的值。
///
/// 优雅退出**不**还原：界面上的「恢复配置」是用户可见的停用步骤，自动还原会让那一步
/// 失效。但被强杀时没人走那条路，设置会一直指向已经消失的端口，扩展也会停留在本应用
/// 放开的读取开关上。两边都只按各自落盘的收据恢复，收据不成立就什么都不做。
fn restore_devin_settings() -> bool {
    let settings = crate::devin::host_detect::settings_path()
        .is_ok_and(|path| crate::devin::host_config::restore_persisted(&path));
    let extension = crate::devin::host_detect::detect()
        .path()
        .is_some_and(crate::devin::host_patch::restore_persisted);
    settings || extension
}

/// 把用户 `~/.codex/config.toml` 里的路由还回去。
///
/// 正常退出由 `CodexGateway::shutdown()` 撤回；被强杀时没人做这件事，那份配置会一直
/// 指向一个没人监听的端口——用户在这期间跑 Codex CLI，每个请求都连接失败，而应用根本
/// 没在跑，界面与提示都不可达。这里按收据还原，与「撤掉 Cursor 接管」同一个决策点。
async fn restore_codex_routing() -> Result<bool> {
    restore_codex_routing_at(
        &crate::config::Config::desktop()?.database_url,
        &crate::codex::RequirementsSource::system(),
    )
    .await
}

/// 只在端点仍属于本机网关时还原：目录/模型漂移不阻止收回，但别家 provider、端点或
/// 令牌接管后什么都不做。有效收据是恢复基线；`restore` 自身还会再按收据校验。
async fn restore_codex_routing_at(
    database_url: &str,
    requirements: &crate::codex::RequirementsSource,
) -> Result<bool> {
    let store = Store::connect(database_url).await?;
    let home = store.codex_settings().await?.resolved_home()?;
    if !crate::codex::config::owned_route_active(&home)? {
        return Ok(false);
    }
    crate::codex::config::restore_forced(&home, requirements)?;
    tracing::info!(home = %home.display(), "exit cleanup restored the Codex route");
    Ok(true)
}

/// 等到实例锁空闲，或者等到它被另一个进程接管。
///
/// 拿到锁说明上一个实例已经结束；被接管说明新实例已经在跑，收尾助手没有事情可做。
/// 锁只用来读这个信号，拿到之后立刻还回去（见 `instance_has_exited`）。
async fn wait_for_lock(
    directory: &Path,
    owner: &Owner,
    interval: Duration,
) -> Result<Option<InstanceLock>> {
    loop {
        if let Some(lock) = InstanceLock::try_acquire_in(directory)? {
            return Ok(Some(lock));
        }
        // 记录里的编号与启动时刻都不是原来了：PID 被复用也算接管（见 `Owner`）。
        if crate::instance::read_owner(directory)
            .is_some_and(|current| !current.is_same_process(owner))
        {
            return Ok(None);
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::{config::ConfigRoute, CodexMode, CodexSettings};

    #[tokio::test]
    async fn waiting_ends_when_the_running_instance_releases_the_lock() {
        let directory = tempfile::tempdir().unwrap();
        let running = InstanceLock::try_acquire_in(directory.path())
            .unwrap()
            .expect("the fixture holds the lock");
        running.record_owner().unwrap();
        let owner = crate::instance::read_owner(directory.path()).expect("the owner record");
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(running);
        });

        let lock = wait_for_lock(directory.path(), &owner, Duration::from_millis(10))
            .await
            .expect("the janitor takes over once the instance is gone")
            .expect("the lock is free");

        assert!(lock.path().ends_with("app.lock"));
        release.await.unwrap();
    }

    /// 强杀时 Claude 还在跑：退避轮询必须等到它退出并完成还原。
    #[tokio::test]
    async fn claude_running_then_exits_eventually_restores() {
        use crate::control::claude::ForcedExitRestore;

        let mut calls = 0;
        let restored = wait_and_restore_claude_with(
            || false,
            || {
                calls += 1;
                let calls = calls;
                async move {
                    if calls < 3 {
                        ForcedExitRestore::StillRunning
                    } else {
                        ForcedExitRestore::Restored
                    }
                }
            },
            Duration::from_millis(1),
            Duration::from_millis(2),
            Duration::from_secs(5),
        )
        .await;

        assert!(restored, "客户端退出后必须完成还原");
        assert_eq!(calls, 3);
    }

    /// 等待期间用户重启了本应用：profile 归新实例管，助手必须立刻放手。
    #[tokio::test]
    async fn claude_wait_stands_down_when_new_instance_takes_over() {
        use crate::control::claude::ForcedExitRestore;

        let calls = std::cell::Cell::new(0);
        let taken_over = std::cell::Cell::new(false);
        let restored = wait_and_restore_claude_with(
            || taken_over.get(),
            || {
                calls.set(calls.get() + 1);
                taken_over.set(true);
                async { ForcedExitRestore::StillRunning }
            },
            Duration::from_millis(1),
            Duration::from_millis(2),
            Duration::from_secs(5),
        )
        .await;

        assert!(!restored);
        assert_eq!(calls.get(), 1, "接管之后不能再碰 Claude 的 profile");
    }

    /// 用户整夜没关 Claude：等待有上限，助手不能挂在用户机器上不走。
    #[tokio::test]
    async fn claude_wait_stops_when_max_wait_budget_expires() {
        use crate::control::claude::ForcedExitRestore;

        let restored = wait_and_restore_claude_with(
            || false,
            || async { ForcedExitRestore::StillRunning },
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(30),
        )
        .await;

        assert!(!restored, "超出等待上限必须放弃");
    }

    /// 没有需要恢复的接管：客户端在不在跑都与助手无关，不能陪它空等。
    #[tokio::test]
    async fn claude_wait_exits_immediately_when_nothing_to_restore() {
        use crate::control::claude::ForcedExitRestore;

        let mut calls = 0;
        let restored = wait_and_restore_claude_with(
            || false,
            || {
                calls += 1;
                async { ForcedExitRestore::NothingToRestore }
            },
            Duration::from_millis(1),
            Duration::from_millis(2),
            Duration::from_secs(5),
        )
        .await;

        assert!(!restored);
        assert_eq!(calls, 1);
    }

    /// 用户重启（或自动更新）之后，旧助手必须放手：那份配置归新实例管。
    #[tokio::test]
    async fn a_new_instance_taking_over_ends_the_wait() {
        let directory = tempfile::tempdir().unwrap();
        let running = InstanceLock::try_acquire_in(directory.path())
            .unwrap()
            .expect("the fixture holds the lock");
        running.record_owner().unwrap();

        let outcome = wait_for_lock(
            directory.path(),
            &Owner {
                pid: u32::MAX,
                started_at_ms: Some(1),
            },
            Duration::from_millis(1),
        )
        .await
        .expect("waiting does not fail");

        assert!(outcome.is_none(), "the janitor must stand down");
    }

    /// PID 复用：编号一样、启动时刻不同，说明"我守的实例"已经死了，助手必须放手。
    #[tokio::test]
    async fn a_recycled_pid_with_a_different_start_time_ends_the_wait() {
        let directory = tempfile::tempdir().unwrap();
        let running = InstanceLock::try_acquire_in(directory.path())
            .unwrap()
            .expect("the fixture holds the lock");
        let started_at_ms = running.record_owner().unwrap();

        let outcome = wait_for_lock(
            directory.path(),
            &Owner {
                pid: std::process::id(),
                started_at_ms: Some(started_at_ms + 1_000),
            },
            Duration::from_millis(1),
        )
        .await
        .expect("waiting does not fail");

        assert!(
            outcome.is_none(),
            "同一个 PID 但启动时刻不同不能当成原来的实例"
        );
    }

    /// 确认死亡之后必须立刻放开锁。
    ///
    /// 清理要打开 Cursor 的 `state.vscdb`（Cursor 自己也在写那个库），把这段算进持锁
    /// 时间，新实例 5 秒的锁重试窗口就会被吃光：用户"退出后马上重开"拿到的是
    /// "another instance is already running"，再往上就是 setup 失败即 panic。
    #[tokio::test]
    async fn the_janitor_hands_the_lock_back_before_cleaning() {
        let directory = tempfile::tempdir().unwrap();
        let running = InstanceLock::try_acquire_in(directory.path())
            .unwrap()
            .expect("the fixture holds the lock");
        running.record_owner().unwrap();
        let owner = crate::instance::read_owner(directory.path()).expect("the owner record");
        drop(running);

        assert!(
            instance_has_exited(directory.path(), &owner, Duration::from_millis(10))
                .await
                .unwrap(),
            "旧实例已经结束，助手应当确认死亡"
        );

        let successor = InstanceLock::try_acquire_in(directory.path())
            .unwrap()
            .expect("助手确认死亡后必须立刻放开锁，否则紧接着的重启会被单实例锁拒绝");
        assert!(successor.path().ends_with("app.lock"));
    }

    /// 强杀时没人走 `CodexGateway::shutdown()`：用户的 `config.toml` 会一直指着那个
    /// 已经没人监听的端口，而这段时间里应用根本没在跑——Codex CLI 每个请求都连接失败，
    /// 界面与提示都不可达。助手必须按收据把它还原。
    #[tokio::test]
    async fn the_janitor_restores_the_codex_route_a_killed_instance_left_behind() {
        let directory = tempfile::tempdir().unwrap();
        let database_url = format!(
            "sqlite://{}",
            directory.path().join("haxsd-byok.db").display()
        );
        let home = directory.path().join("codex-home");
        std::fs::create_dir_all(&home).unwrap();
        let original = "model = \"gpt-5\"\n";
        std::fs::write(home.join("config.toml"), original).unwrap();
        write_codex_settings(&database_url, &home).await;

        assert!(
            !restore_codex_routing_at(
                &database_url,
                &crate::codex::RequirementsSource::unmanaged(),
            )
            .await
            .unwrap(),
            "还没有收据（路由不是我们写的）时什么都不做"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("config.toml")).unwrap(),
            original
        );

        crate::codex::config::apply_with_force(
            &home,
            &route(&home),
            &crate::codex::RequirementsSource::unmanaged(),
            false,
        )
        .unwrap();
        assert!(
            crate::codex::config::inspect(&home, &crate::codex::RequirementsSource::unmanaged())
                .unwrap()
                .applied
        );

        assert!(
            restore_codex_routing_at(
                &database_url,
                &crate::codex::RequirementsSource::unmanaged(),
            )
            .await
            .unwrap(),
            "收据在，路由必须还原"
        );
        assert!(
            !crate::codex::config::inspect(&home, &crate::codex::RequirementsSource::unmanaged())
                .unwrap()
                .applied
        );
        assert_eq!(
            std::fs::read_to_string(home.join("config.toml")).unwrap(),
            original,
            "把用户原来的 config.toml 一字不动地还回去"
        );
    }

    /// 强杀后最终收据有效、残留 pending 损坏：助手仍要按最终收据收回。
    #[tokio::test]
    async fn the_janitor_ignores_a_corrupt_pending_when_final_receipt_is_valid() {
        let directory = tempfile::tempdir().unwrap();
        let database_url = format!(
            "sqlite://{}",
            directory.path().join("haxsd-byok.db").display()
        );
        let home = directory.path().join("codex-home");
        std::fs::create_dir_all(&home).unwrap();
        write_codex_settings(&database_url, &home).await;
        crate::codex::config::apply_with_force(
            &home,
            &route(&home),
            &crate::codex::RequirementsSource::unmanaged(),
            false,
        )
        .unwrap();
        let pending = home.join(".haxsd-byok-routing.pending.json");
        std::fs::write(&pending, "not json").unwrap();

        assert!(
            restore_codex_routing_at(
                &database_url,
                &crate::codex::RequirementsSource::unmanaged(),
            )
            .await
            .unwrap(),
            "最终收据有效时，损坏 pending 不能阻断助手收回"
        );
        assert!(!home.join("config.toml").exists());
        assert!(!pending.exists());
    }

    /// 强杀后目录/模型漂移：端点仍指向本机网关时，助手也要收回。
    #[tokio::test]
    async fn the_janitor_restores_a_route_whose_catalog_drifted_but_endpoint_is_ours() {
        let directory = tempfile::tempdir().unwrap();
        let database_url = format!(
            "sqlite://{}",
            directory.path().join("haxsd-byok.db").display()
        );
        let home = directory.path().join("codex-home");
        std::fs::create_dir_all(&home).unwrap();
        write_codex_settings(&database_url, &home).await;
        crate::codex::config::apply_with_force(
            &home,
            &route(&home),
            &crate::codex::RequirementsSource::unmanaged(),
            false,
        )
        .unwrap();

        let path = home.join("config.toml");
        let mut doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc["model_catalog_json"] =
            toml_edit::value(home.join("drifted-catalog.json").to_string_lossy().as_ref());
        std::fs::write(&path, doc.to_string()).unwrap();
        assert!(
            !crate::codex::config::inspect(&home, &crate::codex::RequirementsSource::unmanaged())
                .unwrap()
                .applied
        );

        assert!(
            restore_codex_routing_at(
                &database_url,
                &crate::codex::RequirementsSource::unmanaged(),
            )
            .await
            .unwrap(),
            "端点仍归本机时，异常退出兜底必须收回"
        );
        assert!(!path.exists(), "首次接管写入的路由必须被清掉");
    }

    /// 往设置表里写一份"Codex 网关已启用、home 在临时目录"的记录：助手就是从这里
    /// 学到该去哪个目录还原（真实值是设置页写下的）。
    async fn write_codex_settings(database_url: &str, home: &Path) {
        let store = Store::connect(database_url).await.unwrap();
        let settings = CodexSettings {
            enabled: true,
            port: 43_120,
            home: home.display().to_string(),
            model_hashes: vec!["test-model".into()],
            default_model_hash: Some("test-model".into()),
            mode: Default::default(),
        };
        sqlx::query(
            "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) \
             VALUES ('codex_gateway', ?, 0)",
        )
        .bind(serde_json::to_string(&settings).unwrap())
        .execute(store.pool())
        .await
        .unwrap();
    }

    fn route(home: &Path) -> ConfigRoute {
        ConfigRoute {
            model: "test-model".into(),
            base_url: "http://127.0.0.1:43120/v1".into(),
            token: "haxsd-test-token".into(),
            catalog_path: home.join("catalog.json"),
            mode: CodexMode::Local,
        }
    }
}
