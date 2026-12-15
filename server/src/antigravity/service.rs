//! Antigravity 集成生命周期：设置持久化、目录快照与 loopback 监听器的启停。

use std::{
    net::Ipv4Addr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use serde::Serialize;
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{network::NetworkClients, provider::Provider, store::Store, Error, Result};

use super::{
    gateway::AntigravityGateway,
    host,
    settings::AntigravitySettings,
    slots::{SlotAllocator, DEFAULT_SLOT_END, DEFAULT_SLOT_START},
    source::{AntigravityBinding, AntigravityCatalog},
};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityStatus {
    pub enabled: bool,
    pub port: u16,
    pub listening: bool,
    pub hub_running: bool,
    pub hub_connected: bool,
    pub last_hub_seen_at_ms: Option<i64>,
    pub error: Option<String>,
    pub hub_exe: Option<String>,
    pub models: Vec<AntigravityModelStatus>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityModelStatus {
    pub model_hash: String,
    pub display_name: String,
    pub enabled: bool,
    pub orchestrator: bool,
    pub executor: bool,
    pub has_context_window: bool,
}

#[derive(Clone)]
pub struct AntigravityService {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    provider: Arc<dyn Provider>,
    /// 上游转发跟随用户代理设置，与其它网关共用同一套客户端。
    clients: NetworkClients,
    /// 只有测试才会设：把上游指到假的本地地址，测试不走公网。
    #[cfg(test)]
    upstream_base: Option<String>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    last_error: Option<String>,
}

struct Running {
    port: u16,
    gateway: AntigravityGateway,
    cancellation: CancellationToken,
    task: JoinHandle<()>,
    alive: Arc<AtomicBool>,
}

impl AntigravityService {
    pub fn new(store: Store, provider: Arc<dyn Provider>, clients: NetworkClients) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                provider,
                clients,
                #[cfg(test)]
                upstream_base: None,
                state: Mutex::new(State::default()),
            }),
        }
    }

    /// 启动时按已保存的设置决定是否监听；默认关闭，不产生任何副作用。
    pub async fn start_from_store(&self) -> Result<()> {
        let settings = self.inner.store.antigravity_settings().await?;
        if !settings.enabled {
            return Ok(());
        }
        let catalog = self.catalog(&settings).await?;
        let mut state = self.inner.state.lock().await;
        if state
            .running
            .as_ref()
            .is_some_and(|running| running.alive.load(Ordering::Acquire))
        {
            return Ok(());
        }
        match self.start_running(&settings, catalog).await {
            Ok(running) => {
                state.running = Some(running);
                state.last_error = None;
                Ok(())
            }
            Err(error) => {
                state.last_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// 保存设置并让监听器与之对齐。任何一步失败都保持旧运行态不变。
    pub async fn update(&self, settings: AntigravitySettings) -> Result<AntigravityStatus> {
        let settings = settings.normalized();
        settings.validate()?;
        // 先拿锁再读库：否则两次并发 update 可能各自拿到旧运行态，换出两个监听器。
        let mut state = self.inner.state.lock().await;
        let catalog = if settings.enabled {
            Some(self.catalog(&settings).await?)
        } else {
            None
        };

        if let Some(catalog) = catalog {
            if state.running.as_ref().is_some_and(|running| {
                running.alive.load(Ordering::Acquire) && running.port == settings.port
            }) {
                // 同端口：先落库，成功后再换内存目录；写库失败时旧目录与旧设置都还在。
                self.inner.store.set_antigravity_settings(&settings).await?;
                if let Some(running) = &state.running {
                    running.gateway.set_catalog(catalog);
                }
                state.last_error = None;
                drop(state);
                return self.status().await;
            }

            // 换端口/新启动：新监听器成功、设置落库成功之后才替换旧监听器。
            let running = match self.start_running(&settings, catalog).await {
                Ok(running) => running,
                Err(error) => {
                    state.last_error = Some(error.to_string());
                    return Err(error);
                }
            };
            if let Err(error) = self.inner.store.set_antigravity_settings(&settings).await {
                stop_running(running).await;
                state.last_error = Some(error.to_string());
                return Err(error);
            }
            if let Some(previous) = state.running.replace(running) {
                stop_running(previous).await;
            }
            state.last_error = None;
        } else {
            // 停用：先落库，成功后再停监听器；写库失败时保持原运行态。
            self.inner.store.set_antigravity_settings(&settings).await?;
            if let Some(running) = state.running.take() {
                stop_running(running).await;
            }
            state.last_error = None;
        }

        drop(state);
        self.status().await
    }

    pub async fn status(&self) -> Result<AntigravityStatus> {
        let settings = self.inner.store.antigravity_settings().await?;
        let models = self.inner.store.model_status_summaries().await?;
        let hub_exe = host::detect_install()
            .hub_exe
            .map(|path| path.display().to_string());
        let hub_running = tokio::task::spawn_blocking(host::detect_running_hub)
            .await
            .unwrap_or(false);
        let state = self.inner.state.lock().await;
        if !hub_running {
            if let Some(running) = state
                .running
                .as_ref()
                .filter(|running| running.alive.load(Ordering::Acquire))
            {
                running.gateway.clear_hub_seen();
            }
        }
        Ok(build_status(
            &settings,
            &models,
            &state,
            hub_exe,
            hub_running,
        ))
    }

    /// 用带网关环境变量的新进程启动 Hub；当 `force_restart` 为真时先强制结束旧实例再重启。
    ///
    /// 不写用户配置；Hub 已有实例时新进程会唤醒旧实例并立即以 exit 0 退出，因此提前给出可操作提示。
    pub async fn launch_hub(&self, force_restart: bool) -> Result<()> {
        let hub_running = tokio::task::spawn_blocking(host::detect_running_hub)
            .await
            .unwrap_or(false);
        let (port, gateway, connected) = {
            let state = self.inner.state.lock().await;
            let Some(running) = state
                .running
                .as_ref()
                .filter(|running| running.alive.load(Ordering::Acquire))
            else {
                return Err(Error::Config(
                    "enable the Antigravity gateway before launching Hub".into(),
                ));
            };
            if !hub_running {
                running.gateway.clear_hub_seen();
            }
            (
                running.port,
                running.gateway.clone(),
                hub_running && running.gateway.last_hub_seen_ms().is_some(),
            )
        };
        if hub_running {
            if connected && !force_restart {
                // Hub 已经连到当前网关：热改模型目录无需再次拉起单实例子进程。
                return Ok(());
            }
            if !force_restart {
                return Err(Error::Config(
                    "Antigravity Hub is already running; quit it completely before launching with the gateway"
                        .into(),
                ));
            }
            host::force_stop_hub().await?;
            gateway.clear_hub_seen();
        }
        let Some(exe) = host::detect_install().hub_exe else {
            return Err(Error::Config(
                "Antigravity Hub was not found; install it or launch it manually with CLOUD_CODE_URL"
                    .into(),
            ));
        };
        let endpoint = format!("http://127.0.0.1:{port}");
        let mut child = host::hub_command(&exe, &endpoint)
            .spawn()
            .map_err(|error| Error::Config(format!("cannot launch Antigravity Hub: {error}")))?;
        // spawn 成功不等于 Hub 真的活着：Electron 单实例唤醒旧进程后会以 0 退出，
        // 或继承 ELECTRON_RUN_AS_NODE 后立刻退出。短窗观察并在失败时明确反馈。
        for _ in 0..20 {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        return Err(Error::Config(
                            "Antigravity Hub is already running; quit it completely before launching with the gateway"
                                .into(),
                        ));
                    }
                    return Err(Error::Config(format!(
                        "Antigravity Hub exited immediately after launch ({status})"
                    )));
                }
                Ok(None) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                Err(error) => {
                    return Err(Error::Config(format!(
                        "cannot watch Antigravity Hub: {error}"
                    )))
                }
            }
        }
        Ok(())
    }

    /// 模型库增删改后刷新运行中网关的目录快照。
    ///
    /// 目录构建失败时必须清掉网关里的旧目录：留着过期模型会让客户端继续调用
    /// 已经不存在的绑定，错误反而更难定位。
    pub async fn refresh_catalog(&self) -> Result<()> {
        let mut state = self.inner.state.lock().await;
        let settings = self.inner.store.antigravity_settings().await?;
        if !settings.enabled {
            return Ok(());
        }
        let catalog = match self.catalog(&settings).await {
            Ok(catalog) => catalog,
            Err(error) => {
                // 只有“绑定/模型为空”这类配置错误才代表目录确实不该再服务。
                // 瞬时读库失败若也清空目录，网关会停掉全部宿主模型直到下一次
                // 模型 CRUD 才恢复；这时保留旧目录、只报错更安全。
                if matches!(error, Error::Config(_)) {
                    if let Some(running) = state
                        .running
                        .as_ref()
                        .filter(|running| running.alive.load(Ordering::Acquire))
                    {
                        running.gateway.set_catalog(AntigravityCatalog::default());
                    }
                }
                state.last_error = Some(error.to_string());
                return Err(error);
            }
        };
        if let Some(running) = state
            .running
            .as_ref()
            .filter(|running| running.alive.load(Ordering::Acquire))
        {
            running.gateway.set_catalog(catalog);
            state.last_error = None;
        }
        Ok(())
    }

    pub async fn stop(&self) {
        let mut state = self.inner.state.lock().await;
        if let Some(running) = state.running.take() {
            stop_running(running).await;
        }
    }

    async fn catalog(&self, settings: &AntigravitySettings) -> Result<AntigravityCatalog> {
        let models = self.inner.store.models().await?;
        let mut bindings = Vec::with_capacity(settings.bindings.len());
        for binding in &settings.bindings {
            if models
                .iter()
                .any(|model| model.model_hash == binding.model_hash)
            {
                bindings.push(binding.clone());
            } else {
                tracing::warn!(
                    model_hash = %binding.model_hash,
                    "ignoring an Antigravity binding that references a deleted model"
                );
            }
        }
        if !settings.bindings.is_empty() && bindings.is_empty() {
            return Err(Error::Config(
                "all Antigravity bindings reference deleted models; re-apply the plugin".into(),
            ));
        }
        let catalog = AntigravityCatalog::from_configs(&models, &bindings);
        if catalog.models.is_empty() {
            let missing_window: Vec<String> = models
                .iter()
                .filter(|model| {
                    let role_ready = if bindings.is_empty() {
                        true
                    } else {
                        bindings.iter().any(|binding| {
                            binding.model_hash == model.model_hash
                                && binding.enabled
                                && (binding.orchestrator || binding.executor)
                        })
                    };
                    role_ready && !super::source::has_valid_context_window(model)
                })
                .map(|model| {
                    let name = model.display_name.trim();
                    if name.is_empty() {
                        model.model_id.clone()
                    } else {
                        name.to_owned()
                    }
                })
                .collect();
            if !missing_window.is_empty() {
                return Err(Error::Config(format!(
                    "Antigravity models require a configured context window ({}..={} tokens): {}",
                    super::model::MIN_CONTEXT_WINDOW_TOKENS,
                    super::model::MAX_CONTEXT_WINDOW_TOKENS,
                    missing_window.join(", "),
                )));
            }
            return Err(Error::Config(
                "Antigravity gateway needs at least one model; add a model or select a binding"
                    .into(),
            ));
        }
        Ok(catalog)
    }

    async fn start_running(
        &self,
        settings: &AntigravitySettings,
        catalog: AntigravityCatalog,
    ) -> Result<Running> {
        let saved_slots = self
            .inner
            .store
            .antigravity_slot_assignments()
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "failed to load Antigravity slot assignments");
                Default::default()
            });
        let slots =
            SlotAllocator::from_assignments(DEFAULT_SLOT_START, DEFAULT_SLOT_END, saved_slots);
        #[cfg(test)]
        let gateway = match self.inner.upstream_base.as_deref() {
            Some(base) => AntigravityGateway::for_test_with_store(
                catalog,
                self.inner.clients.clone(),
                self.inner.store.clone(),
                slots,
                base,
            ),
            None => AntigravityGateway::new_with_store(
                catalog,
                self.inner.clients.clone(),
                self.inner.store.clone(),
                slots,
            ),
        };
        #[cfg(not(test))]
        let gateway = AntigravityGateway::new_with_store(
            catalog,
            self.inner.clients.clone(),
            self.inner.store.clone(),
            slots,
        );
        let gateway = gateway.with_provider(self.inner.provider.clone());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, settings.port))
            .await
            .map_err(|error| {
                Error::Config(format!(
                    "Antigravity gateway cannot listen on 127.0.0.1:{}: {error}",
                    settings.port
                ))
            })?;
        let port = listener.local_addr()?.port();
        let cancellation = CancellationToken::new();
        let alive = Arc::new(AtomicBool::new(true));
        let task_alive = alive.clone();
        let task_cancel = cancellation.clone();
        let task_gateway = gateway.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = task_gateway.serve_on(listener, task_cancel).await {
                tracing::error!(%error, "Antigravity gateway stopped");
            }
            task_alive.store(false, Ordering::Release);
        });
        Ok(Running {
            port,
            gateway,
            cancellation,
            task,
            alive,
        })
    }
}

