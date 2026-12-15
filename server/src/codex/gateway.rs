//! Codex 独立回环监听与配置生命周期；读状态不写用户文件。
use super::{
    config::{self, ConfigRoute},
    requirements::RequirementsSource,
    CodexSettings, CodexStatus,
};
use crate::{network::NetworkClients, store::Store, Error, Result};
use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use bytes::Bytes;
use futures_util::StreamExt;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, RwLock},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct CodexGateway {
    inner: Arc<Inner>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(FileStamp {
        modified: metadata.modified().ok(),
        len: metadata.len(),
    })
}

/// 已验证的目录状态：设置、预期目录文件及其内容哈希、config.toml 与已发布目录的
/// 文件时间戳/长度。请求只要三者都未变，就不必再读文件、算哈希或写盘。
#[derive(Clone, Debug, PartialEq, Eq)]
struct CatalogCacheEntry {
    settings: CodexSettings,
    home: PathBuf,
    catalog_path: PathBuf,
    catalog_digest: [u8; 32],
    config_stat: Option<FileStamp>,
    catalog_stat: Option<FileStamp>,
}

struct Inner {
    store: Store,
    clients: NetworkClients,
    runtime: Mutex<Option<Running>>,
    operations: RwLock<()>,
    catalog_cache: std::sync::Mutex<Option<CatalogCacheEntry>>,
    last_error: std::sync::Mutex<Option<String>>,
    active: AtomicUsize,
    request_timeout: Duration,
    idle_timeout: Duration,
    /// 网关令牌在库里只生成一次；`store.codex_token()` 每次都要拿全局写锁，而
    /// 校验请求只需要读它，所以取到之后常驻内存。
    token: tokio::sync::OnceCell<String>,
    /// 管理员 requirements 的明确来源；不缓存文件内容，管理员改策略后下一次
    /// inspect/apply 就能看到。测试注入临时文件，生产在装配边界解析系统路径。
    requirements: RequirementsSource,
    /// 官方 ChatGPT Responses 的转发目标；生产固定为官方入口，测试可注入 mock。
    official_base_url: String,
}

