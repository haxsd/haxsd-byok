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

use crate::{provider::Provider, store::Store, Error, Result};

use super::{
    gateway::AntigravityGateway,
    host,
    settings::AntigravitySettings,
    source::{AntigravityBinding, AntigravityCatalog},
    takeover::{self, TakeoverPaths, TakeoverStatus},
};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityStatus {
    pub enabled: bool,
    pub port: u16,
    pub listening: bool,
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
}

#[derive(Clone)]
pub struct AntigravityService {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    provider: Arc<dyn Provider>,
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
    pub fn new(store: Store, provider: Arc<dyn Provider>) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                provider,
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

    /// 保存设置并让监听器与之对齐。绑定失败时返回错误，旧监听器保持原状。
    pub async fn update(&self, settings: AntigravitySettings) -> Result<AntigravityStatus> {
        let settings = settings.normalized();
        settings.validate()?;
        let catalog = if settings.enabled {
            Some(self.catalog(&settings).await?)
        } else {
            None
        };

        let mut state = self.inner.state.lock().await;

        if let Some(catalog) = catalog {
            if let Some(running) = &state.running {
                if running.alive.load(Ordering::Acquire) && running.port == settings.port {
                    running.gateway.set_catalog(catalog);
                    self.inner.store.set_antigravity_settings(&settings).await?;
                    state.last_error = None;
                    drop(state);
                    return self.status().await;
                }
            }

            let running = match self.start_running(&settings, catalog).await {
                Ok(running) => running,
                Err(error) => {
                    state.last_error = Some(error.to_string());
                    return Err(error);
                }
            };
            if let Some(previous) = state.running.replace(running) {
                stop_running(previous);
            }
            if let Err(error) = self.inner.store.set_antigravity_settings(&settings).await {
                if let Some(running) = state.running.take() {
                    stop_running(running);
                }
                state.last_error = Some(error.to_string());
                return Err(error);
            }
            state.last_error = None;
        } else {
            if let Some(running) = state.running.take() {
                stop_running(running);
            }
            self.inner.store.set_antigravity_settings(&settings).await?;
            state.last_error = None;
        }

        drop(state);
        self.status().await
    }

    pub async fn status(&self) -> Result<AntigravityStatus> {
        let settings = self.inner.store.antigravity_settings().await?;
        let models = self.inner.store.models().await?;
        let hub_exe = host::detect_install()
            .hub_exe
            .map(|path| path.display().to_string());
        let state = self.inner.state.lock().await;
        Ok(build_status(&settings, &models, &state, hub_exe))
    }

    /// 用带网关环境变量的新进程启动 Hub。
    ///
    /// 不写用户配置；Hub 已有实例时新进程可能只唤醒旧实例，需要用户先完全退出。
    pub async fn launch_hub(&self) -> Result<()> {
        let port = {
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
            running.port
        };
        let Some(exe) = host::detect_install().hub_exe else {
            return Err(Error::Config(
                "Antigravity Hub was not found; install it or launch it manually with CLOUD_CODE_URL"
                    .into(),
            ));
        };
        let endpoint = format!("http://127.0.0.1:{port}");
        host::hub_command(&exe, &endpoint)
            .spawn()
            .map_err(|error| Error::Config(format!("cannot launch Antigravity Hub: {error}")))?;
        Ok(())
    }

    pub async fn takeover_status(&self) -> Result<TakeoverStatus> {
        let (endpoint, models) = self.takeover_target().await?;
        Ok(takeover::status(
            &TakeoverPaths::discover(),
            &endpoint,
            &models,
        ))
    }

    pub async fn apply_takeover(&self) -> Result<TakeoverStatus> {
        let (endpoint, models) = self.active_catalog().await?;
        takeover::apply(&TakeoverPaths::discover(), &endpoint, &models)
    }

    pub async fn revert_takeover(&self) -> Result<TakeoverStatus> {
        let (endpoint, _) = self.takeover_target().await?;
        takeover::revert(&TakeoverPaths::discover(), &endpoint)
    }

    /// 接管状态与撤销不依赖网关是否仍在监听：端口被占用/启动失败时，用户仍需要
    /// 看到已写入客户端配置的状态并把它撤回。这里按“运行中端口优先、否则持久化端口”
    /// 取端点，只要求模型绑定仍然有效。
    async fn takeover_target(&self) -> Result<(String, Vec<super::model::AntigravityModel>)> {
        let running_port = {
            let state = self.inner.state.lock().await;
            state
                .running
                .as_ref()
                .filter(|running| running.alive.load(Ordering::Acquire))
                .map(|running| running.port)
        };
        let settings = self.inner.store.antigravity_settings().await?;
        let port = running_port.unwrap_or(settings.port);
        let catalog = self.catalog(&settings).await?;
        Ok((format!("http://127.0.0.1:{port}"), catalog.models))
    }

