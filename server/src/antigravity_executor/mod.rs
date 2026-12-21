//! Antigravity Orchestrator++（Executor-Only）内置功能扩展后端服务。

pub mod catalog;
pub mod cleanup;
pub mod gateway;
pub mod host;
pub mod replay_cache;
pub mod security;
pub mod upstream;
pub mod wire;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use self::catalog::{catalog_model_key, ExecutorCatalogModel};
use self::cleanup::cleanup_custom_executor_settings_if_managed;
use self::gateway::{ExecutorGateway, GatewayMetrics};
use self::replay_cache::ReplayCache;
use crate::model::{ModelConfig, ModelType};
use crate::network::NetworkClients;
use crate::plugin::{PluginModelDescriptor, PluginRegistry, ADAPTER_ID_PREFIX};
use crate::provider::Provider;
use crate::store::Store;
use crate::Error;

pub const DEFAULT_PORT: u16 = 43122;
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
const ANTHROPIC_DEFAULT_CONTEXT_WINDOW: u64 = 200_000;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct AntigravityExecutorSettings {
    pub enabled: bool,
    pub port: u16,
    pub model_id: String,
}

impl Default for AntigravityExecutorSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
            model_id: String::new(),
        }
    }
}

impl AntigravityExecutorSettings {
    pub fn validate(&self) -> crate::Result<()> {
        if self.port < 1024 {
            return Err(Error::Config(
                "local gateway port must be between 1024 and 65535".into(),
            ));
        }
        if self.enabled && self.model_id.trim().is_empty() {
            return Err(Error::Config(
                "select an executor model before enabling Orchestrator++".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ExecutorRuntimeConfig {
    pub enabled: bool,
    pub model_id: String,
    pub catalog: ExecutorCatalogModel,
}

impl ExecutorRuntimeConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            model_id: String::new(),
            catalog: ExecutorCatalogModel::default(),
        }
    }
}

impl Default for ExecutorRuntimeConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AntigravityExecutorStatus {
    pub enabled: bool,
    pub listening: bool,
    pub port: u16,
    pub endpoint: Option<String>,
    pub model_id: String,
    pub model_display_name: Option<String>,
    pub catalog_model_key: Option<String>,
    pub hub_installed: bool,
    pub hub_path: Option<String>,
    pub hub_running: bool,
    pub has_residual_config: bool,
    pub catalog_fetches: u64,
    pub experiments_fetches: u64,
    pub executor_requests: u64,
    pub last_error: Option<String>,
}

struct ServerHandle {
    port: u16,
    shutdown: Option<oneshot::Sender<()>>,
    join: JoinHandle<()>,
}

impl ServerHandle {
    async fn shutdown_graceful(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let mut join = self.join;
        if tokio::time::timeout(Duration::from_secs(2), &mut join)
            .await
            .is_err()
        {
            join.abort();
        }
    }
}

struct ExecutorInner {
    store: Store,
    plugins: PluginRegistry,
    provider: Arc<dyn Provider>,
    clients: NetworkClients,
    config: Arc<RwLock<ExecutorRuntimeConfig>>,
    handle: Mutex<Option<ServerHandle>>,
    metrics: Arc<GatewayMetrics>,
    replay_cache: Arc<ReplayCache>,
    last_error: RwLock<Option<String>>,
    op_lock: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct AntigravityExecutorService {
    inner: Arc<ExecutorInner>,
}

impl AntigravityExecutorService {
    pub fn new(
        store: Store,
        plugins: PluginRegistry,
        provider: Arc<dyn Provider>,
        clients: NetworkClients,
    ) -> Self {
        Self {
            inner: Arc::new(ExecutorInner {
                store,
                plugins,
                provider,
                clients,
                config: Arc::new(RwLock::new(ExecutorRuntimeConfig::disabled())),
                handle: Mutex::new(None),
                metrics: Arc::new(GatewayMetrics::default()),
                replay_cache: Arc::new(ReplayCache::new()),
                last_error: RwLock::new(None),
                op_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub fn store(&self) -> &Store {
        &self.inner.store
    }

    pub fn listening_port(&self) -> Option<u16> {
        self.inner.handle.lock().as_ref().map(|handle| handle.port)
    }

    pub fn is_running(&self) -> bool {
        self.inner.handle.lock().is_some()
    }

    pub async fn settings(&self) -> crate::Result<AntigravityExecutorSettings> {
        self.inner.store.antigravity_executor_settings().await
    }

    pub async fn start(&self) -> crate::Result<()> {
        let _guard = self.inner.op_lock.lock().await;
        let settings = self.inner.store.antigravity_executor_settings().await?;
        if !settings.enabled {
            *self.inner.config.write() = ExecutorRuntimeConfig::disabled();
            return Ok(());
        }
        let runtime_cfg = match self.resolve_runtime_config(&settings).await {
            Ok(config) => config,
            Err(error) => {
                *self.inner.last_error.write() = Some(error.to_string());
                return Err(error);
            }
        };
        let listener =
            match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, settings.port))).await {
                Ok(listener) => listener,
                Err(error) => {
                    *self.inner.last_error.write() = Some(error.to_string());
                    return Err(Error::Io(error));
                }
            };
        *self.inner.config.write() = runtime_cfg;
        self.spawn_listener_locked(listener);
        *self.inner.last_error.write() = None;
        Ok(())
    }

    pub async fn save_and_apply(
        &self,
        settings: AntigravityExecutorSettings,
        restart_hub: bool,
    ) -> crate::Result<AntigravityExecutorStatus> {
        let _guard = self.inner.op_lock.lock().await;
        let mut settings = settings;
        settings.model_id = settings.model_id.trim().to_string();
        settings.validate()?;

        if settings.enabled {
            let runtime_cfg = self.resolve_runtime_config(&settings).await?;
            let active_port = self.listening_port();
            if active_port != Some(settings.port) {
                self.stop_listener_locked().await;
                let listener =
                    match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, settings.port)))
                        .await
                    {
                        Ok(listener) => listener,
                        Err(error) => {
                            *self.inner.config.write() = ExecutorRuntimeConfig::disabled();
                            *self.inner.last_error.write() = Some(error.to_string());
                            return Err(Error::Io(error));
                        }
                    };
                *self.inner.config.write() = runtime_cfg;
                self.spawn_listener_locked(listener);
            } else {
                *self.inner.config.write() = runtime_cfg;
            }
            if let Err(error) = self
                .inner
                .store
                .set_antigravity_executor_settings(settings.clone())
                .await
            {
                self.stop_listener_locked().await;
                *self.inner.config.write() = ExecutorRuntimeConfig::disabled();
                *self.inner.last_error.write() = Some(error.to_string());
                return Err(error);
            }
            *self.inner.last_error.write() = None;
            if restart_hub && !crate::config::isolated_data_dir_mode() {
                let port = self.listening_port().unwrap_or(settings.port);
                let endpoint = format!("http://127.0.0.1:{port}");
                if let Err(error) = host::launch_hub(Some(&endpoint), true).await {
                    *self.inner.last_error.write() = Some(error.to_string());
                    return Err(error);
                }
            }
            return Ok(self.status().await);
        }

        // 从启用切到关闭：若请求重启 Hub 且 Hub 在运行，先停 Hub → 停网关 → 清理残留 → 写库 → 直连重启，杜绝回写复活
        let can_manage_host = !crate::config::isolated_data_dir_mode();
        if restart_hub && can_manage_host {
            if let Err(error) = host::force_stop_hub().await {
                tracing::warn!(%error, "failed to stop Antigravity Hub before disabling executor gateway");
            }
        }
        self.stop_listener_locked().await;
        *self.inner.config.write() = ExecutorRuntimeConfig::disabled();
        if let Err(error) = cleanup_custom_executor_settings_if_managed() {
            tracing::warn!(%error, "failed to cleanup residual Antigravity executor config on disable");
        }
        self.inner
            .store
            .set_antigravity_executor_settings(settings)
            .await?;
        self.inner.metrics.reset();
        *self.inner.last_error.write() = None;
        if restart_hub && can_manage_host {
            host::launch_hub(None, false).await?;
        }
        Ok(self.status().await)
    }

    pub async fn launch_hub(
        &self,
        restart: bool,
        direct: bool,
    ) -> crate::Result<AntigravityExecutorStatus> {
        let _guard = self.inner.op_lock.lock().await;
        if crate::config::isolated_data_dir_mode() {
            return Err(Error::Config(
                "Antigravity Hub control is disabled with an isolated data directory".into(),
            ));
        }
        let settings = self.inner.store.antigravity_executor_settings().await?;
        if direct || !settings.enabled {
            host::launch_hub(None, restart).await?;
            return Ok(self.status().await);
        }
        let Some(port) = self.listening_port() else {
            return Err(Error::Config(
                "local executor gateway is not running; start and save Orchestrator++ first".into(),
            ));
        };
        let endpoint = format!("http://127.0.0.1:{port}");
        host::launch_hub(Some(&endpoint), restart).await?;
        Ok(self.status().await)
    }

    pub async fn cleanup_residual(&self) -> crate::Result<AntigravityExecutorStatus> {
        let _guard = self.inner.op_lock.lock().await;
        cleanup_custom_executor_settings_if_managed()?;
        Ok(self.status().await)
    }

    pub async fn shutdown(&self) -> crate::Result<()> {
        let _guard = self.inner.op_lock.lock().await;
        self.stop_listener_locked().await;
        if let Err(error) = cleanup_custom_executor_settings_if_managed() {
            tracing::warn!(%error, "failed to cleanup residual Antigravity executor config during shutdown");
            return Err(Error::Io(error));
        }
        Ok(())
    }

    pub async fn status(&self) -> AntigravityExecutorStatus {
        let settings = self
            .inner
            .store
            .antigravity_executor_settings()
            .await
            .unwrap_or_default();
        let (active_port, runtime_cfg) = {
            let handle = self.inner.handle.lock();
            (
                handle.as_ref().map(|entry| entry.port),
                self.inner.config.read().clone(),
            )
        };
        let listening = active_port.is_some();
        let port = active_port.unwrap_or(settings.port);
        let endpoint = listening.then(|| format!("http://127.0.0.1:{port}"));

        let (model_id, model_display_name, catalog_key) = if runtime_cfg.enabled {
            let key = (!runtime_cfg.model_id.trim().is_empty())
                .then(|| catalog_model_key(&runtime_cfg.catalog));
            let display = (!runtime_cfg.catalog.display_name.trim().is_empty())
                .then(|| runtime_cfg.catalog.display_name.clone());
            (runtime_cfg.model_id.clone(), display, key)
        } else if !settings.model_id.trim().is_empty() {
            let catalog = self.resolve_catalog(&settings.model_id).await.ok();
            let display = catalog
                .as_ref()
                .map(|entry| entry.display_name.clone())
                .filter(|name| !name.trim().is_empty());
            let key = catalog.as_ref().map(catalog_model_key);
            (settings.model_id.clone(), display, key)
        } else {
            (String::new(), None, None)
        };

        let check_residual = !settings.enabled && !crate::config::isolated_data_dir_mode();
        let host_info = tokio::task::spawn_blocking(move || {
            let install = host::detect_install();
            let hub_running = host::detect_running_hub();
            let has_residual = check_residual && cleanup::has_residual_executor_config();
            (install.hub_exe, hub_running, has_residual)
        })
        .await
        .unwrap_or((None, false, false));
        let (hub_exe, hub_running, has_residual_config) = host_info;

        let (catalog_fetches, experiments_fetches, executor_requests) =
            self.inner.metrics.snapshot();
        let last_error = self
            .inner
            .last_error
            .read()
            .clone()
            .or_else(|| self.inner.metrics.last_error());

        AntigravityExecutorStatus {
            enabled: settings.enabled,
            listening,
            port,
            endpoint,
            model_id,
            model_display_name,
            catalog_model_key: catalog_key,
            hub_installed: hub_exe.is_some(),
            hub_path: hub_exe.map(|path| path.display().to_string()),
            hub_running,
            has_residual_config,
            catalog_fetches,
            experiments_fetches,
            executor_requests,
            last_error,
        }
    }

    async fn resolve_runtime_config(
        &self,
        settings: &AntigravityExecutorSettings,
    ) -> crate::Result<ExecutorRuntimeConfig> {
        let model_id = settings.model_id.trim();
        if model_id.is_empty() {
            return Err(Error::Config("executor model ID cannot be empty".into()));
        }
        let catalog = self.resolve_catalog(model_id).await?;
        Ok(ExecutorRuntimeConfig {
            enabled: true,
            model_id: model_id.to_string(),
            catalog,
        })
    }

    async fn resolve_catalog(&self, model_id: &str) -> crate::Result<ExecutorCatalogModel> {
        resolve_catalog_from(&self.inner.store, &self.inner.plugins, model_id).await
    }

    fn spawn_listener_locked(&self, listener: TcpListener) {
        let bound_port = listener
            .local_addr()
            .map(|addr| addr.port())
            .unwrap_or_default();
        let gateway = ExecutorGateway::with_metrics(
            self.inner.config.clone(),
            self.inner.provider.clone(),
            self.inner.metrics.clone(),
            self.inner.replay_cache.clone(),
            self.inner.clients.clone(),
            self.inner.store.clone(),
            self.inner.plugins.clone(),
        );
        let router = gateway.router();
        let (tx, rx) = oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        *self.inner.handle.lock() = Some(ServerHandle {
            port: bound_port,
            shutdown: Some(tx),
            join,
        });
    }

    async fn stop_listener_locked(&self) {
        let old_handle = self.inner.handle.lock().take();
        if let Some(old) = old_handle {
            old.shutdown_graceful().await;
        }
    }
}

pub async fn resolve_catalog_from(
    store: &Store,
    plugins: &PluginRegistry,
    model_id: &str,
) -> crate::Result<ExecutorCatalogModel> {
    if model_id.starts_with(ADAPTER_ID_PREFIX) {
        let descriptor = plugins.model_descriptor(model_id).await?;
        Ok(catalog_model_from_plugin(&descriptor, model_id))
    } else {
        let Some(model) = store.model(model_id).await? else {
            return Err(Error::Config(format!("unknown executor model: {model_id}")));
        };
        Ok(catalog_model_from_builtin(&model))
    }
}

fn catalog_model_from_builtin(model: &ModelConfig) -> ExecutorCatalogModel {
    let context_window = model
        .context_window_tokens
        .unwrap_or(match model.model_type {
            ModelType::Anthropic => ANTHROPIC_DEFAULT_CONTEXT_WINDOW,
            ModelType::OpenAi => DEFAULT_CONTEXT_WINDOW,
        });
    let max_output_tokens = model.max_output_tokens();
    let supports_thinking = model.model_type == ModelType::Anthropic
        || model.reasoning_effort.is_some()
        || model.anthropic_thinking_effort.is_some()
        || model.thinking_budget_tokens.is_some();
    let reasoning_effort = model
        .reasoning_effort
        .clone()
        .or_else(|| model.anthropic_thinking_effort.clone())
        .unwrap_or_default();
    ExecutorCatalogModel {
        slug_source: if model.model_id.trim().is_empty() {
            model.model_hash.clone()
        } else {
            model.model_id.clone()
        },
        display_name: if model.display_name.trim().is_empty() {
            model.model_id.clone()
        } else {
            model.display_name.clone()
        },
        context_window,
        max_output_tokens,
        supports_images: model.supports_images,
        supports_thinking,
        reasoning_effort,
    }
}

fn catalog_model_from_plugin(
    descriptor: &PluginModelDescriptor,
    selected_model_id: &str,
) -> ExecutorCatalogModel {
    let slug_source = if descriptor.model_id.trim().is_empty() {
        selected_model_id.to_string()
    } else {
        descriptor.model_id.clone()
    };
    let display_name = if descriptor.display_name.trim().is_empty() {
        descriptor.model_id.clone()
    } else {
        descriptor.display_name.clone()
    };
    ExecutorCatalogModel {
        slug_source,
        display_name,
        context_window: DEFAULT_CONTEXT_WINDOW,
        max_output_tokens: descriptor.max_output_tokens,
        supports_images: descriptor.images,
        supports_thinking: true,
        reasoning_effort: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_default_is_disabled_and_validates_port_and_model() {
        let default_settings = AntigravityExecutorSettings::default();
        assert!(!default_settings.enabled);
        assert_eq!(default_settings.port, DEFAULT_PORT);
        assert_eq!(default_settings.model_id, "");
        default_settings.validate().unwrap();

        let invalid_port = AntigravityExecutorSettings {
            port: 80,
            ..Default::default()
        };
        assert!(invalid_port.validate().is_err());

        let missing_model = AntigravityExecutorSettings {
            enabled: true,
            model_id: "  ".into(),
            ..Default::default()
        };
        assert!(missing_model.validate().is_err());
    }
}