/// 客户端正文的体积上限，以及从连接上读完它的时限。
///
/// 读体发生在全局配置锁之外（见 `responses`），所以时限是唯一的兜底：没有它，
/// 一个连上却不发正文的客户端会让这次请求一直挂到连接消失。
///
/// Codex 每轮都会带上完整历史与 base64 图片，正常长会话就能到 20 MiB 以上；
/// 24 MiB 会在用户没有做错任何事的情况下把下一轮顶成 413。这里与 Cursor 入口
/// 保持同一档 64 MiB，仍然是一个防止失控请求吃光内存的硬上限。
const MAX_REQUEST_BODY: usize = 64 * 1024 * 1024;
const MAX_REQUEST_BODY_TIMEOUT: Duration = Duration::from_secs(30);
struct Running {
    port: u16,
    shutdown: CancellationToken,
    alive: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

/// 跨流的活动计数；响应 Body 被客户端丢弃也释放所有权。
pub(super) struct ActiveRequest {
    gateway: CodexGateway,
}
impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.gateway.inner.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl CodexGateway {
    pub fn new(store: Store, clients: NetworkClients, requirements: RequirementsSource) -> Self {
        Self::with_timeouts(
            store,
            clients,
            requirements,
            Duration::from_secs(3600),
            Duration::from_secs(1800),
        )
    }

    pub fn with_timeouts(
        store: Store,
        clients: NetworkClients,
        requirements: RequirementsSource,
        request_timeout: Duration,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                clients,
                runtime: Mutex::new(None),
                operations: RwLock::new(()),
                catalog_cache: std::sync::Mutex::new(None),
                last_error: std::sync::Mutex::new(None),
                active: AtomicUsize::new(0),
                request_timeout,
                idle_timeout,
                token: tokio::sync::OnceCell::new(),
                requirements,
                official_base_url: super::official::CHATGPT_CODEX_BASE_URL.into(),
            }),
        }
    }

    /// 测试专用：把官方转发目标指向本地 mock，不改变任何生产默认值。
    pub fn with_official_base_url(mut self, base_url: impl Into<String>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.official_base_url = base_url.into();
        }
        self
    }

    /// 校验用的网关令牌：第一次从库里取（可能生成），之后直接读缓存。
    async fn token(&self) -> Result<&str> {
        self.inner
            .token
            .get_or_try_init(|| async { self.inner.store.codex_token().await })
            .await
            .map(String::as_str)
    }
    pub fn router(&self) -> Router {
        Router::new()
            .route(
                "/health",
                get(|| async { Json(serde_json::json!({"ok":true,"service":"codex"})) }),
            )
            .route("/v1/responses", post(responses))
            .with_state(self.clone())
    }

    fn record_error(&self, error: Option<String>) {
        *self
            .inner
            .last_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = error;
    }

    fn clear_catalog_cache(&self) {
        *self
            .inner
            .catalog_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
    }

    fn store_catalog_cache(&self, entry: CatalogCacheEntry) {
        *self
            .inner
            .catalog_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(entry);
    }

    fn catalog_cache_matches(&self, candidate: &CatalogCacheEntry) -> bool {
        let cache = self
            .inner
            .catalog_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache.as_ref().is_some_and(|entry| entry == candidate)
    }

    async fn catalog_cache_candidate(
        &self,
        settings: &CodexSettings,
        home: &Path,
    ) -> Option<CatalogCacheEntry> {
        use sha2::{Digest, Sha256};
        let bytes = self.catalog_bytes(settings).await.ok()?;
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let catalog_path = home.join(format!("haxsd-byok-models-{}.json", hex::encode(digest)));
        let config_path = home.join("config.toml");
        let catalog_path_io = catalog_path.clone();
        let (config_stat, catalog_stat) = tokio::task::spawn_blocking(move || {
            (file_stamp(&config_path), file_stamp(&catalog_path_io))
        })
        .await
        .ok()?;
        Some(CatalogCacheEntry {
            settings: settings.clone(),
            home: home.to_path_buf(),
            catalog_path,
            catalog_digest: digest,
            config_stat,
            catalog_stat,
        })
    }

    fn register_active(&self) -> ActiveRequest {
        self.inner.active.fetch_add(1, Ordering::SeqCst);
        ActiveRequest {
            gateway: self.clone(),
        }
    }

    async fn active_cancellation(&self) -> CancellationToken {
        self.inner
            .runtime
            .lock()
            .await
            .as_ref()
            .map(|running| running.shutdown.clone())
            .unwrap_or_default()
    }

    async fn resolve_model_for_request(
        &self,
        settings: &CodexSettings,
        id: &str,
    ) -> std::result::Result<(bool, Option<crate::model::ModelConfig>), Box<Response>> {
        if !settings.enabled {
            return Err(Box::new(protocol_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Codex gateway is disabled",
            )));
        }
        let official =
            settings.mode == super::CodexMode::Hybrid && super::catalog::is_official_model(id);
        if !official && !settings.model_hashes.iter().any(|selected| selected == id) {
            return Err(Box::new(protocol_error_with_code(
                StatusCode::BAD_REQUEST,
                Some("model_not_found"),
                "Codex requested a model that is not enabled",
            )));
        }
        let model = if official {
            None
        } else {
            match self.inner.store.model(id).await {
                Ok(Some(model)) => Some(model),
                Ok(None) => {
                    return Err(Box::new(protocol_error_with_code(
                        StatusCode::NOT_FOUND,
                        Some("model_not_found"),
                        "Codex model no longer exists",
                    )))
                }
                Err(error) => {
                    return Err(Box::new(protocol_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        error.to_string(),
                    )))
                }
            }
        };
        Ok((official, model))
    }

    pub async fn start(&self) -> Result<()> {
        let _operation = self.inner.operations.write().await;
        self.clear_catalog_cache();
        let settings = self.inner.store.codex_settings().await?;
        // 旧版本把默认模型的窗口写成全局覆盖；启动时清一次，客户端界面不必等到
        // 下一次模型编辑或重新应用才显示逐模型窗口。
        if let Ok(home) = settings.resolved_home() {
            if config::inspect(&home, &self.inner.requirements).is_ok_and(|status| status.applied) {
                if let Err(error) = config::drop_global_limits(&home) {
                    tracing::warn!(%error, "Codex global context limit cleanup failed");
                }
            }
        }
        self.sync_listener(&settings).await
    }

    async fn sync_listener(&self, settings: &CodexSettings) -> Result<()> {
        let mut runtime = self.inner.runtime.lock().await;
        if settings.enabled
            && runtime
                .as_ref()
                .is_some_and(|r| r.port == settings.port && r.alive.load(Ordering::SeqCst))
        {
            return Ok(());
        }
        // 先绑定新端口，失败时旧监听仍可服务，配置也没有被写入。
        let listener = if settings.enabled {
            match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], settings.port))).await {
                Ok(listener) => Some(listener),
                Err(error) => {
                    self.record_error(Some(error.to_string()));
                    return Err(error.into());
                }
            }
        } else {
            None
        };
        if let Some(previous) = runtime.take() {
            previous.shutdown.cancel();
            let mut task = previous.task;
            match tokio::time::timeout(Duration::from_secs(10), &mut task).await {
                Ok(_) => {}
                Err(_) => {
                    task.abort();
                    let _ = task.await;
                    tracing::warn!("Codex listener shutdown timed out");
                }
            }
        }
        if let Some(listener) = listener {
            let shutdown = CancellationToken::new();
            let graceful = shutdown.clone();
            let alive = Arc::new(AtomicBool::new(true));
            let serving = alive.clone();
            let router = self.router();
            let task = tokio::spawn(async move {
                if let Err(error) = axum::serve(listener, router)
                    .with_graceful_shutdown(graceful.cancelled_owned())
                    .await
                {
                    tracing::error!(%error, "Codex listener stopped");
                }
                serving.store(false, Ordering::SeqCst);
            });
            *runtime = Some(Running {
                port: settings.port,
                shutdown,
                alive,
                task,
            });
        }
        self.record_error(None);
        Ok(())
    }

    /// 当前正在监听的端口（自己有监听器时才有值）。
    ///
    /// 保存端口时它算"我们自己的监听器"，不能被当成"被别的程序占用"——否则把同一个端口
    /// 再存一次都会报冲突。与 `status()` 判定 `listening` 的口径一致。
    pub async fn listening_port(&self) -> Option<u16> {
        let runtime = self.inner.runtime.lock().await;
        runtime
            .as_ref()
            .filter(|running| running.alive.load(Ordering::SeqCst))
            .map(|running| running.port)
    }

    pub async fn save_settings(&self, settings: CodexSettings) -> Result<CodexSettings> {
        let _operation = self.inner.operations.write().await;
        self.clear_catalog_cache();
        settings.validate()?;
        if self.inner.active.load(Ordering::SeqCst) != 0 {
            return Err(Error::Config(
                "Codex has active requests; wait before changing its configuration".into(),
            ));
        }
        let previous = self.inner.store.codex_settings().await?;
        // 接管期间只有可用模型目录可以增减：它不改变客户端已写入的网关路由；
        // 端口、目录、开关和默认模型仍要撤销后重新应用。
        if settings != previous
            && config::inspect(&previous.resolved_home()?, &self.inner.requirements)?.applied
            && !only_model_catalog_changed(&previous, &settings)
        {
            return Err(Error::Config(
                "restore the applied Codex configuration before changing gateway settings".into(),
            ));
        }
        // 校验持久化后尝试运行；启动失败回滚设置，旧监听保持运行。
        let saved = self.inner.store.set_codex_settings(settings).await?;
        if let Err(error) = self.sync_listener(&saved).await {
            self.inner.store.set_codex_settings(previous).await?;
            return Err(error);
        }
        // 每次保存都核对一次已发布目录：第一次刷新失败后 retry 的 model_hashes 已经和
        // 库里相同，只看"这次有没有换列表"会永远跳过重试。未接管时这里会快速 no-op。
        if config::inspect(&saved.resolved_home()?, &self.inner.requirements)?.applied {
            let home = saved.resolved_home()?;
            let catalog_result = match self.catalog_bytes(&saved).await {
                Ok(bytes) => self.publish_current_catalog(&home, &saved, &bytes).await,
                Err(error) => Err(error),
            };
            if let Err(error) = catalog_result {
                // 设置已经落库，但显式保存操作不能只报成功：客户端读到的仍是旧目录，
                // 用户会以为新模型已经可用。把两个事实一起返回，并让保存保持可重试。
                return Err(Error::Config(format!(
                    "settings were saved, but the Codex model catalog could not be refreshed: {error}"
                )));
            }
        }
        Ok(saved)
    }

    pub async fn status(&self) -> Result<CodexStatus> {
        self.status_with_restore(Vec::new()).await
    }

    async fn status_with_restore(&self, restore_preserved: Vec<String>) -> Result<CodexStatus> {
        let settings = self.inner.store.codex_settings().await?;
        let home = settings.resolved_home()?;
        let inspected = config::inspect(&home, &self.inner.requirements);
        let (
            configured,
            conflict,
            restorable,
            conflicts,
            managed_conflicts,
            conflict_kind,
            route_owned,
            managed_error,
            managed_scope,
            chatgpt_signed_in,
            config_error,
        ) = match inspected {
            Ok(status) => (
                status.applied,
                status.conflict,
                status.restorable,
                status.conflicts,
                status.managed_conflicts,
                status.conflict_kind,
                status.route_owned,
                status.managed_error,
                status.managed_scope,
                status.chatgpt_signed_in,
                None,
            ),
            Err(error) => (
                false,
                true,
                false,
                Vec::new(),
                Vec::new(),
                "unreadable",
                false,
                None,
                config::MANAGED_SCOPE,
                false,
                Some(error.to_string()),
            ),
        };
        let runtime = self.inner.runtime.lock().await;
        let listening = runtime
            .as_ref()
            .is_some_and(|r| r.port == settings.port && r.alive.load(Ordering::SeqCst));
        let calls: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM llm_calls WHERE client_source = 'codex'")
                .fetch_one(self.inner.store.pool())
                .await?;
        Ok(CodexStatus {
            enabled: settings.enabled,
            listening,
            port: settings.port,
            mode: settings.mode,
            configured,
            config_conflict: conflict,
            restorable,
            conflicts,
            managed_conflicts,
            restore_preserved,
            conflict_kind,
            route_owned,
            managed_error,
            managed_scope,
            chatgpt_signed_in,
            home: home.display().to_string(),
            calls: calls.max(0) as usize,
            last_error: config_error.or_else(|| {
                self.inner
                    .last_error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            }),
        })
    }

    pub async fn apply(&self) -> Result<CodexStatus> {
        self.apply_with_force(false).await
    }

    pub async fn apply_with_force(&self, force: bool) -> Result<CodexStatus> {
        let _operation = self.inner.operations.write().await;
        self.clear_catalog_cache();
        let settings = self.inner.store.codex_settings().await?;
        if !settings.enabled {
            return Err(Error::Config(
                "enable the Codex gateway before applying configuration".into(),
            ));
        }
        if self.inner.active.load(Ordering::SeqCst) != 0 {
            return Err(Error::Config(
                "Codex has active requests; wait before applying configuration".into(),
            ));
        }
        let home = settings.resolved_home()?;
        let inspected = config::inspect(&home, &self.inner.requirements)?;
        if inspected.conflict {
            let blocking = matches!(
                inspected.conflict_kind,
                "incomplete_update" | "policy_unavailable" | "managed"
            );
            if !force || blocking {
                return Err(Error::Config(
                    match inspected.conflict_kind {
                        "incomplete_update" => {
                            "restore the interrupted Codex configuration update before applying"
                        }
                        "policy_unavailable" => {
                            "Codex requirements could not be read; refusing to apply"
                        }
                        "managed" => "Codex routing is constrained by administrator requirements",
                        "local_drift" => {
                            "Codex configuration still points at this gateway but its catalog or model changed"
                        }
                        _ => "Codex routing conflicts with external configuration",
                    }
                    .into(),
                ));
            }
        }
        self.sync_listener(&settings).await?;
        // 目录正文与自愈发布共用同一份序列化，两边不会漂移。
        let catalog = self.catalog_bytes(&settings).await?;
        let default = settings
            .default_model_hash
            .as_ref()
            .filter(|id| settings.model_hashes.contains(id))
            .ok_or_else(|| Error::Config("select a default Codex model".into()))?;
        let default = self
            .inner
            .store
            .model(default)
            .await?
            .ok_or_else(|| Error::Config(format!("unknown Codex model: {default}")))?;
        // 已接管时目录指针是应用自己维护的：先原地刷新指针和收据，避免把
        // “模型库编辑后目录内容变化”误判成用户改了 Codex 路由而拒绝应用。
        let catalog_path = config::catalog_path_for(&home, &catalog);
        config::apply_with_catalog(
            &home,
            &ConfigRoute {
                model: default.model_hash.clone(),
                base_url: format!("http://127.0.0.1:{}/v1", settings.port),
                token: self.inner.store.codex_token().await?,
                catalog_path,
                mode: settings.mode,
            },
            &catalog,
            &self.inner.requirements,
            force,
        )?;
        self.status().await
    }

    /// 本次发布选中的模型 + 每个模型当前的路由指纹；`apply` 与请求路径上的目录
    /// 自愈共用它，保证两边写出的目录是同一份东西。
    async fn catalog_bytes(&self, settings: &CodexSettings) -> Result<Vec<u8>> {
        let mut models = Vec::new();
        for id in &settings.model_hashes {
            models.push(
                self.inner
                    .store
                    .model(id)
                    .await?
                    .ok_or_else(|| Error::Config(format!("unknown Codex model: {id}")))?,
            );
        }
        Ok(serde_json::to_vec_pretty(
            &if settings.mode == super::CodexMode::Hybrid {
                super::catalog::build_hybrid_catalog(&models)?
            } else {
                super::catalog::build_catalog(&models)?
            },
        )?)
    }

    /// 目录是写给客户端的快照，模型被编辑后它会过期。让用户为一次正常编辑付出
    /// 整条链路不可用的代价不对：请求本来就走模型库里的最新配置，这里把目录刷新
    /// 到最新，客户端下一次会话会读到它。
    ///
    /// 比较的是**整份目录**（新组装的 vs 已发布的），不是单个路由指纹：指纹只覆盖路由
    /// 相关字段，改 `display_name` 这类目录可见字段不会让它变化，于是客户端永远显示旧名字。
    ///
    /// 调用方必须持有 `operations` 锁：`config::republish_catalog` 会重写收据，而
    /// `apply` / `restore` / `save_settings` 同样在锁内读写收据——两边并发就会互相覆盖。
    /// 这里不自己取锁（调用方已持有），锁的作用是"每次请求与配置生命周期操作互斥"，
    /// 不是"与无活跃请求前提互斥"。
    ///
    /// 读写都是同步文件 IO，放到阻塞线程池：这条路径每次请求都会走，不能占住
    /// async 工作线程。旧版本全局窗口的清理不在这里——请求路径不做强制修改，
    /// 它留在 `start` / `apply`。
    async fn publish_current_catalog(
        &self,
        home: &std::path::Path,
        settings: &CodexSettings,
        catalog_bytes: &[u8],
    ) -> Result<Option<CatalogCacheEntry>> {
        use sha2::{Digest, Sha256};
        let path = home.to_path_buf();
        let requirements = self.inner.requirements.clone();
        let applied = tokio::task::spawn_blocking({
            let path = path.clone();
            move || config::applied_catalog(&path, &requirements)
        })
        .await
        .map_err(|error| Error::Store(format!("catalog read task failed: {error}")))??;
        let Some(catalog) = applied else {
            return Ok(None);
        };
        let fresh: serde_json::Value = serde_json::from_slice(catalog_bytes)?;
        if fresh != catalog {
            let bytes = serde_json::to_vec_pretty(&fresh)?;
            let write_path = path.clone();
            tokio::task::spawn_blocking(move || config::republish_catalog(&write_path, &bytes))
                .await
                .map_err(|error| {
                    Error::Store(format!("catalog republish task failed: {error}"))
                })??;
        }
        let digest: [u8; 32] = Sha256::digest(catalog_bytes).into();
        let catalog_path = path.join(format!("haxsd-byok-models-{}.json", hex::encode(digest)));
        let config_path = path.join("config.toml");
        let catalog_path_io = catalog_path.clone();
        let (config_stat, catalog_stat) = tokio::task::spawn_blocking(move || {
            (file_stamp(&config_path), file_stamp(&catalog_path_io))
        })
        .await
        .map_err(|error| Error::Store(format!("catalog stat task failed: {error}")))?;
        if config_stat.is_none() || catalog_stat.is_none() {
            return Ok(None);
        }
        Ok(Some(CatalogCacheEntry {
            settings: settings.clone(),
            home: path,
            catalog_path,
            catalog_digest: digest,
            config_stat,
            catalog_stat,
        }))
    }

    pub async fn restore(&self) -> Result<CodexStatus> {
        let _operation = self.inner.operations.write().await;
        self.clear_catalog_cache();
        if self.inner.active.load(Ordering::SeqCst) != 0 {
            return Err(Error::Config(
                "Codex has active requests; wait before restoring configuration".into(),
            ));
        }
        let settings = self.inner.store.codex_settings().await?;
        let restored = config::restore(&settings.resolved_home()?, &self.inner.requirements)?;
        self.status_with_restore(restored.restore_preserved).await
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _operation = self.inner.operations.write().await;
        self.clear_catalog_cache();
        let settings = self.inner.store.codex_settings().await?;
        let home = settings.resolved_home()?;
        // 只按"请求出口是否仍属于本机网关"决定收回：目录指针或 model 被客户端改过时
        // 配置仍指向本应用即将停止的端口，应当收回；provider/端点/令牌已被别家接管时
        // 不碰别人的配置。
        let restored = if config::owned_route_active(&home)? {
            config::restore_forced(&home, &self.inner.requirements).map(|_| ())
        } else {
            Ok(())
        };
        let disabled = CodexSettings {
            enabled: false,
            ..settings
        };
        self.sync_listener(&disabled).await?;
        restored
    }
}