// 先打标记再取消：取消后 serve 循环退出，监控会立刻看到 alive=false。
// 用 async fn 而不是返回 impl Future，避免调用点重复写 .await 的样板。
async fn stop_running(running: Running) {
    running.alive.store(false, Ordering::Release);
    running.cancellation.cancel();
    let mut task = running.task;
    // 先给在途请求一个收尾窗口；超时再强制中止，避免端口被占着不放。
    if tokio::time::timeout(std::time::Duration::from_secs(2), &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
}

fn build_status(
    settings: &AntigravitySettings,
    models: &[crate::store::ModelStatusSummary],
    state: &State,
    hub_exe: Option<String>,
    hub_running: bool,
) -> AntigravityStatus {
    let listening = state
        .running
        .as_ref()
        .is_some_and(|running| running.alive.load(Ordering::Acquire));
    let port = state
        .running
        .as_ref()
        .filter(|_| listening)
        .map(|running| running.port)
        .unwrap_or(settings.port);
    let last_hub_seen_at_ms = state
        .running
        .as_ref()
        .filter(|_| listening)
        .and_then(|running| running.gateway.last_hub_seen_ms());
    let hub_connected = listening && hub_running && last_hub_seen_at_ms.is_some();
    let binding_for = |hash: &str| -> Option<&AntigravityBinding> {
        if settings.bindings.is_empty() {
            None
        } else {
            settings
                .bindings
                .iter()
                .find(|binding| binding.model_hash == hash)
        }
    };
    let default_allowed = settings.bindings.is_empty();
    let model_status = models
        .iter()
        .map(|model| {
            let binding = binding_for(&model.model_hash);
            AntigravityModelStatus {
                model_hash: model.model_hash.clone(),
                display_name: model.display_name.clone(),
                enabled: binding
                    .map(|binding| binding.enabled)
                    .unwrap_or(default_allowed),
                orchestrator: binding
                    .map(|binding| binding.orchestrator)
                    .unwrap_or(default_allowed),
                executor: binding
                    .map(|binding| binding.executor)
                    .unwrap_or(default_allowed),
                has_context_window: super::source::has_valid_context_window_tokens(
                    model.context_window_tokens,
                ),
            }
        })
        .collect();
    AntigravityStatus {
        enabled: settings.enabled,
        port,
        listening,
        hub_running,
        hub_connected,
        last_hub_seen_at_ms,
        error: state.last_error.clone(),
        hub_exe,
        models: model_status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity::source::test_config;
    use crate::model::ModelInvocation;
    use crate::provider::{ModelEvent, ProviderStream};
    use tokio_util::sync::CancellationToken;

    struct FakeProvider;

    impl Provider for FakeProvider {
        fn stream(
            &self,
            _invocation: ModelInvocation,
            _cancellation: CancellationToken,
        ) -> ProviderStream {
            Box::pin(futures_util::stream::empty::<Result<ModelEvent>>())
        }
    }

    async fn test_store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        (directory, store)
    }

    async fn free_port() -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        listener.local_addr().unwrap().port()
    }

    fn service(store: Store) -> AntigravityService {
        let clients = NetworkClients::new(store.clone());
        AntigravityService {
            inner: Arc::new(Inner {
                store,
                provider: Arc::new(FakeProvider),
                clients,
                // 上游指向不可达的本地端口：测试要的是离线降级，不打公网。
                upstream_base: Some("http://127.0.0.1:1".into()),
                state: Mutex::new(State::default()),
            }),
        }
    }

    #[tokio::test]
    async fn starts_and_stops_with_the_saved_settings() {
        let (_directory, store) = test_store().await;
        let config = test_config("ignored", "Model A");
        store
            .create_model(&config.config_input("Model A".into(), 0))
            .await
            .unwrap();
        let model_hash = store.models().await.unwrap()[0].model_hash.clone();
        let port = free_port().await;

        let upstream_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        tokio::spawn(async move {
            use axum::response::IntoResponse;

            let router =
                axum::Router::new().fallback(|request: axum::extract::Request| async move {
                    match request.uri().path() {
                        "/v1internal:fetchAvailableModels" => axum::Json(serde_json::json!({
                            "models": {
                                "gemini-native": {
                                    "model": "MODEL_PLACEHOLDER_M10",
                                    "displayName": "Gemini Native"
                                }
                            },
                            "groupedModels": {},
                        }))
                        .into_response(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                });
            let _ = axum::serve(upstream_listener, router).await;
        });

        let service = AntigravityService {
            inner: Arc::new(Inner {
                store: store.clone(),
                provider: Arc::new(FakeProvider),
                clients: NetworkClients::new(store),
                upstream_base: Some(format!("http://{upstream_addr}")),
                state: Mutex::new(State::default()),
            }),
        };

        let status = service
            .update(AntigravitySettings {
                enabled: true,
                port,
                bindings: vec![AntigravityBinding::both(model_hash.clone())],
            })
            .await
            .unwrap();
        assert!(status.listening);
        assert_eq!(status.models.len(), 1);
        assert!(status.models[0].enabled);

        let health = reqwest::get(format!("http://127.0.0.1:{port}/healthz"))
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);

        let catalog: serde_json::Value = reqwest::Client::new()
            .post(format!(
                "http://127.0.0.1:{port}/v1internal:fetchAvailableModels"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            catalog["models"].get("gemini-native").is_some(),
            "原生目录条目必须保留: {catalog}"
        );
        assert!(
            catalog["models"]
                .get(format!("haxsd/{model_hash}"))
                .is_some()
                || catalog["models"]
                    .get(format!("haxsd/{model_hash}-high"))
                    .is_some()
        );

        let status = service
            .update(AntigravitySettings {
                enabled: false,
                port,
                bindings: Vec::new(),
            })
            .await
            .unwrap();
        assert!(!status.listening);

        let mut released = false;
        for _ in 0..50 {
            if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.is_ok() {
                released = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(released, "关闭设置后端口应释放");
    }

    #[tokio::test]
    async fn rejects_unknown_bindings_and_busy_ports() {
        let (_directory, store) = test_store().await;
        store
            .create_model(&test_config("ignored", "Model A").config_input("Model A".into(), 0))
            .await
            .unwrap();
        let valid_hash = store.models().await.unwrap()[0].model_hash.clone();
        let service = service(store);
        let port = free_port().await;

        // 部分绑定失效：过滤掉失效项继续启动，而不是整个网关静默不启动。
        let status = service
            .update(AntigravitySettings {
                enabled: true,
                port,
                bindings: vec![
                    AntigravityBinding::both(valid_hash),
                    AntigravityBinding::both("missing"),
                ],
            })
            .await
            .unwrap();
        assert!(status.listening);
        assert_eq!(status.models.len(), 1);

        // 全部绑定失效：给出可操作的错误，而不是模糊的 unknown model。
        let error = service
            .update(AntigravitySettings {
                enabled: true,
                port,
                bindings: vec![AntigravityBinding::both("missing")],
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("all Antigravity bindings"));

        service.stop().await;
        let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let error = service
            .update(AntigravitySettings {
                enabled: true,
                port: occupied_port,
                bindings: Vec::new(),
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cannot listen"));
        assert!(!service.status().await.unwrap().listening);
    }

    /// 显式绑定列表就是“用户选中的模型”；后加进模型库的模型默认不参与，
    /// 否则新模型会悄悄出现在 Antigravity 的模型列表里。
    #[tokio::test]
    async fn models_outside_the_explicit_bindings_report_disabled() {
        let (_directory, store) = test_store().await;
        store
            .create_model(&test_config("one", "Model A").config_input("Model A".into(), 0))
            .await
            .unwrap();
        let first = store.models().await.unwrap()[0].model_hash.clone();
        store
            .create_model(&test_config("two", "Model B").config_input("Model B".into(), 1))
            .await
            .unwrap();

        let status = service(store)
            .update(AntigravitySettings {
                enabled: true,
                port: free_port().await,
                bindings: vec![AntigravityBinding::both(first.clone())],
            })
            .await
            .unwrap();

        let bound = status
            .models
            .iter()
            .find(|model| model.model_hash == first)
            .expect("bound model is listed");
        assert!(bound.enabled && bound.orchestrator && bound.executor);
        let unbound = status
            .models
            .iter()
            .find(|model| model.model_hash != first)
            .expect("unbound model is still listed");
        assert!(
            !unbound.enabled && !unbound.orchestrator && !unbound.executor,
            "显式绑定之外的模型必须默认关闭"
        );
    }

    /// 模型库删干净后目录构建失败：运行中的网关必须丢掉过期目录并留下错误，
    /// 否则客户端还会继续调用已经不存在的模型。
    #[tokio::test]
    async fn a_failed_catalog_refresh_clears_the_running_gateway() {
        let (_directory, store) = test_store().await;
        store
            .create_model(&test_config("abc", "Model A").config_input("Model A".into(), 0))
            .await
            .unwrap();
        let model_hash = store.models().await.unwrap()[0].model_hash.clone();
        let service = service(store.clone());
        let status = service
            .update(AntigravitySettings {
                enabled: true,
                port: free_port().await,
                bindings: vec![AntigravityBinding::both(model_hash.clone())],
            })
            .await
            .unwrap();
        assert!(!status.models.is_empty());

        store.delete_model(&model_hash).await.unwrap();

        let error = service.refresh_catalog().await.unwrap_err();
        assert!(
            error.to_string().contains("deleted models"),
            "unexpected error: {error}"
        );
        // 运行中的监听器还在，只是目录被清空并记录了原因。
        let state = service.inner.state.lock().await;
        let running = state.running.as_ref().expect("gateway keeps running");
        assert!(running.gateway.catalog().models.is_empty());
        assert!(state.last_error.is_some());
        drop(state);
        service.stop().await;
    }

    #[tokio::test]
    async fn status_reports_missing_context_window_and_update_explains_it() {
        let (_directory, store) = test_store().await;
        let mut config = test_config("ignored", "gpt-6.2-astra");
        config.context_window_tokens = None;
        store
            .create_model(&config.config_input("gpt-6.2-astra".into(), 0))
            .await
            .unwrap();
        let model_hash = store.models().await.unwrap()[0].model_hash.clone();
        let service = service(store);

        let status = service.status().await.unwrap();
        assert_eq!(status.models.len(), 1);
        assert!(!status.models[0].has_context_window);

        let error = service
            .update(AntigravitySettings {
                enabled: true,
                port: free_port().await,
                bindings: vec![AntigravityBinding::both(model_hash)],
            })
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("Antigravity models require a configured context window"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("gpt-6.2-astra"),
            "missing model name should be included: {message}"
        );
    }

    #[tokio::test]
    async fn partial_missing_context_window_exposes_valid_models() {
        let (_directory, store) = test_store().await;
        let mut invalid = test_config("invalid", "No Window");
        invalid.context_window_tokens = None;
        store
            .create_model(&invalid.config_input("No Window".into(), 0))
            .await
            .unwrap();
        store
            .create_model(
                &test_config("valid", "With Window").config_input("With Window".into(), 1),
            )
            .await
            .unwrap();
        let saved = store.models().await.unwrap();
        let bindings = saved
            .iter()
            .map(|model| AntigravityBinding::both(model.model_hash.clone()))
            .collect();
        let service = service(store);
        let port = free_port().await;

        let status = service
            .update(AntigravitySettings {
                enabled: true,
                port,
                bindings,
            })
            .await
            .unwrap();
        assert!(status.listening);
        let invalid_status = status
            .models
            .iter()
            .find(|model| model.display_name == "No Window")
            .unwrap();
        let valid_status = status
            .models
            .iter()
            .find(|model| model.display_name == "With Window")
            .unwrap();
        assert!(!invalid_status.has_context_window);
        assert!(valid_status.has_context_window);

        let state = service.inner.state.lock().await;
        let running = state.running.as_ref().expect("gateway running");
        assert_eq!(running.gateway.catalog().models.len(), 1);
        assert_eq!(
            running.gateway.catalog().models[0].display_name,
            "With Window"
        );
        drop(state);
        service.stop().await;
    }

    #[tokio::test]
    async fn build_status_requires_hub_running_for_hub_connected() {
        let (_directory, store) = test_store().await;
        store
            .create_model(&test_config("m", "Model").config_input("Model".into(), 0))
            .await
            .unwrap();
        let saved = store.models().await.unwrap();
        let bindings = vec![AntigravityBinding::both(saved[0].model_hash.clone())];
        let service = service(store);
        let port = free_port().await;

        let _ = service
            .update(AntigravitySettings {
                enabled: true,
                port,
                bindings: bindings.clone(),
            })
            .await
            .unwrap();

        let state = service.inner.state.lock().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .post(format!(
                "http://127.0.0.1:{port}/v1beta/models/{}:countTokens",
                saved[0].model_hash
            ))
            .json(&serde_json::json!({"contents":[{"parts":[{"text":"hi"}]}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let running_status = build_status(
            &AntigravitySettings {
                enabled: true,
                port,
                bindings: bindings.clone(),
            },
            &[],
            &state,
            None,
            true,
        );
        assert!(running_status.hub_connected);

        let stopped_status = build_status(
            &AntigravitySettings {
                enabled: true,
                port,
                bindings,
            },
            &[],
            &state,
            None,
            false,
        );
        assert!(!stopped_status.hub_connected);
        drop(state);
        service.stop().await;
    }
}