    /// 受控的插件集成入口：插件只传 JSON，宿主负责权限、设置校验与文件接管。
    pub async fn integration_call(
        &self,
        integration_id: &str,
        action_id: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value> {
        if integration_id != "antigravity" {
            return Err(Error::Config(format!(
                "unsupported host integration: {integration_id}"
            )));
        }
        match action_id {
            "status" => Ok(serde_json::to_value(self.status().await?)?),
            "configure" => {
                let settings: AntigravitySettings = serde_json::from_value(input)?;
                Ok(serde_json::to_value(self.update(settings).await?)?)
            }
            "launch" => {
                self.launch_hub().await?;
                Ok(serde_json::json!({ "launched": true }))
            }
            "takeover-status" => Ok(serde_json::to_value(self.takeover_status().await?)?),
            "takeover-apply" => Ok(serde_json::to_value(self.apply_takeover().await?)?),
            "takeover-revert" => Ok(serde_json::to_value(self.revert_takeover().await?)?),
            _ => Err(Error::Config(format!(
                "unsupported Antigravity integration action: {action_id}"
            ))),
        }
    }

    async fn active_catalog(&self) -> Result<(String, Vec<super::model::AntigravityModel>)> {
        let port = {
            let state = self.inner.state.lock().await;
            let Some(running) = state
                .running
                .as_ref()
                .filter(|running| running.alive.load(Ordering::Acquire))
            else {
                return Err(Error::Config(
                    "enable the Antigravity gateway before touching client settings".into(),
                ));
            };
            running.port
        };
        let settings = self.inner.store.antigravity_settings().await?;
        let catalog = self.catalog(&settings).await?;
        Ok((format!("http://127.0.0.1:{port}"), catalog.models))
    }

    pub async fn stop(&self) {
        let mut state = self.inner.state.lock().await;
        if let Some(running) = state.running.take() {
            stop_running(running);
        }
    }

    async fn catalog(&self, settings: &AntigravitySettings) -> Result<AntigravityCatalog> {
        let models = self.inner.store.models().await?;
        for binding in &settings.bindings {
            if !models
                .iter()
                .any(|model| model.model_hash == binding.model_hash)
            {
                return Err(Error::Config(format!(
                    "Antigravity model binding references an unknown model: {}",
                    binding.model_hash
                )));
            }
        }
        let catalog = AntigravityCatalog::from_configs(&models, &settings.bindings);
        if catalog.models.is_empty() {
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
        let gateway = AntigravityGateway::new(catalog).with_provider(self.inner.provider.clone());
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

fn stop_running(running: Running) {
    running.alive.store(false, Ordering::Release);
    running.cancellation.cancel();
    running.task.abort();
}

fn build_status(
    settings: &AntigravitySettings,
    models: &[crate::model::ModelConfig],
    state: &State,
    hub_exe: Option<String>,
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
    let model_status = models
        .iter()
        .map(|model| {
            let binding = binding_for(&model.model_hash);
            AntigravityModelStatus {
                model_hash: model.model_hash.clone(),
                display_name: model.display_name.clone(),
                enabled: binding.map(|binding| binding.enabled).unwrap_or(true),
                orchestrator: binding.map(|binding| binding.orchestrator).unwrap_or(true),
                executor: binding.map(|binding| binding.executor).unwrap_or(true),
            }
        })
        .collect();
    AntigravityStatus {
        enabled: settings.enabled,
        port,
        listening,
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
        AntigravityService::new(store, Arc::new(FakeProvider))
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
        let service = service(store.clone());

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
    async fn takeover_target_survives_a_stopped_gateway() {
        let (_directory, store) = test_store().await;
        store
            .create_model(&test_config("ignored", "Model A").config_input("Model A".into(), 0))
            .await
            .unwrap();
        let model_hash = store.models().await.unwrap()[0].model_hash.clone();
        let port = free_port().await;
        let service = service(store);
        service
            .update(AntigravitySettings {
                enabled: true,
                port,
                bindings: vec![AntigravityBinding::both(model_hash)],
            })
            .await
            .unwrap();
        service.stop().await;
        assert!(!service.status().await.unwrap().listening);

        let (endpoint, models) = service.takeover_target().await.unwrap();
        assert_eq!(endpoint, format!("http://127.0.0.1:{port}"));
        assert_eq!(models.len(), 1);
    }

    #[tokio::test]
    async fn rejects_unknown_bindings_and_busy_ports() {
        let (_directory, store) = test_store().await;
        store
            .create_model(&test_config("ignored", "Model A").config_input("Model A".into(), 0))
            .await
            .unwrap();
        let service = service(store);
        let port = free_port().await;

        let error = service
            .update(AntigravitySettings {
                enabled: true,
                port,
                bindings: vec![AntigravityBinding::both("missing")],
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown model"));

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
}