fn only_model_catalog_changed(previous: &CodexSettings, next: &CodexSettings) -> bool {
    // 把允许变化的字段还原成旧值后再整体比较：以后给设置加字段时，默认仍会
    // 被挡在接管期间，而不是因为漏列比较条件悄悄放行。
    let mut catalog_only = next.clone();
    catalog_only.model_hashes = previous.model_hashes.clone();
    catalog_only == *previous
}

async fn responses(State(gateway): State<CodexGateway>, request: Request<Body>) -> Response {
    let headers = request.headers().clone();
    let settings_for_auth = match gateway.inner.store.codex_settings().await {
        Ok(settings) => settings,
        Err(error) => return protocol_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let expected = match gateway.token().await {
        Ok(token) => token.to_owned(),
        Err(error) => return protocol_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let uses_local_header = settings_for_auth.mode == super::CodexMode::Hybrid;
    if uses_local_header {
        let local = headers
            .get(super::official::LOCAL_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if local != expected {
            return protocol_error(StatusCode::UNAUTHORIZED, "invalid Codex gateway token");
        }
    } else {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if authorization != format!("Bearer {expected}") {
            return protocol_error(StatusCode::UNAUTHORIZED, "invalid Codex gateway token");
        }
    }
    // 正文必须在取全局配置锁之前读完：那把锁的持有者是配置生命周期操作
    // （apply / save_settings / restore / shutdown），让一个慢客户端在锁里等正文，
    // 等于让配置操作和退出收回一起等它。读体本身也要有时限，否则一个连上却不发
    // 正文的客户端会把这次请求永久挂住。
    let bytes = match tokio::time::timeout(
        MAX_REQUEST_BODY_TIMEOUT,
        to_bytes(request.into_body(), MAX_REQUEST_BODY),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => {
            tracing::warn!(
                limit = MAX_REQUEST_BODY,
                content_length = headers
                    .get(header::CONTENT_LENGTH)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("unknown"),
                %error,
                "Codex request body could not be read within the size limit"
            );
            return protocol_error(StatusCode::PAYLOAD_TOO_LARGE, "Codex request is too large");
        }
        Err(_) => {
            return protocol_error(
                StatusCode::REQUEST_TIMEOUT,
                "Codex request body was not received in time",
            )
        }
    };
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = match encoding {
        Some(encoding) if !encoding.trim().is_empty() => {
            match tokio::task::spawn_blocking(move || decode_request_body(&encoding, bytes)).await {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(error)) => {
                    return protocol_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, error.to_string())
                }
                Err(error) => {
                    return protocol_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed to decode Codex request body: {error}"),
                    )
                }
            }
        }
        _ => bytes,
    };
    let body: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(error) => return protocol_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let id = body
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    // 快路径：准入与目录新鲜度核对只需要共享锁，多个请求可以并行通过；
    // 只有目录缺失/过期或未命中缓存时才升级到独占锁做写盘自愈。
    let mut official;
    let mut model;
    let mut home;
    let mut pending_active = None;
    let mut fast_active = None;
    {
        let _operation = gateway.inner.operations.read().await;
        let settings = match gateway.inner.store.codex_settings().await {
            Ok(settings) => settings,
            Err(error) => {
                return protocol_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        };
        let (resolved_official, resolved_model) =
            match gateway.resolve_model_for_request(&settings, id).await {
                Ok(resolved) => resolved,
                Err(response) => return *response,
            };
        official = resolved_official;
        model = resolved_model;
        home = match settings.resolved_home() {
            Ok(home) => home,
            Err(error) => {
                return protocol_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        };
        let active = gateway.register_active();
        let cache_hit = match gateway.catalog_cache_candidate(&settings, &home).await {
            Some(candidate) => gateway.catalog_cache_matches(&candidate),
            None => false,
        };
        if cache_hit {
            let cancellation = gateway.active_cancellation().await;
            fast_active = Some((active, cancellation));
        } else {
            pending_active = Some(active);
        }
    }
    let (active, cancellation) = if let Some(registered) = fast_active {
        registered
    } else {
        let active = pending_active.expect("active request guard");
        let operation = gateway.inner.operations.write().await;
        let settings = match gateway.inner.store.codex_settings().await {
            Ok(settings) => settings,
            Err(error) => {
                return protocol_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        };
        let (resolved_official, resolved_model) =
            match gateway.resolve_model_for_request(&settings, id).await {
                Ok(resolved) => resolved,
                Err(response) => return *response,
            };
        official = resolved_official;
        model = resolved_model;
        home = match settings.resolved_home() {
            Ok(home) => home,
            Err(error) => {
                return protocol_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        };
        // 目录过期（模型在 apply 之后被编辑）不是错误：把目录刷新成当前配置后继续
        // 服务。刷新失败也只留 warn——请求用的是模型库里的最新配置，目录只影响客户端
        // 下一次会话；失败时不能写入缓存，否则外部篡改会被当成已验证状态。
        let catalog_result = match gateway.catalog_bytes(&settings).await {
            Ok(bytes) => {
                gateway
                    .publish_current_catalog(&home, &settings, &bytes)
                    .await
            }
            Err(error) => Err(error),
        };
        match catalog_result {
            Ok(Some(entry)) => gateway.store_catalog_cache(entry),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    error = %crate::diagnostics::error_chain(&error),
                    "Codex model catalog refresh failed; serving with the model store"
                );
            }
        }
        let cancellation = gateway.active_cancellation().await;
        drop(operation);
        (active, cancellation)
    };
    if official {
        let outbound = match crate::network::OutboundClient::provider(
            gateway.inner.clients.clone(),
            gateway.inner.request_timeout,
        )
        .await
        {
            Ok(client) => client,
            Err(error) => {
                return protocol_error(StatusCode::BAD_GATEWAY, error.to_string());
            }
        };
        let mut official_headers = headers.clone();
        if !official_headers.contains_key(header::AUTHORIZATION) {
            let Some(token) = super::official::chatgpt_access_token(&home) else {
                return protocol_error(
                    StatusCode::UNAUTHORIZED,
                    "sign in to ChatGPT before using Codex hybrid mode",
                );
            };
            let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) else {
                return protocol_error(
                    StatusCode::UNAUTHORIZED,
                    "the stored ChatGPT credential is not a valid bearer token",
                );
            };
            official_headers.insert(header::AUTHORIZATION, value);
        }
        if !official_headers.contains_key("chatgpt-account-id") {
            if let Some(account_id) = super::official::chatgpt_account_id(&home) {
                if let Ok(value) = HeaderValue::from_str(&account_id) {
                    official_headers.insert(
                        axum::http::HeaderName::from_static("chatgpt-account-id"),
                        value,
                    );
                }
            }
        }
        let response = match super::official::forward(
            &outbound,
            &gateway.inner.official_base_url,
            &official_headers,
            bytes,
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(
                    error = %crate::diagnostics::error_chain(&error),
                    "official Codex request failed"
                );
                return protocol_error(StatusCode::BAD_GATEWAY, "official Codex request failed");
            }
        };
        return official_response(response, active, cancellation);
    }
    let thread_id = header_value(
        &headers,
        &[
            "thread-id",
            "x-codex-thread-id",
            "session-id",
            "x-codex-session-id",
        ],
    );
    let subagent = header_value(&headers, &["x-openai-subagent"]);
    let model = model.expect("local model was resolved above");
    super::upstream::respond(
        gateway.inner.store.clone(),
        gateway.inner.clients.clone(),
        super::upstream::RequestContext {
            model,
            source: body,
            timeout: gateway.inner.request_timeout,
            idle: gateway.inner.idle_timeout,
            cancellation,
            thread_id,
            subagent,
        },
        active,
    )
    .await
}

fn header_value(headers: &axum::http::HeaderMap, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        headers
            .get(*name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

const MAX_CODEX_DECODED_BYTES: usize = 64 * 1024 * 1024;

/// Codex 混合模式可能按官方客户端的行为发 zstd 请求体。解压后再解析模型 slug；
/// 转发给官方时不再带 `content-encoding`，避免官方后端重复解压。
fn decode_request_body(encoding: &str, bytes: Bytes) -> Result<Bytes> {
    use std::io::Read as _;

    let mut decoded = bytes;
    for item in encoding.split(',').rev() {
        let item = item.trim();
        if item.is_empty() || item.eq_ignore_ascii_case("identity") {
            continue;
        }
        if item.eq_ignore_ascii_case("zstd") {
            let decoder = zstd::stream::Decoder::new(decoded.as_ref())
                .map_err(|error| Error::Protocol(format!("invalid zstd request body: {error}")))?;
            let mut plain = Vec::new();
            decoder
                .take((MAX_CODEX_DECODED_BYTES + 1) as u64)
                .read_to_end(&mut plain)
                .map_err(|error| Error::Protocol(format!("invalid zstd request body: {error}")))?;
            if plain.len() > MAX_CODEX_DECODED_BYTES {
                return Err(Error::Protocol(format!(
                    "decoded Codex request body exceeds {MAX_CODEX_DECODED_BYTES} bytes"
                )));
            }
            decoded = Bytes::from(plain);
        } else {
            return Err(Error::Protocol(format!(
                "unsupported Codex request encoding: {item}"
            )));
        }
    }
    Ok(decoded)
}

/// 官方响应：保留状态码和端到端响应头，正文逐块流回客户端；活动计数跟着流一起释放。
fn official_response(
    upstream: reqwest::Response,
    active: ActiveRequest,
    cancellation: CancellationToken,
) -> Response {
    let status = upstream.status();
    let headers = upstream.headers().clone();
    let mut builder = Response::builder().status(status);
    for (name, value) in headers.iter() {
        if super::official::should_skip_response_header(name) {
            continue;
        }
        builder = builder.header(name, value);
    }
    let mut stream = upstream.bytes_stream();
    let body = async_stream::stream! {
        let _active = active;
        loop {
            let next = tokio::select! {
                _ = cancellation.cancelled() => break,
                next = stream.next() => next,
            };
            match next {
                Some(Ok(bytes)) => yield Ok::<Bytes, std::io::Error>(bytes),
                Some(Err(error)) => {
                    tracing::warn!(%error, "official Codex response stream ended with an error");
                    yield Err(std::io::Error::other(error.to_string()));
                    break;
                }
                None => break,
            }
        }
    };
    match builder.body(Body::from_stream(body)) {
        Ok(response) => response,
        Err(error) => protocol_error(
            StatusCode::BAD_GATEWAY,
            format!("official Codex response could not be relayed: {error}"),
        ),
    }
}

pub(super) fn protocol_error(status: StatusCode, message: impl Into<String>) -> Response {
    protocol_error_with_code(status, None, message)
}

pub(super) fn protocol_error_with_code(
    status: StatusCode,
    code: Option<&str>,
    message: impl Into<String>,
) -> Response {
    let mut error = serde_json::json!({
        "type": "invalid_request_error",
        "message": message.into(),
    });
    if let Some(code) = code.filter(|value| is_safe_error_token(value)) {
        error["code"] = serde_json::json!(code);
    }
    (status, Json(serde_json::json!({"error": error}))).into_response()
}

/// 对话失败的外壳：协议结构不变，message 换成稳定码 + 安全摘要 + 定位编号。
///
/// `codex/upstream.rs` 在拿到调用编号后调用它；没有编号的前置失败传 `None`，
/// 文案里会明确标 unknown，不伪造编号。
pub(super) fn protocol_failure(
    status: StatusCode,
    error: &Error,
    reference: Option<&str>,
) -> Response {
    protocol_failure_with_meta(status, error, reference, None, None, None)
}

pub(super) fn protocol_failure_with_meta(
    status: StatusCode,
    error: &Error,
    reference: Option<&str>,
    error_code: Option<&str>,
    error_type: Option<&str>,
    retry_after: Option<u64>,
) -> Response {
    let message = match reference {
        Some(reference) => error.public_message_with_reference(reference),
        None => error.public_message(),
    };
    tracing::warn!(
        code = error.code(),
        status = ?error.upstream_status(),
        detail = %error.diagnostic_message(),
        "Codex request failed; the client receives the stable code and summary only"
    );
    let kind = error_type
        .filter(|value| is_safe_error_token(value))
        .unwrap_or("invalid_request_error");
    let mut err = serde_json::json!({"type": kind, "message": message});
    if let Some(code) = error_code.filter(|value| is_safe_error_token(value)) {
        err["code"] = serde_json::json!(code);
    }
    let mut response = (status, Json(serde_json::json!({"error": err}))).into_response();
    if let Some(seconds) = retry_after.filter(|seconds| (1..=3600).contains(seconds)) {
        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
    }
    response
}

fn is_safe_error_token(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ModelConfigInput, ModelType};
    use crate::store::{ProxyMode, ProxySettingsInput};
    use std::pin::Pin;
    use std::task::{Context, Poll};

    #[test]
    fn the_request_body_limit_stays_at_64_mib() {
        assert_eq!(MAX_REQUEST_BODY, 64 * 1024 * 1024);
        assert_eq!(MAX_CODEX_DECODED_BYTES, 64 * 1024 * 1024);
    }

    /// 解压后的正文上限不能比线路上限更宽：否则一条压缩请求通过 64 MiB 检查后
    /// 还能展开成更大的内存占用。
    #[test]
    fn the_decoded_body_limit_cannot_be_wider_than_the_wire_limit() {
        assert_eq!(
            MAX_CODEX_DECODED_BYTES, MAX_REQUEST_BODY,
            "解压后上限必须与请求体上限一致"
        );
    }

    /// 压缩炸弹：压缩输入很小，解压后越过上限。必须命中"解压后超限"分支，而不是
    /// 把正文完整展开再判断。这里直接调用解码函数，不经过网络发送 64 MiB 正文。
    #[test]
    fn an_oversized_decoded_request_body_is_rejected_at_the_limit() {
        use std::io::Write as _;

        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 0).unwrap();
        let chunk = vec![0_u8; 8 * 1024];
        let mut written = 0_usize;
        while written <= MAX_CODEX_DECODED_BYTES {
            encoder.write_all(&chunk).unwrap();
            written += chunk.len();
        }
        let compressed = encoder.finish().unwrap();
        assert!(
            compressed.len() < 1024 * 1024,
            "边界用例的压缩输入必须很小：{}",
            compressed.len()
        );

        let error = decode_request_body("zstd", bytes::Bytes::from(compressed))
            .expect_err("解压后越过 64 MiB 的正文必须被拒绝");
        assert!(
            error
                .to_string()
                .contains("decoded Codex request body exceeds"),
            "{error}"
        );
    }

    /// 上限之内的压缩正文按原样解开：证明上面的拒绝来自上限判断，而不是 zstd 解码失败。
    #[test]
    fn a_compressed_body_within_the_limit_decodes_verbatim() {
        let plain = br#"{"model":"gpt-5-codex","stream":true}"#;
        let compressed = zstd::encode_all(&plain[..], 0).unwrap();
        assert_eq!(
            decode_request_body("zstd", bytes::Bytes::from(compressed)).unwrap(),
            bytes::Bytes::from_static(plain)
        );
        assert_eq!(
            decode_request_body("identity", bytes::Bytes::from_static(plain)).unwrap(),
            bytes::Bytes::from_static(plain)
        );
        let error = decode_request_body("br", bytes::Bytes::new()).unwrap_err();
        assert!(error.to_string().contains("unsupported"), "{error}");
    }

    /// 一个只连上、不发正文的客户端：第一次被读时通知测试，然后永远 Pending，
    /// 也不注册唤醒——正是"连接还在，正文不再前进"的形态。
    struct StalledBody {
        started: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl futures_util::Stream for StalledBody {
        type Item = std::result::Result<axum::body::Bytes, std::io::Error>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if let Some(started) = self.started.take() {
                let _ = started.send(());
            }
            Poll::Pending
        }
    }

    async fn enabled_gateway() -> (tempfile::TempDir, Store, CodexGateway, String) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        // 本组网络回归固定直连，避免读取真实 Windows 系统代理。
        store
            .set_proxy_settings(ProxySettingsInput {
                mode: ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Codex lock test model".into(),
                group_name: None,
                model_type: ModelType::OpenAi,
                model_family: Default::default(),
                base_url: "http://127.0.0.1:1".into(),
                use_full_url: true,
                api_key: "vendor-secret".into(),
                tooltip_data: "Codex lock test".into(),
                model_id: "vendor-model".into(),
                reasoning_effort: None,
                openai_endpoint: "/v1/responses".into(),
                openai_extra_params_enabled: false,
                openai_extra_params: serde_json::json!({}),
                custom_headers_enabled: false,
                custom_headers: serde_json::json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: serde_json::json!({}),
                context_window_tokens: Some(32_768),
                max_completion_tokens: Some(4_096),
                anthropic_max_tokens: None,
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        store
            .set_codex_settings(CodexSettings {
                enabled: true,
                port,
                home: directory.path().join("codex-home").display().to_string(),
                model_hashes: vec![model.model_hash.clone()],
                default_model_hash: Some(model.model_hash.clone()),
                mode: Default::default(),
            })
            .await
            .unwrap();
        let token = store.codex_token().await.unwrap();
        let gateway = CodexGateway::new(
            store.clone(),
            NetworkClients::new(store.clone()),
            RequirementsSource::unmanaged(),
        );
        (directory, store, gateway, token)
    }

    /// 准入段读客户端正文时不能握着全局配置锁：慢客户端卡住的是它自己的连接，不能
    /// 连带卡住配置操作与退出收回（`shutdown` 抢的就是同一把锁）。
    #[tokio::test]
    async fn a_stalled_request_body_does_not_hold_the_configuration_lock() {
        let (_directory, _store, gateway, token) = enabled_gateway().await;
        let (started, reading) = tokio::sync::oneshot::channel();
        let request = Request::post("/v1/responses")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from_stream(StalledBody {
                started: Some(started),
            }))
            .unwrap();
        let router = gateway.router();
        let stalled = tokio::spawn(async move {
            use tower::ServiceExt;
            router.oneshot(request).await
        });
        // 读到正文了才说明请求已经进入准入段：此刻配置操作必须还能拿到锁。
        reading.await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), gateway.start())
            .await
            .expect("配置操作被一个读不完正文的客户端挡在锁外")
            .unwrap();

        stalled.abort();
    }

    /// 只改模型显示名（slug 是 `model_hash`，改名不动它）也必须刷新已发布的目录，
    /// 否则 Codex 的模型列表里永远是旧名字。路由指纹只覆盖路由字段，看它会漏掉这次编辑，
    /// 所以要比较整份目录。
    #[tokio::test]
    async fn renaming_a_model_republishes_the_catalog() {
        let (directory, store, gateway, _token) = enabled_gateway().await;
        let mut settings = store.codex_settings().await.unwrap();
        settings.home = directory.path().join("home").display().to_string();
        std::fs::create_dir_all(&settings.home).unwrap();
        store.set_codex_settings(settings.clone()).await.unwrap();
        gateway.apply_with_force(false).await.unwrap();
        let home = std::path::PathBuf::from(&settings.home);
        let before = config::applied_catalog(&home, &RequirementsSource::unmanaged())
            .unwrap()
            .unwrap();

        let model = store
            .model(&settings.model_hashes[0])
            .await
            .unwrap()
            .unwrap();
        let renamed = store
            .update_model(
                &model.model_hash,
                &model.config_input("Renamed Model".into(), model.sort_order),
            )
            .await
            .unwrap();
        assert_eq!(renamed.model_hash, model.model_hash, "改名不动 slug");

        let catalog = gateway.catalog_bytes(&settings).await.unwrap();
        gateway
            .publish_current_catalog(&home, &settings, &catalog)
            .await
            .unwrap();

        let after = config::applied_catalog(&home, &RequirementsSource::unmanaged())
            .unwrap()
            .unwrap();
        assert_eq!(
            after["models"][0]["display_name"], "Renamed Model",
            "改名后目录没刷新"
        );
        assert_ne!(
            after["models"][0]["display_name"],
            before["models"][0]["display_name"]
        );
    }

    /// 界面模式由 Codex 自己管理，网关启动不能改写或回滚它。
    #[tokio::test]
    async fn start_preserves_the_client_display_mode() {
        let (directory, store, gateway, _token) = enabled_gateway().await;
        let mut settings = store.codex_settings().await.unwrap();
        settings.home = directory.path().join("home").display().to_string();
        std::fs::create_dir_all(&settings.home).unwrap();
        store.set_codex_settings(settings.clone()).await.unwrap();
        let config_path = std::path::Path::new(&settings.home).join("config.toml");
        std::fs::write(
            &config_path,
            "[desktop]\nconversationDetailMode = \"STEPS_COMMANDS\"\n",
        )
        .unwrap();
        gateway.apply_with_force(false).await.unwrap();
        // 旧版本留下的 marker 也不能触发任何界面模式回滚。
        std::fs::write(
            std::path::Path::new(&settings.home).join(".haxsd-byok-client-mode.json"),
            r#"{"active":true,"original":"STEPS_PROSE","remembered_prose":false}"#,
        )
        .unwrap();

        gateway.start().await.unwrap();

        let after = std::fs::read_to_string(config_path).unwrap();
        assert!(
            after.contains("conversationDetailMode = \"STEPS_COMMANDS\""),
            "gateway start changed the client display mode: {after}"
        );
    }

    /// 网关令牌在库里只生成一次：`store.codex_token()` 每次都要拿全局写锁，而校验只需要
    /// 读它，所以第一次取到之后常驻内存（`token()` 里那枚 `OnceCell`）。
    #[tokio::test]
    async fn the_gateway_token_is_read_from_the_store_once() {
        let (_directory, _store, gateway, token) = enabled_gateway().await;
        assert!(gateway.inner.token.get().is_none(), "还没用过就不该有缓存");

        assert_eq!(gateway.token().await.unwrap(), token);
        assert_eq!(
            gateway.inner.token.get().map(String::as_str),
            Some(token.as_str())
        );
        assert_eq!(gateway.token().await.unwrap(), token);
    }

    /// 对话失败只换协议外壳里的 message：稳定码 + 安全摘要 + 调用编号，上游正文不出现。
    #[tokio::test]
    async fn protocol_failures_report_a_stable_code_and_reference() {
        let error = Error::UpstreamRejected {
            label: "upstream HTTP".into(),
            status: 502,
            body: "gateway said no sk-codex-secret".into(),
            retry_after_secs: None,
        };
        let response = protocol_failure(StatusCode::BAD_GATEWAY, &error, Some("codex:call-1"));
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = value["error"]["message"].as_str().unwrap();
        assert!(message.contains("BYOK-UPSTREAM_HTTP"), "{message}");
        assert!(message.contains("codex:call-1"), "{message}");
        assert!(!message.contains("sk-codex-secret"), "{message}");
        assert!(!message.contains("gateway said no"), "{message}");
        assert_eq!(value["error"]["type"], "invalid_request_error");
    }

    #[tokio::test]
    async fn protocol_failure_with_meta_preserves_safe_codes_and_retry_after() {
        let error = Error::UpstreamRejected {
            label: "upstream HTTP".into(),
            status: 429,
            body: "raw upstream prose".into(),
            retry_after_secs: None,
        };
        let response = protocol_failure_with_meta(
            StatusCode::TOO_MANY_REQUESTS,
            &error,
            Some("codex:call-2"),
            Some("rate_limit_exceeded"),
            Some("rate_limit_error"),
            Some(12),
        );
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("12")
        );
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], "rate_limit_exceeded");
        assert_eq!(value["error"]["type"], "rate_limit_error");
        let message = value["error"]["message"].as_str().unwrap();
        assert!(!message.contains("raw upstream prose"), "{message}");

        // 含空格或特殊字符的不安全枚举值必须被过滤。
        let unsafe_response = protocol_failure_with_meta(
            StatusCode::BAD_REQUEST,
            &error,
            None,
            Some("bad code with spaces"),
            Some("bad-type!"),
            Some(9999),
        );
        assert!(unsafe_response.headers().get(header::RETRY_AFTER).is_none());
        let body = to_bytes(unsafe_response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(value["error"].get("code").is_none());
        assert_eq!(value["error"]["type"], "invalid_request_error");
    }
}
