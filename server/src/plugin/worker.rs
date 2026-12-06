//! Runs one long-lived, sandboxed Deno process per active plugin.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin},
    sync::{mpsc, Mutex},
};
use tokio_util::sync::CancellationToken;

use super::{
    catalog::PluginEntry,
    definition::{file_url, PluginDefinitionLoader},
    protocol::{HostMessage, WorkerMessage},
    state::{PluginStateStore, ResourcePatch},
};
use crate::{
    antigravity::AntigravityService, network::RouteSnapshot, provider::CallRecorder, store::Store,
    Error, Result,
};

const INVOCATION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// 连续多少次一元调用超时就把 worker 换掉。
///
/// 单次超时只是那一次失败（上游慢、网络抖），但真卡死的 worker（插件侧同步死循环会把
/// Deno 事件循环连同 stdin 一起停住）此后每次调用都会超时：攒够这个数就 kill，下一次
/// 调用重新 spawn。健康 worker 只要回一次结果就重新计数。
const MAX_CONSECUTIVE_TIMEOUTS: usize = 2;
const MAX_NETWORK_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STREAM_BYTES: u64 = 256 * 1024 * 1024;
/// 流式请求必须在这个窗口内拿到响应头。
///
/// 上游接受连接后不再说话时，原先要等整次调用的 [`INVOCATION_TIMEOUT`] 才失败，
/// 用户界面会一直转圈；把"首包"单独设上限，卡住的连接 2 分钟后就能重试。
const STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(120);
/// 往 worker stdin 写一条消息的上界（见 [`write_message`]）。
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 取消后仍接受本次调用最后一次 `resource.patch` 的窗口。
///
/// 插件刷新 token 后会先落盘再发模型请求；用户恰好在这个窗口取消时，取消动作会
/// 先清掉 invocation，若立刻拒绝 patch，已轮换的 refresh token 就只剩 worker 内存
/// 一份。窗口只允许原调用绑定资源的补丁，且到点即失效。
const CANCEL_PATCH_GRACE: Duration = Duration::from_secs(60);

/// 一次流式调用的输出:零或多个事件,然后恰好一个最终结果。
#[derive(Debug)]
pub enum WorkerStreamItem {
    Event(serde_json::Value),
    Result(Result<serde_json::Value>),
}

type Pending = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<WorkerStreamItem>>>>;
type StreamLines = Arc<Mutex<mpsc::Receiver<Result<String>>>>;

#[derive(Clone)]
pub struct PluginWorker {
    inner: Arc<PluginWorkerInner>,
}

struct PluginWorkerInner {
    plugin_id: String,
    executable: PathBuf,
    directory: PathBuf,
    entry: PathBuf,
    loader: PluginDefinitionLoader,
    host: HostContext,
    /// 与 `spawn_stdout_reader` 共享：旧代的读循环靠它判断自己还能不能碰 `process`。
    process: Arc<Mutex<Option<WorkerProcess>>>,
    /// 下一个 worker 进程的代次。每次重起进程都拿一个新号。
    next_generation: AtomicU64,
}

/// 连续超时的计数（见 [`MAX_CONSECUTIVE_TIMEOUTS`]）。
#[derive(Default)]
struct TimeoutTracker {
    consecutive: std::sync::atomic::AtomicUsize,
}

impl TimeoutTracker {
    /// worker 回了一次结果：它又活了，重新计数。
    fn succeeded(&self) {
        self.consecutive.store(0, Ordering::Release);
    }

    /// 记一次超时。返回 true 表示该把这个 worker 换掉了。
    fn timed_out(&self) -> bool {
        self.consecutive.fetch_add(1, Ordering::AcqRel) + 1 >= MAX_CONSECUTIVE_TIMEOUTS
    }

    /// 换掉了 worker（用户主动停或卡死）：新进程从零开始计数。
    fn reset(&self) {
        self.consecutive.store(0, Ordering::Release);
    }
}

struct WorkerProcess {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    /// 这一代在飞的调用。代次是它唯一的失效条件：旧代的 reader 只能 fail 自己这份，
    /// 否则一次卡死重起会把新代刚发出的请求一起当成失败。
    pending: Pending,
    generation: u64,
}

struct InvocationState {
    cancellation: CancellationToken,
    recorder: Option<CallRecorder>,
    recorder_claimed: AtomicBool,
    /// 本条调用开过、还没关的流。调用结束时必须一起丢掉：插件可能忘了 close，
    /// 那些流会一直占着上游连接与内存。
    streams: Mutex<HashSet<String>>,
    /// 本条调用绑定的资源（资源类型与记录 id）。插件侧实时落盘补丁只允许写这一个。
    resource_target: Option<(String, String)>,
}

/// 已取消但仍在宽限窗口内的调用；只用于接受最后一次资源落盘。
struct CancelledInvocation {
    resource_target: Option<(String, String)>,
    cancelled_at: Instant,
}

impl InvocationState {
    fn claim_recorder(&self) -> Option<CallRecorder> {
        self.recorder.as_ref().and_then(|recorder| {
            self.recorder_claimed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .ok()
                .map(|_| recorder.clone())
        })
    }
}

#[derive(Clone)]
struct HostContext {
    plugin_id: String,
    network_hosts: Arc<HashSet<String>>,
    invocations: Arc<Mutex<HashMap<String, Arc<InvocationState>>>>,
    /// 取消后的短暂落盘授权；与 `invocations` 分开，避免把已取消调用重新当成在飞。
    cancelled_invocations: Arc<Mutex<HashMap<String, CancelledInvocation>>>,
    streams: Arc<Mutex<HashMap<String, StreamLines>>>,
    /// 连续超时计数：worker 回结果时清零，`invoke` 超时时累加。
    timeouts: Arc<TimeoutTracker>,
    http: Arc<PluginHttpClient>,
    antigravity: Option<AntigravityService>,
    integration_ids: Arc<HashSet<String>>,
    integration_actions: Arc<HashMap<String, HashSet<String>>>,
    /// 插件私有状态的仓。资源补丁要走这里才会落盘，插件自己没有写权限。
    state: Option<PluginStateStore>,
}

/// 插件宿主网络请求共用的客户端。
///
/// 以前每次 `network.fetch` / `stream.open` 都 `build()` 一个新的 `reqwest::Client`：连接池、
/// TLS 会话与 DNS 缓存随请求一起丢掉，而插件里高频的是 OAuth 轮询与目录同步，等于每次
/// 都重新握手。这里复用同一份，只在出网路由真的变了（用户改了代理设置，或系统代理中途
/// 消失）或者连接类失败之后重建——判据与 provider 路径的 `OutboundClient` 一致。
///
/// 没有直接用 `NetworkClients` 的缓存槽：那几份客户端的重定向策略与超时是按各自调用方
/// 定的，而插件这条路必须 `redirect(none)`——白名单只校验第一个 URL，跟随重定向就可能
/// 落到未声明的站点上。
struct PluginHttpClient {
    store: Store,
    cached: Mutex<Option<(RouteSnapshot, u64, Arc<reqwest::Client>)>>,
}

impl PluginHttpClient {
    fn new(store: Store) -> Self {
        Self {
            store,
            cached: Mutex::new(None),
        }
    }

    async fn get(&self) -> Result<Arc<reqwest::Client>> {
        let cached = self.cached.lock().await.clone();
        if let Some((snapshot, generation, client)) = cached {
            if !crate::network::route_fingerprint_changed(&self.store, &(snapshot, generation))
                .await
            {
                return Ok(client);
            }
            tracing::debug!("plugin outbound route changed; rebuilding the host network client");
        }
        let fingerprint = crate::network::route_fingerprint(&self.store).await?;
        let client = Arc::new(plugin_http_client(&self.store).await?);
        *self.cached.lock().await = Some((fingerprint.0, fingerprint.1, client.clone()));
        Ok(client)
    }

    /// 连接类失败后的兜底：按当前配置重建一份，交给调用方重试一次。
    ///
    /// 不走 `NetworkClients::invalidate`：那是“全局路由变了”的信号，会推高代次让所有
    /// 握着实例的调用方一起重建。这里只是自己那份客户端的连接池出了问题。
    async fn rebuild(&self) -> Option<Arc<reqwest::Client>> {
        let rebuilt = async {
            let fingerprint = crate::network::route_fingerprint(&self.store).await?;
            let client = Arc::new(plugin_http_client(&self.store).await?);
            *self.cached.lock().await = Some((fingerprint.0, fingerprint.1, client.clone()));
            Ok::<_, crate::Error>(client)
        }
        .await;
        match rebuilt {
            Ok(client) => Some(client),
            Err(error) => {
                tracing::warn!(%error, "failed to rebuild the plugin host network client");
                None
            }
        }
    }
}

async fn plugin_http_client(store: &Store) -> Result<reqwest::Client> {
    Ok(crate::network::client_builder(store)
        .await?
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        // 插件链路是流式的：SSE 中途长时间没有新 chunk 是常态（模型思考、工具调用间隙）。
        // 没有读空闲上限时，中间盒接住 TCP 却不转发会让调用永远挂着；给了总时长又会
        // 把正常的长流提前断掉，所以只给“每次读”一个宽松上界。
        .read_timeout(Duration::from_secs(30 * 60))
        .build()?)
}

impl PluginWorker {
    pub fn new(
        plugin: &PluginEntry,
        executable: PathBuf,
        loader: PluginDefinitionLoader,
        store: Store,
        antigravity: Option<AntigravityService>,
        plugin_state: Option<PluginStateStore>,
    ) -> Self {
        let plugin_id = plugin.manifest.id.clone();
        Self {
            inner: Arc::new(PluginWorkerInner {
                host: HostContext {
                    plugin_id: plugin_id.clone(),
                    network_hosts: Arc::new(
                        plugin
                            .manifest
                            .permissions
                            .network
                            .iter()
                            .map(|host| host.to_ascii_lowercase())
                            .collect(),
                    ),
                    invocations: Arc::new(Mutex::new(HashMap::new())),
                    cancelled_invocations: Arc::new(Mutex::new(HashMap::new())),
                    streams: Arc::new(Mutex::new(HashMap::new())),
                    timeouts: Arc::new(TimeoutTracker::default()),
                    http: Arc::new(PluginHttpClient::new(store)),
                    antigravity,
                    integration_ids: Arc::new(
                        plugin
                            .manifest
                            .permissions
                            .integrations
                            .iter()
                            .cloned()
                            .collect(),
                    ),
                    integration_actions: Arc::new(
                        plugin
                            .definition
                            .integrations
                            .iter()
                            .map(|integration| {
                                (
                                    integration.id.clone(),
                                    integration
                                        .actions
                                        .iter()
                                        .map(|action| action.id.clone())
                                        .collect(),
                                )
                            })
                            .collect(),
                    ),
                    state: plugin_state,
                },
                plugin_id,
                executable,
                directory: plugin.directory.clone(),
                entry: plugin.entry.clone(),
                loader,
                process: Arc::new(Mutex::new(None)),
                next_generation: AtomicU64::new(1),
            }),
        }
    }

    /// 一元调用:忽略事件,等待最终结果,受统一超时约束。
    pub async fn invoke(
        &self,
        method: &str,
        params: serde_json::Value,
        cancellation: CancellationToken,
    ) -> Result<serde_json::Value> {
        self.invoke_with_resource(method, params, cancellation, None, None)
            .await
    }

    /// 一元调用，并声明这条调用操作的是哪个资源。
    ///
    /// 声明了资源，插件就能在刷新成功的当下把新凭据交给宿主落盘（`resource.patch`），
    /// 而不是等整条调用返回：流式请求可能被取消、超时或上游报错，那时新 refresh_token
    /// 已经换走了旧的，不落盘就再也拿不到。
    pub async fn invoke_with_resource(
        &self,
        method: &str,
        params: serde_json::Value,
        cancellation: CancellationToken,
        recorder: Option<CallRecorder>,
        resource_target: Option<(String, String)>,
    ) -> Result<serde_json::Value> {
        let mut items = self
            .invoke_streaming(method, params, cancellation, recorder, resource_target)
            .await?;
        let result = tokio::time::timeout(INVOCATION_TIMEOUT, async {
            while let Some(item) = items.recv().await {
                if let WorkerStreamItem::Result(result) = item {
                    return result;
                }
            }
            Err(Error::Provider(format!(
                "plugin '{}' worker stopped",
                self.inner.plugin_id
            )))
        })
        .await;
        match result {
            Ok(result) => result,
            Err(_) => {
                // 连续超时到上限就换 worker：卡死的进程不会自己好，留着它每次调用
                // 都要再等满 10 分钟（插件列表因此整个卡住）。
                if self.inner.host.timeouts.timed_out() {
                    tracing::warn!(
                        plugin = %self.inner.plugin_id,
                        "restarting plugin worker after repeated invocation timeouts"
                    );
                    self.stop().await;
                }
                Err(Error::Provider(format!(
                    "plugin '{}' invocation timed out",
                    self.inner.plugin_id
                )))
            }
        }
    }

    /// 流式调用:事件按序转发,最终以恰好一个 Result 收尾。
    /// 取消通过传入的令牌传播到 Worker 与其挂起的宿主网络请求。
    pub async fn invoke_streaming(
        &self,
        method: &str,
        params: serde_json::Value,
        cancellation: CancellationToken,
        recorder: Option<CallRecorder>,
        resource_target: Option<(String, String)>,
    ) -> Result<mpsc::UnboundedReceiver<WorkerStreamItem>> {
        let id = uuid::Uuid::new_v4().to_string();
        // 先把进程取出来：`pending` 必须属于“发这条请求的那一代”。拿进程之前
        // 先注册的话，中途换掉 worker（旧进程退出）会把请求发给新代，而回包
        // 落在旧代的 `pending` 里，调用永远等不到结果。
        let (generation, stdin, pending) = self.active_process().await?;
        let request_cancellation = CancellationToken::new();
        self.inner.host.invocations.lock().await.insert(
            id.clone(),
            Arc::new(InvocationState {
                cancellation: request_cancellation.clone(),
                recorder,
                recorder_claimed: AtomicBool::new(false),
                streams: Mutex::new(HashSet::new()),
                resource_target,
            }),
        );
        let (sender, receiver) = mpsc::unbounded_channel();
        pending.lock().await.insert(id.clone(), sender.clone());
        let send_result = write_message(
            &stdin,
            &HostMessage::Request {
                id: &id,
                method,
                params: &params,
            },
        )
        .await;
        if let Err(error) = send_result {
            self.cleanup(&id, &pending).await;
            // 写不进去就说明这一代已经不听好了：留着它每次调用都要再等满一次超时。
            tracing::warn!(
                plugin = %self.inner.plugin_id,
                generation,
                %error,
                "plugin worker stdin is not writable; restarting it"
            );
            self.stop_generation(generation).await;
            return Err(error);
        }

        // 取消监视:通知 Worker,同时中止该请求挂起的宿主网络调用。
        let inner = self.inner.clone();
        let request_id = id.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancellation.cancelled() => {
                    cancel_invocation(&inner.host, &inner.process, &request_id).await;
                    let _ = sender.send(WorkerStreamItem::Result(Err(Error::Cancelled)));
                    pending.lock().await.remove(&request_id);
                }
                _ = sender.closed() => {
                    // 消费者放弃了这条流（run 被丢弃、空闲超时、提交信息提前返回……）：
                    // 光删记录不够，得把取消传下去，否则 Deno 的 dispatch 与宿主 reqwest
                    // 连接会一直跑到上游自己结束。正常收尾后再丢接收端是常态，
                    // 那时记录已经被 worker 的结果清掉了，这里什么也不做。
                    cancel_invocation(&inner.host, &inner.process, &request_id).await;
                    pending.lock().await.remove(&request_id);
                }
            }
        });
        Ok(receiver)
    }

    /// 停掉当前进程（用户撤销、重复超时、stdin 写不进去）并清掉整条管线。
    pub async fn stop(&self) {
        let process = self.inner.process.lock().await.take();
        self.inner.host.timeouts.reset();
        if let Some(mut process) = process {
            let _ = process.child.kill().await;
            let _ = fail_pending(&process.pending, "plugin worker stopped").await;
        }
        // 在飞的调用与它们的流全部在这里收尾。光把表清空不够：已经克隆到
        // `fetch` / `stream_open` 里的令牌不会被取消，它们会继续跑到上游自己结束。
        let states: Vec<Arc<InvocationState>> =
            std::mem::take(&mut *self.inner.host.invocations.lock().await)
                .into_values()
                .collect();
        for state in states {
            state.cancellation.cancel();
            cleanup_invocation_streams(&self.inner.host, &state).await;
        }
        self.inner.host.cancelled_invocations.lock().await.clear();
        self.inner.host.streams.lock().await.clear();
    }

    /// 只停指定这一代，不碰已经建好的下一代（旧代的读循环可能晚于换代才退出）。
    async fn stop_generation(&self, generation: u64) {
        let stale = {
            let mut current = self.inner.process.lock().await;
            if current
                .as_ref()
                .is_some_and(|worker| worker.generation == generation)
            {
                current.take()
            } else {
                None
            }
        };
        let Some(mut stale) = stale else {
            return;
        };
        self.inner.host.timeouts.reset();
        let _ = stale.child.kill().await;
        let exited = fail_pending(&stale.pending, "plugin worker stopped").await;
        release_invocations_of(&self.inner.host, &exited).await;
    }

    async fn cleanup(&self, id: &str, pending: &Pending) {
        pending.lock().await.remove(id);
        self.inner.host.invocations.lock().await.remove(id);
    }

    /// 取当前这一代进程的 stdin 与 `pending`，必要时（没有或者已经退出）起新一代。
    ///
    /// 返回的三件东西必须同代：写入与注册回包落点要在同一个 `pending` 上，
    /// 否则换代时会丢回包。
    async fn active_process(&self) -> Result<(u64, Arc<Mutex<ChildStdin>>, Pending)> {
        let mut process = self.inner.process.lock().await;
        let dead = match process.as_mut() {
            Some(current) => current
                .child
                .try_wait()
                .map_err(|error| {
                    Error::Config(format!("cannot check plugin worker status: {error}"))
                })?
                .is_some(),
            None => true,
        };
        if dead {
            *process = Some(self.spawn().await?);
        }
        let current = process.as_ref().expect("plugin worker was started");
        Ok((
            current.generation,
            current.stdin.clone(),
            current.pending.clone(),
        ))
    }

    async fn spawn(&self) -> Result<WorkerProcess> {
        let generation = self.inner.next_generation.fetch_add(1, Ordering::AcqRel);
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let entry_url = file_url(&self.inner.entry)?;
        let mut command = tokio::process::Command::new(&self.inner.executable);
        super::detach_console(&mut command);
        command
            .arg("run")
            .arg("--quiet")
            .arg("--no-config")
            .arg("--no-lock")
            .arg("--no-npm")
            .arg("--no-remote")
            .arg("--no-prompt")
            .arg(format!("--allow-read={}", self.inner.directory.display()))
            .arg(format!(
                "--allow-read={}",
                self.inner.loader.sdk_dir().display()
            ))
            .arg(format!(
                "--import-map={}",
                self.inner.loader.import_map().display()
            ))
            .arg(self.inner.loader.worker_path())
            .arg(entry_url.as_str())
            .env("DENO_DIR", self.inner.loader.deno_dir())
            .env("DENO_NO_UPDATE_CHECK", "1")
            .current_dir(&self.inner.directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            Error::Config(format!(
                "cannot start plugin worker {}: {error}",
                self.inner.executable.display()
            ))
        })?;
        let stdin =
            Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| {
                Error::Config("cannot open plugin worker stdin".into())
            })?));
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Config("cannot open plugin worker stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::Config("cannot open plugin worker stderr".into()))?;
        spawn_stdout_reader(
            self.inner.plugin_id.clone(),
            generation,
            stdout,
            stdin.clone(),
            pending.clone(),
            self.inner.process.clone(),
            self.inner.host.clone(),
        );
        spawn_stderr_reader(self.inner.plugin_id.clone(), stderr);
        Ok(WorkerProcess {
            child,
            stdin,
            pending,
            generation,
        })
    }
}

const MAX_WORKER_LINE_BYTES: usize = 16 * 1024 * 1024;

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buffer = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Ok(Some(String::from_utf8_lossy(&buffer).into_owned()));
        }
        if let Some(pos) = chunk.iter().position(|&byte| byte == b'\n') {
            if buffer.len() + pos > max_bytes {
                reader.consume(pos + 1);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "plugin worker line exceeded maximum length",
                ));
            }
            buffer.extend_from_slice(&chunk[..pos]);
            reader.consume(pos + 1);
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
            return Ok(Some(String::from_utf8_lossy(&buffer).into_owned()));
        }
        if buffer.len() + chunk.len() > max_bytes {
            let len = chunk.len();
            reader.consume(len);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "plugin worker line exceeded maximum length",
            ));
        }
        buffer.extend_from_slice(chunk);
        let len = chunk.len();
        reader.consume(len);
    }
}

fn spawn_stdout_reader(
    plugin_id: String,
    generation: u64,
    stdout: tokio::process::ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Pending,
    process: Arc<Mutex<Option<WorkerProcess>>>,
    host: HostContext,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        loop {
            let line = match read_bounded_line(&mut reader, MAX_WORKER_LINE_BYTES).await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(plugin = %plugin_id, %error, "plugin worker stdout read aborted");
                    // 单行超长说明这一代已经不守约了：只丢这一行会让同一次调用
                    // 永远等不到结果，所以直接把它换掉。
                    kill_if_current(&host, &process, generation).await;
                    break;
                }
            };
            let message = match serde_json::from_str::<WorkerMessage>(&line) {
                Ok(message) => message,
                Err(error) => {
                    tracing::warn!(plugin = %plugin_id, %error, "plugin worker wrote an invalid message");
                    continue;
                }
            };
            match message {
                WorkerMessage::Result { id, result, error } => {
                    // 结果到手就清掉这条调用的记录：它同时是"还在飞"的判据——
                    // 消费者之后丢掉接收端不该再被当成放弃了一次在飞调用。
                    let state = host.invocations.lock().await.remove(&id);
                    if let Some(state) = &state {
                        cleanup_invocation_streams(&host, state).await;
                    }
                    host.timeouts.succeeded();
                    if let Some(sender) = pending.lock().await.remove(&id) {
                        let value = match error {
                            Some(error) => {
                                Err(Error::Provider(format!("plugin '{plugin_id}': {error}")))
                            }
                            None => Ok(result),
                        };
                        let _ = sender.send(WorkerStreamItem::Result(value));
                    }
                }
                WorkerMessage::Event { id, event } => {
                    if let Some(sender) = pending.lock().await.get(&id) {
                        let _ = sender.send(WorkerStreamItem::Event(event));
                    }
                }
                WorkerMessage::HostCall {
                    id,
                    request_id,
                    method,
                    params,
                } => {
                    let host = host.clone();
                    let stdin = stdin.clone();
                    tokio::spawn(async move {
                        let result = host.call(&request_id, &method, params).await;
                        match result {
                            Ok(result) => {
                                let _ = write_message(
                                    &stdin,
                                    &HostMessage::HostResult {
                                        id: &id,
                                        result: &result,
                                    },
                                )
                                .await;
                            }
                            Err(error) => {
                                let text = error.to_string();
                                let _ = write_message(
                                    &stdin,
                                    &HostMessage::HostError {
                                        id: &id,
                                        error: &text,
                                    },
                                )
                                .await;
                            }
                        }
                    });
                }
            }
        }
        // 这一代已经没了：它名下在飞的调用与其开的流一并收尾。只删这一代的
        // `pending` 不够，宿主网络请求还挂在这些调用上。
        let exited = fail_pending(&pending, &format!("plugin '{plugin_id}' worker exited")).await;
        release_invocations_of(&host, &exited).await;
        // 只在还指向自己时清掉，否则会把刚起的新代一起扔掉。
        let mut current = process.lock().await;
        if current
            .as_ref()
            .is_some_and(|worker| worker.generation == generation)
        {
            *current = None;
        }
    });
}

/// 换掉已经不听好的那一代进程（只在 `process` 仍指向它时）。
async fn kill_if_current(
    host: &HostContext,
    process: &Mutex<Option<WorkerProcess>>,
    generation: u64,
) {
    let mut current = process.lock().await;
    if current
        .as_ref()
        .is_some_and(|worker| worker.generation == generation)
    {
        if let Some(mut worker) = current.take() {
            host.timeouts.reset();
            let _ = worker.child.kill().await;
        }
    }
}

/// 取消并清掉一条调用的全部流。
async fn cleanup_invocation_streams(host: &HostContext, state: &InvocationState) {
    // 结果到达也算调用结束：读任务不能再等 `read_timeout` 的下一个 chunk/30 分钟。
    state.cancellation.cancel();
    let stream_ids = std::mem::take(&mut *state.streams.lock().await);
    if stream_ids.is_empty() {
        return;
    }
    let mut streams = host.streams.lock().await;
    for stream_id in stream_ids {
        streams.remove(&stream_id);
    }
}

/// 一代退出时收拾它名下还在飞的调用。
///
/// 先在一把锁里把要收的调用全取出来，释放锁后再逐个取消：
/// 取消时要再拿 `streams` 锁，嵌套在 `invocations` 锁里会跟其他路径（如
/// `cancel_invocation`）形成相反的锁序。
async fn release_invocations_of(host: &HostContext, request_ids: &[String]) {
    if request_ids.is_empty() {
        return;
    }
    let states: Vec<Arc<InvocationState>> = {
        let mut invocations = host.invocations.lock().await;
        request_ids
            .iter()
            .filter_map(|request_id| invocations.remove(request_id))
            .collect()
    };
    for state in states {
        state.cancellation.cancel();
        cleanup_invocation_streams(host, &state).await;
    }
}

fn spawn_stderr_reader(plugin_id: String, stderr: tokio::process::ChildStderr) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::warn!(plugin = %plugin_id, message = %line, "plugin worker stderr");
        }
    });
}

/// 往 worker 的 stdin 写一条消息。
///
/// 写带超时：管道对端卡死（Deno 事件循环被插件的同步循环停住）时，`write_all` 会
/// 一直等下去，调用方还没等到自己的超时就先被这个写入拖死。10 秒写不完就当作卡死，
/// 让上层换进程。
async fn write_message(stdin: &Arc<Mutex<ChildStdin>>, message: &HostMessage<'_>) -> Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    let mut stdin = stdin.lock().await;
    let written =
        tokio::time::timeout(WRITE_TIMEOUT, async {
            stdin.write_all(&bytes).await.map_err(|error| {
                Error::Config(format!("cannot write to plugin worker: {error}"))
            })?;
            stdin.flush().await.map_err(|error| {
                Error::Config(format!("cannot flush plugin worker stdin: {error}"))
            })
        })
        .await;
    match written {
        Ok(result) => result,
        Err(_) => Err(Error::Provider(
            "plugin worker is not reading its input".into(),
        )),
    }
}

/// 取消一次还在飞的调用：通知 Worker（`cancel` 会让 Deno 侧 abort 那个 AbortController），
/// 并取消这条调用挂起的宿主网络调用（`fetch` / `stream.open` / 读循环都只认这个令牌）。
///
/// 返回 false 表示这条调用已经结束（`Result` 已经把它清掉）。那时再发 `cancel` 只是噪音：
/// worker 侧 `controllers` 早就在 `finally` 里删了，收到也是空操作。
async fn cancel_invocation(
    host: &HostContext,
    process: &Mutex<Option<WorkerProcess>>,
    request_id: &str,
) -> bool {
    // 移除调用和登记落盘宽限必须在同一把 `invocations` 锁内完成：否则 patch 恰好
    // 落在两者之间时既看不到 invocation，也看不到宽限记录，仍会丢掉新凭据。
    let state = {
        let mut invocations = host.invocations.lock().await;
        let state = invocations.remove(request_id);
        if let Some(state) = &state {
            if state.resource_target.is_some() {
                let mut cancelled = host.cancelled_invocations.lock().await;
                cancelled.retain(|_, entry| entry.cancelled_at.elapsed() < CANCEL_PATCH_GRACE);
                cancelled.insert(
                    request_id.to_owned(),
                    CancelledInvocation {
                        resource_target: state.resource_target.clone(),
                        cancelled_at: Instant::now(),
                    },
                );
            }
        }
        state
    };
    let Some(state) = state else {
        return false;
    };
    state.cancellation.cancel();
    cleanup_invocation_streams(host, &state).await;
    let stdin = process
        .lock()
        .await
        .as_ref()
        .map(|worker| worker.stdin.clone());
    if let Some(stdin) = stdin {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            write_message(&stdin, &HostMessage::Cancel { id: request_id }),
        )
        .await;
    }
    true
}

/// 把一代 `pending` 全部 fail，并返回它们的 request id。
///
/// 返回 id 而不是直接清 invocation：`pending` 与 `invocations` 是两张表，
/// 调用方要拿这些 id 去清理另一张。
async fn fail_pending(pending: &Pending, message: &str) -> Vec<String> {
    let failed = std::mem::take(&mut *pending.lock().await);
    let request_ids: Vec<String> = failed.keys().cloned().collect();
    for sender in failed.into_values() {
        let _ = sender.send(WorkerStreamItem::Result(Err(Error::Provider(
            message.into(),
        ))));
    }
    request_ids
}

fn recorded_network_request(
    params: &serde_json::Value,
) -> Result<(serde_json::Value, serde_json::Value)> {
    let mut recorded_headers = serde_json::Map::new();
    if let Some(headers) = params.get("headers").and_then(serde_json::Value::as_object) {
        for (name, value) in headers {
            let value = value.as_str().ok_or_else(|| {
                Error::Config(format!("plugin HTTP header '{name}' must be a string"))
            })?;
            if !crate::model::is_sensitive_header(name) {
                recorded_headers.insert(name.clone(), value.into());
            }
        }
    }
    let body = params
        .get("body")
        .and_then(serde_json::Value::as_str)
        .map(|body| serde_json::from_str(body).unwrap_or_else(|_| body.into()))
        .map(redact_oauth_body)
        .unwrap_or(serde_json::Value::Null);
    Ok((serde_json::Value::Object(recorded_headers), body))
}

/// OAuth/令牌端点：请求体带 refresh_token、client_secret 等可复用凭据。
///
/// 这些请求本身不记录（见 [`HostContext::request`]），这里只用于识别。
fn is_credential_endpoint(params: &serde_json::Value) -> bool {
    let Some(raw) = params.get("url").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    // 端点常写成 `.../token/`，尾斜杠不该让它漏过识别。
    let last = url
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    last.eq_ignore_ascii_case("token")
        && matches!(
            host,
            "auth.openai.com"
                | "auth.x.ai"
                | "oauth2.googleapis.com"
                | "console.anthropic.com"
                | "platform.claude.com"
        )
}

/// 令牌交换的请求体即使进了记录，也绝不保留可复用凭据。
///
/// 只改带 `grant_type` 的 OAuth 正文：模型请求里的 `code` 字段可能是正常的工具参数，
/// 不能一起抹掉。正文可能是 JSON，也可能是 `application/x-www-form-urlencoded`
/// （RFC 6749 的默认形式），两种都要盖住。
fn redact_oauth_body(body: serde_json::Value) -> serde_json::Value {
    match body {
        serde_json::Value::String(raw) => serde_json::Value::String(redact_oauth_form(&raw)),
        body => {
            if !body
                .as_object()
                .is_some_and(|object| object.contains_key("grant_type"))
            {
                return body;
            }
            let mut body = body;
            if let Some(object) = body.as_object_mut() {
                for key in CREDENTIAL_FIELDS {
                    if object.contains_key(key) {
                        object.insert(key.into(), serde_json::json!("[redacted]"));
                    }
                }
            }
            body
        }
    }
}

/// OAuth 正文里可能携带可复用凭据的字段。
const CREDENTIAL_FIELDS: [&str; 7] = [
    "refresh_token",
    "access_token",
    "id_token",
    "client_secret",
    "code",
    "code_verifier",
    "device_code",
];

/// 表单正文的脱敏。
///
/// 识别靠 `grant_type` 键：模型请求的正文里 `code` 可能只是工具参数，不能被误抹。
fn redact_oauth_form(raw: &str) -> String {
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(raw.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if !pairs.iter().any(|(key, _)| key == "grant_type") {
        return raw.to_owned();
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        let value = if CREDENTIAL_FIELDS.contains(&key.as_str()) {
            "[redacted]".to_owned()
        } else {
            value
        };
        serializer.append_pair(&key, &value);
    }
    serializer.finish()
}

impl HostContext {
    async fn call(
        &self,
        request_id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        match method {
            "network.fetch" => self.fetch(request_id, params).await,
            "network.stream.open" => self.stream_open(request_id, params).await,
            "network.stream.read" => self.stream_read(params).await,
            "network.stream.close" => {
                let stream_id = required_string(&params, "streamId")?;
                self.streams.lock().await.remove(stream_id);
                if let Some(state) = self.invocations.lock().await.get(request_id) {
                    state.streams.lock().await.remove(stream_id);
                }
                Ok(serde_json::Value::Null)
            }
            "integration.call" => self.integration_call(params).await,
            "resource.patch" => self.resource_patch(request_id, params).await,
            _ => Err(Error::Protocol(format!(
                "unsupported plugin host method: {method}"
            ))),
        }
    }

    async fn integration_call(&self, params: serde_json::Value) -> Result<serde_json::Value> {
        let integration_id = required_string(&params, "integrationId")?;
        let action_id = required_string(&params, "actionId")?;
        if !self.integration_ids.contains(integration_id) {
            return Err(Error::Config(format!(
                "plugin '{}' has not been granted integration '{integration_id}'",
                self.plugin_id
            )));
        }
        if !self
            .integration_actions
            .get(integration_id)
            .is_some_and(|actions| actions.contains(action_id))
        {
            return Err(Error::Config(format!(
                "plugin '{}' integration '{integration_id}' does not define action '{action_id}'",
                self.plugin_id
            )));
        }
        if integration_id != "antigravity" {
            return Err(Error::Config(format!(
                "unsupported host integration: {integration_id}"
            )));
        }
        let service = self.antigravity.as_ref().ok_or_else(|| {
            Error::Config("Antigravity integration is not available in this host".into())
        })?;
        match action_id {
            "status" => Ok(serde_json::to_value(service.status().await?)?),
            _ => Err(Error::Config(format!(
                "unsupported Antigravity integration action: {action_id}"
            ))),
        }
    }

    /// 插件实时上报资源补丁（典型场景：刷新 token 成功，先把新凭据交给宿主落盘）。
    ///
    /// 只能写本次调用绑定的那一条记录：插件没有选资源的自由，否则一次刷新就能改掉
    /// 别的账号。调用已经不在飞（被取消/已结算）时直接拒绝，不悄悄写库。
    async fn resource_patch(
        &self,
        request_id: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let target = match self.invocations.lock().await.get(request_id).cloned() {
            Some(invocation) => Some(invocation.resource_target.clone()),
            None => {
                // 调用刚被取消时仍允许本次调用最后一次落盘；授权只存在于取消后的
                // 短窗口内，且已经由 `cancel_invocation` 绑定到原资源。
                let mut cancelled = self.cancelled_invocations.lock().await;
                cancelled.remove(request_id).and_then(|entry| {
                    (entry.cancelled_at.elapsed() < CANCEL_PATCH_GRACE)
                        .then_some(entry.resource_target)
                })
            }
        };
        let Some(target) = target else {
            return Err(Error::Cancelled);
        };
        let Some((resource_type, resource_id)) = target else {
            return Err(Error::Protocol(
                "current plugin invocation has no bound resource".into(),
            ));
        };
        let state = self.state.as_ref().ok_or_else(|| {
            Error::Config("plugin state store is not available in this host".into())
        })?;
        let patch = params
            .get("patch")
            .cloned()
            .ok_or_else(|| Error::Protocol("plugin host call requires 'patch'".into()))?;
        let patch: ResourcePatch = serde_json::from_value(patch)?;
        state
            .apply_patch(&self.plugin_id, &resource_type, &resource_id, patch)
            .await?;
        Ok(serde_json::Value::Null)
    }

    /// 只装配请求：校验 URL、白名单、方法与请求头，取复用的客户端。记录调用工件由
    /// `request` 负责，所以连接失败后的重发可以直接复用这一步而不重复记一条请求。
    async fn build_request(&self, params: &serde_json::Value) -> Result<reqwest::RequestBuilder> {
        let raw_url = required_string(params, "url")?;
        let url = url::Url::parse(raw_url)
            .map_err(|error| Error::Config(format!("invalid plugin network URL: {error}")))?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Config(
                "plugin network URL must be HTTPS without credentials".into(),
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| Error::Config("plugin network URL has no host".into()))?
            .to_ascii_lowercase();
        if !self.network_hosts.contains(&host) {
            return Err(Error::Config(format!(
                "plugin '{}' cannot access host '{host}'",
                self.plugin_id
            )));
        }
        let method = params
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("GET")
            .parse::<reqwest::Method>()
            .map_err(|error| Error::Config(format!("invalid plugin HTTP method: {error}")))?;
        let client = self.http.get().await?;
        let mut request = client.request(method, url);
        if let Some(headers) = params.get("headers").and_then(serde_json::Value::as_object) {
            for (name, value) in headers {
                let value = value.as_str().ok_or_else(|| {
                    Error::Config(format!("plugin HTTP header '{name}' must be a string"))
                })?;
                request = request.header(name, value);
            }
        }
        if let Some(body) = params.get("body").and_then(serde_json::Value::as_str) {
            request = request.body(body.to_owned());
        }
        Ok(request)
    }

    async fn request(
        &self,
        request_id: &str,
        params: &serde_json::Value,
    ) -> Result<(
        reqwest::RequestBuilder,
        CancellationToken,
        Option<CallRecorder>,
    )> {
        let request = self.build_request(params).await?;
        // 调用已经不在飞（被取消、已结算、或从来没注册过）：不再发请求。以前这里会
        // 退到一个新令牌上，插件于是在一次“已取消”的调用背后又打了一遍上游。
        let invocation = self
            .invocations
            .lock()
            .await
            .get(request_id)
            .cloned()
            .ok_or(Error::Cancelled)?;
        let cancellation = invocation.cancellation.clone();
        // 令牌端点不占用调用记录的槽位：一次调用里预刷新会先打 token 端点，
        // 若在它身上 claim，记录下来的就是含 refresh_token 的请求体，真正的模型
        // 请求反而没被记录。跳过这一次，后续模型请求才会成为被记录的那一次。
        let recorder = (!is_credential_endpoint(params))
            .then_some(invocation)
            .and_then(|state| state.claim_recorder());
        if let Some(recorder) = &recorder {
            let (headers, body) = recorded_network_request(params)?;
            recorder.request(headers, &body).await?;
        }
        Ok((request, cancellation, recorder))
    }

    async fn fetch(
        &self,
        request_id: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let (request, cancellation, recorder) = self.request(request_id, &params).await?;
        let response = match tokio::select! {
            _ = cancellation.cancelled() => return Err(Error::Cancelled),
            response = request.timeout(Duration::from_secs(60)).send() => response,
        } {
            Ok(response) => response,
            // 复用客户端的代价：代理中途停掉时手里这份还指向已经没人监听的端口。连接类
            // 失败按当前配置重建一次再发一遍；请求级超时不重发（那次请求可能已经送到并
            // 被插件当成写操作处理过了）。
            Err(error) if error.is_connect() => {
                if self.http.rebuild().await.is_none() {
                    return Err(error.into());
                }
                let retry = self.build_request(&params).await?;
                tokio::select! {
                    _ = cancellation.cancelled() => return Err(Error::Cancelled),
                    response = retry.timeout(Duration::from_secs(60)).send() => response?,
                }
            }
            Err(error) => return Err(error.into()),
        };
        let status = response.status().as_u16();
        if let Some(recorder) = &recorder {
            recorder.response_headers(status).await?;
        }
        if response
            .content_length()
            .is_some_and(|size| size > MAX_NETWORK_RESPONSE_BYTES)
        {
            return Err(Error::Provider(
                "plugin network response is larger than allowed".into(),
            ));
        }
        let headers = header_map(&response);
        let mut response = response;
        let body = collect_bounded_body(&mut response, &cancellation).await?;
        if let Some(recorder) = &recorder {
            recorder.response_chunk(&body).await?;
        }
        Ok(
            serde_json::json!({ "status": status, "headers": headers, "body": String::from_utf8_lossy(&body) }),
        )
    }

    /// 打开流式响应:立即返回状态与响应头,响应体按行经 stream.read 拉取。
    async fn stream_open(
        &self,
        request_id: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let (request, cancellation, recorder) = self.request(request_id, &params).await?;
        let response = match tokio::select! {
            _ = cancellation.cancelled() => return Err(Error::Cancelled),
            response = send_with_open_timeout(request) => response,
        } {
            Ok(response) => response,
            // 与 `fetch` 的兜底一致：复用客户端时，代理中途停掉会让手里这份指向已经
            // 没人监听的端口。只对连接类失败按当前配置重建一次再发；首包超时说明请求
            // 可能已送达，重发会把同一轮生成打两遍。
            Err(StreamOpenError::Reqwest(error)) if error.is_connect() => {
                if self.http.rebuild().await.is_none() {
                    return Err(error.into());
                }
                let retry = self.build_request(&params).await?;
                let retried = tokio::select! {
                    _ = cancellation.cancelled() => return Err(Error::Cancelled),
                    response = send_with_open_timeout(retry) => {
                        response.map_err(StreamOpenError::into_error)
                    }
                };
                retried?
            }
            Err(error) => return Err(error.into_error()),
        };
        let status = response.status().as_u16();
        if let Some(recorder) = &recorder {
            recorder.response_headers(status).await?;
        }
        let headers = header_map(&response);
        let (sender, receiver) = mpsc::channel::<Result<String>>(256);
        let read_cancellation = cancellation.clone();
        tokio::spawn(async move {
            use futures_util::StreamExt;
            let mut body = response.bytes_stream();
            let mut buffered = Vec::<u8>::new();
            let mut total = 0_u64;
            loop {
                let chunk = tokio::select! {
                    _ = read_cancellation.cancelled() => {
                        let _ = sender.send(Err(Error::Cancelled)).await;
                        return;
                    }
                    chunk = body.next() => chunk,
                };
                let Some(chunk) = chunk else { break };
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        let _ = sender.send(Err(Error::from(error))).await;
                        return;
                    }
                };
                total += chunk.len() as u64;
                if total > MAX_STREAM_BYTES {
                    let _ = sender
                        .send(Err(Error::Provider(
                            "plugin network stream is larger than allowed".into(),
                        )))
                        .await;
                    return;
                }
                if let Some(recorder) = &recorder {
                    if let Err(error) = recorder.response_chunk(&chunk).await {
                        let _ = sender.send(Err(error)).await;
                        return;
                    }
                }
                buffered.extend_from_slice(&chunk);
                while let Some(position) = buffered.iter().position(|byte| *byte == b'\n') {
                    let mut line = buffered.drain(..=position).collect::<Vec<u8>>();
                    line.pop();
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    if sender
                        .send(Ok(String::from_utf8_lossy(&line).into_owned()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
            if !buffered.is_empty() {
                let _ = sender
                    .send(Ok(String::from_utf8_lossy(&buffered).into_owned()))
                    .await;
            }
        });
        let stream_id = uuid::Uuid::new_v4().to_string();
        // 先放进全局表，再回到 invocation 表核对：如果取消刚好发生在两步之间，
        // 这里必须把刚登记的流撤掉，否则它没有归属、只能等 worker 停止才释放。
        self.streams
            .lock()
            .await
            .insert(stream_id.clone(), Arc::new(Mutex::new(receiver)));
        let registered = {
            let invocations = self.invocations.lock().await;
            if let Some(state) = invocations.get(request_id) {
                state.streams.lock().await.insert(stream_id.clone());
                true
            } else {
                false
            }
        };
        if !registered {
            cancellation.cancel();
            self.streams.lock().await.remove(&stream_id);
            return Err(Error::Cancelled);
        }
        Ok(serde_json::json!({
            "streamId": stream_id,
            "status": status,
            "headers": headers,
        }))
    }

    async fn stream_read(&self, params: serde_json::Value) -> Result<serde_json::Value> {
        let stream_id = required_string(&params, "streamId")?;
        let lines_handle = self
            .streams
            .lock()
            .await
            .get(stream_id)
            .cloned()
            .ok_or_else(|| Error::Protocol(format!("unknown plugin stream: {stream_id}")))?;
        let mut receiver = lines_handle.lock().await;
        let mut lines = Vec::new();
        match receiver.recv().await {
            Some(Ok(line)) => lines.push(line),
            Some(Err(error)) => {
                drop(receiver);
                self.streams.lock().await.remove(stream_id);
                return Err(error);
            }
            None => {
                drop(receiver);
                self.streams.lock().await.remove(stream_id);
                return Ok(serde_json::json!({ "lines": [], "done": true }));
            }
        }
        // 把已就绪的行一并带走,减少往返。
        while lines.len() < 256 {
            match receiver.try_recv() {
                Ok(Ok(line)) => lines.push(line),
                Ok(Err(error)) => {
                    drop(receiver);
                    self.streams.lock().await.remove(stream_id);
                    return Err(error);
                }
                Err(_) => break,
            }
        }
        Ok(serde_json::json!({ "lines": lines, "done": false }))
    }
}

/// 边收边判地把响应体收进内存，超过上限立刻失败。
///
/// 以前是先 `response.bytes()` 整份读进来再判长度：chunked 或压缩（被解码后
/// `content_length()` 为 `None`）的响应绕得开预检，一份十几 MB 的正文会先整个落在内存里。
/// 预检仍然保留，它是最便宜的快速路径。
async fn collect_bounded_body(
    response: &mut reqwest::Response,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            _ = cancellation.cancelled() => return Err(Error::Cancelled),
            chunk = response.chunk() => chunk?,
        };
        let Some(chunk) = chunk else {
            return Ok(body);
        };
        if body.len() as u64 + chunk.len() as u64 > MAX_NETWORK_RESPONSE_BYTES {
            return Err(Error::Provider(
                "plugin network response is larger than allowed".into(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
}

/// 发出流式请求，只给“等到响应头”一个上界。
///
/// 不能用 `RequestBuilder::timeout`：reqwest 的总时长从发出第一字节一直算到响应体读完，
/// 一场正常的长时间生成会被它提前括断。这里只括住 `send()` 本身（拿到响应头），
/// 之后读流的空闲上界由客户端的 `read_timeout` 负责。
async fn send_with_open_timeout(
    request: reqwest::RequestBuilder,
) -> std::result::Result<reqwest::Response, StreamOpenError> {
    match tokio::time::timeout(STREAM_OPEN_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(StreamOpenError::Reqwest(error)),
        Err(_) => Err(StreamOpenError::TimedOut),
    }
}

/// 发流式请求时的两种失败。必须分开：只有连接类失败才值得换一份客户端重发，
/// 超时说明请求可能已经送达（重发会把同一轮生成做两遍）。
enum StreamOpenError {
    Reqwest(reqwest::Error),
    TimedOut,
}

impl StreamOpenError {
    fn into_error(self) -> Error {
        match self {
            Self::Reqwest(error) => error.into(),
            Self::TimedOut => Error::Provider("plugin network stream open timed out".into()),
        }
    }
}

fn header_map(response: &reqwest::Response) -> std::collections::BTreeMap<String, String> {
    response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.to_string(), value.to_string()))
        })
        .collect()
}

fn required_string<'a>(params: &'a serde_json::Value, key: &str) -> Result<&'a str> {
    params
        .get(key)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| Error::Protocol(format!("plugin host call requires string '{key}'")))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::{
        model::{NewLlmCall, ProviderType},
        provider::{CallRecorder, FinishReason},
        store::Store,
    };

    use super::*;

    use crate::store::ProxyMode;

    async fn recorder(detailed: bool, call_id: &str) -> (tempfile::TempDir, Store, CallRecorder) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store.set_detailed_logging(detailed).await.unwrap();
        let recorder = CallRecorder::start(
            store.clone(),
            NewLlmCall {
                purpose: crate::model::CallPurpose::Chat,
                client_source: crate::model::CallClient::Internal,
                call_id: call_id.into(),
                run_id: "run".into(),
                conversation_id: "conversation".into(),
                provider_call_index: 0,
                model_hash: "plugin:test/provider/model".into(),
                provider_type: ProviderType::Plugin,
                provider_url: "plugin://test/provider".into(),
                request_type: ProviderType::Plugin,
                request_url: "plugin://test/provider".into(),
                model_id: "model".into(),
                display_name: "Model".into(),
                reasoning_effort: None,
                fast: false,
                message_count: 1,
                tool_count: 0,
                detailed: false,
            },
        )
        .await
        .unwrap();
        (directory, store, recorder)
    }

    fn network_params() -> serde_json::Value {
        serde_json::json!({
            "url": "https://example.com/v1/responses",
            "method": "POST",
            "headers": {
                "Authorization": "Bearer secret",
                "X-Api-Key": "secret-key",
                "Cookie": "session=secret",
                "content-type": "application/json",
                "x-client-request-id": "request-1"
            },
            "body": "{\"model\":\"test\",\"stream\":true}"
        })
    }

    async fn host_with_recorder(store: Store, recorder: CallRecorder) -> HostContext {
        let http = Arc::new(PluginHttpClient::new(store.clone()));
        let invocations = Arc::new(Mutex::new(HashMap::new()));
        invocations.lock().await.insert(
            "invocation".into(),
            Arc::new(InvocationState {
                cancellation: CancellationToken::new(),
                recorder: Some(recorder),
                recorder_claimed: AtomicBool::new(false),
                streams: Mutex::new(HashSet::new()),
                resource_target: None,
            }),
        );
        HostContext {
            plugin_id: "test".into(),
            network_hosts: Arc::new(HashSet::from(["example.com".into()])),
            invocations,
            cancelled_invocations: Arc::new(Mutex::new(HashMap::new())),
            streams: Arc::new(Mutex::new(HashMap::new())),
            timeouts: Arc::new(TimeoutTracker::default()),
            http,
            antigravity: None,
            integration_ids: Arc::new(HashSet::new()),
            integration_actions: Arc::new(HashMap::new()),
            state: None,
        }
    }

    #[test]
    fn recorded_plugin_request_omits_sensitive_headers() {
        let (headers, body) = recorded_network_request(&network_params()).unwrap();

        assert_eq!(
            headers,
            serde_json::json!({
                "content-type": "application/json",
                "x-client-request-id": "request-1"
            })
        );
        assert_eq!(body, serde_json::json!({ "model": "test", "stream": true }));
    }

    #[tokio::test]
    async fn oauth_token_request_does_not_claim_the_call_record() {
        let (_directory, store, recorder) = recorder(true, "oauth-token").await;
        let mut host = host_with_recorder(store, recorder).await;
        host.network_hosts = Arc::new(HashSet::from(["example.com".into(), "auth.x.ai".into()]));

        let token = serde_json::json!({
            "url": "https://auth.x.ai/oauth2/token",
            "method": "POST",
            "headers": { "authorization": "Bearer secret" },
            "body": "{\"grant_type\":\"refresh_token\",\"refresh_token\":\"old\"}",
        });
        let (_, _, first) = host.request("invocation", &token).await.unwrap();
        assert!(
            first.is_none(),
            "the token endpoint must not claim the call record"
        );

        let (_, _, second) = host.request("invocation", &network_params()).await.unwrap();
        assert!(
            second.is_some(),
            "the model request must become the recorded one"
        );
    }

    #[test]
    fn credential_endpoints_are_recognised_for_every_built_in_provider() {
        for url in [
            "https://auth.openai.com/oauth/token",
            "https://auth.x.ai/oauth2/token",
            "https://oauth2.googleapis.com/token",
            "https://platform.claude.com/v1/oauth/token",
        ] {
            assert!(
                is_credential_endpoint(&serde_json::json!({ "url": url })),
                "{url}"
            );
        }
        assert!(!is_credential_endpoint(&serde_json::json!({
            "url": "https://api.x.ai/v1/chat/completions"
        })));
    }

    #[test]
    fn oauth_token_body_redacts_credentials_before_recording() {
        let params = serde_json::json!({
            "url": "https://platform.claude.com/v1/oauth/token",
            "method": "POST",
            "body": "{\"grant_type\":\"refresh_token\",\"refresh_token\":\"secret\",\"access_token\":\"secret\",\"client_secret\":\"secret\",\"scope\":\"user\"}",
        });

        let (_, body) = recorded_network_request(&params).unwrap();
        assert_eq!(body["refresh_token"], serde_json::json!("[redacted]"));
        assert_eq!(body["access_token"], serde_json::json!("[redacted]"));
        assert_eq!(body["client_secret"], serde_json::json!("[redacted]"));
        assert_eq!(body["scope"], serde_json::json!("user"));
    }

    #[test]
    fn recorded_model_body_keeps_legitimate_code_fields() {
        let params = serde_json::json!({
            "url": "https://example.com/v1/chat",
            "method": "POST",
            "body": "{\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"code\":\"fn main(){}\"}",
        });

        let (_, body) = recorded_network_request(&params).unwrap();
        assert_eq!(body["code"], serde_json::json!("fn main(){}"));
    }

    #[tokio::test]
    async fn integration_calls_require_manifest_permission_and_declared_action() {
        let (_directory, store, recorder) = recorder(false, "integration-permission").await;
        let mut host = host_with_recorder(store, recorder).await;
        host.integration_ids = Arc::new(HashSet::from(["antigravity".into()]));
        host.integration_actions = Arc::new(HashMap::from([(
            "antigravity".into(),
            HashSet::from(["status".into()]),
        )]));

        let denied = host
            .call(
                "invocation",
                "integration.call",
                serde_json::json!({ "integrationId": "other", "actionId": "status" }),
            )
            .await
            .unwrap_err();
        assert!(denied.to_string().contains("has not been granted"));

        let unknown_action = host
            .call(
                "invocation",
                "integration.call",
                serde_json::json!({ "integrationId": "antigravity", "actionId": "launch" }),
            )
            .await
            .unwrap_err();
        assert!(unknown_action
            .to_string()
            .contains("does not define action"));
    }

    #[tokio::test]
    async fn detailed_plugin_network_recording_persists_request_and_raw_response() {
        let (_directory, store, recorder) = recorder(true, "detailed-plugin").await;
        let host = host_with_recorder(store.clone(), recorder.clone()).await;
        let params = network_params();
        let (_, _, first_recorder) = host.request("invocation", &params).await.unwrap();
        let (_, _, second_recorder) = host.request("invocation", &params).await.unwrap();
        let (_, body) = recorded_network_request(&params).unwrap();

        assert!(first_recorder.is_some());
        assert!(second_recorder.is_none());
        recorder.response_headers(200).await.unwrap();
        recorder
            .response_chunk(b"data: {\"type\":\"response.created\"}\n\n")
            .await
            .unwrap();
        recorder.response_chunk(b"data: [DONE]\n\n").await.unwrap();
        recorder.completed(FinishReason::Stop).await.unwrap();

        let request = store
            .llm_call_request("detailed-plugin")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            request.headers,
            serde_json::json!({
                "content-type": "application/json",
                "x-client-request-id": "request-1"
            })
        );
        assert_eq!(request.body, body);
        let chunks = store.llm_call_chunks("detailed-plugin").await.unwrap();
        let expected_response = "data: {\"type\":\"response.created\"}\n\ndata: [DONE]\n\n";
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| chunk.data.as_str())
                .collect::<String>(),
            expected_response
        );
        let summary = store.llm_call("detailed-plugin").await.unwrap().unwrap();
        assert_eq!(summary.http_status, Some(200));
        assert_eq!(summary.stream_event_count, 2);
        assert_eq!(summary.response_bytes, expected_response.len() as i64);
        assert!(summary.detailed);
    }

    #[tokio::test]
    async fn standard_plugin_network_recording_keeps_metrics_without_payloads() {
        let (_directory, store, recorder) = recorder(false, "standard-plugin").await;
        let host = host_with_recorder(store.clone(), recorder.clone()).await;
        let params = network_params();
        let (_, body) = recorded_network_request(&params).unwrap();
        let request_bytes = serde_json::to_string(&body).unwrap().len() as i64;
        let response = b"data: [DONE]\n\n";

        let (_, _, observed) = host.request("invocation", &params).await.unwrap();
        assert!(observed.is_some());
        recorder.response_headers(204).await.unwrap();
        recorder.response_chunk(response).await.unwrap();
        recorder.completed(FinishReason::Stop).await.unwrap();

        assert!(store
            .llm_call_request("standard-plugin")
            .await
            .unwrap()
            .is_none());
        assert!(store
            .llm_call_chunks("standard-plugin")
            .await
            .unwrap()
            .is_empty());
        let summary = store.llm_call("standard-plugin").await.unwrap().unwrap();
        assert_eq!(summary.http_status, Some(204));
        assert_eq!(summary.request_bytes, Some(request_bytes));
        assert_eq!(summary.response_bytes, response.len() as i64);
        assert_eq!(summary.stream_event_count, 1);
        assert!(!summary.detailed);
    }

    type Invocations = Arc<Mutex<HashMap<String, Arc<InvocationState>>>>;

    fn invocation() -> (Invocations, CancellationToken) {
        let invocations = Arc::new(Mutex::new(HashMap::new()));
        let cancellation = CancellationToken::new();
        (invocations, cancellation)
    }

    /// 给只关心取消语义的用例用：共享同一个 `invocations` 表，但没有 Antigravity、
    /// 没有调用记录。
    async fn test_host(invocations: Invocations) -> HostContext {
        HostContext {
            plugin_id: "test".into(),
            network_hosts: Arc::new(HashSet::new()),
            invocations,
            cancelled_invocations: Arc::new(Mutex::new(HashMap::new())),
            streams: Arc::new(Mutex::new(HashMap::new())),
            timeouts: Arc::new(TimeoutTracker::default()),
            http: Arc::new(PluginHttpClient::new(
                Store::connect("sqlite::memory:").await.unwrap(),
            )),
            antigravity: None,
            integration_ids: Arc::new(HashSet::new()),
            integration_actions: Arc::new(HashMap::new()),
            state: None,
        }
    }

    /// 消费者放弃流时（run 被丢弃、空闲超时、上游提前返回）必须把取消传下去：
    /// 只删记录的话，Deno 的 dispatch 与宿主 reqwest 连接会一直跑到上游自己结束。
    #[tokio::test]
    async fn abandoning_a_live_invocation_cancels_it_and_clears_the_record() {
        let (invocations, cancellation) = invocation();
        invocations.lock().await.insert(
            "request".into(),
            Arc::new(InvocationState {
                cancellation: cancellation.clone(),
                recorder: None,
                recorder_claimed: AtomicBool::new(false),
                streams: Mutex::new(HashSet::new()),
                resource_target: None,
            }),
        );
        let process = Mutex::new(None);
        let host = test_host(invocations.clone()).await;

        assert!(
            cancel_invocation(&host, &process, "request").await,
            "还在飞的调用要通知 worker"
        );
        assert!(cancellation.is_cancelled(), "宿主网络调用要跟着停");
        assert!(invocations.lock().await.is_empty());
    }

    /// 正常收尾之后再丢接收端是常态：那时记录已经被 worker 的结果清掉，
    /// 不该再往 worker 写一条 cancel。
    #[tokio::test]
    async fn abandoning_after_the_result_does_not_cancel_anything() {
        let (invocations, cancellation) = invocation();
        let process = Mutex::new(None);
        let host = test_host(invocations.clone()).await;

        assert!(!cancel_invocation(&host, &process, "request").await);
        assert!(!cancellation.is_cancelled());
    }

    /// 单次超时只是那次失败；连续到上限才该换 worker（换 worker 会连带失败同一插件的
    /// 其它在途调用，所以不能第一次超时就动手）。成功一次就重新计数。
    #[test]
    fn only_consecutive_timeouts_reach_the_restart_threshold() {
        let tracker = TimeoutTracker::default();

        assert!(!tracker.timed_out(), "第一次超时不重启");
        assert!(tracker.timed_out(), "连续第二次超时该换 worker 了");

        tracker.succeeded();
        assert!(!tracker.timed_out(), "worker 回过一次结果就重新计数");
        assert!(tracker.timed_out());
    }

    /// 响应体上限必须在读的过程中生效：以前整份 `response.bytes()` 读进内存后才判长度，
    /// 不结束的响应（chunked、无 content-length）会一直读下去。
    #[tokio::test]
    async fn a_response_body_over_the_limit_fails_while_it_is_still_being_read() {
        let endless = futures_util::stream::repeat_with(|| {
            Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b'x'; 1024 * 1024]))
        });
        let mut response = reqwest::Response::from(axum::http::Response::new(
            reqwest::Body::wrap_stream(endless),
        ));

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            collect_bounded_body(&mut response, &CancellationToken::new()),
        )
        .await
        .expect("超过上限必须立刻失败，而不是把整份响应读完");

        let error = result.expect_err("超限的响应不能被当成成功");
        assert!(
            error.to_string().contains("larger than allowed"),
            "错误要说清是超限：{error}"
        );
    }

    /// 上限之内的响应照常收完。
    #[tokio::test]
    async fn a_response_body_within_the_limit_is_collected_whole() {
        let body = vec![b'y'; MAX_NETWORK_RESPONSE_BYTES as usize];
        let mut response =
            reqwest::Response::from(axum::http::Response::new(reqwest::Body::from(body.clone())));

        let collected = collect_bounded_body(&mut response, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(collected, body);
    }

    /// 脚本化 worker 的握手 + 调用往返（不依赖 Deno，任何平台都能跑）。
    ///
    /// 这条用例起的是**真的子进程**：`server/tests/fixtures/plugin_worker_stub.rs` 用裸
    /// `rustc` 编成一个可执行文件，交给真正的 `PluginWorker` 去 spawn，于是进程管理、
    /// stdio 编解码、协议解析、宿主调用分派整条链路都被走了一遍。桩会把宿主递来的 argv
    /// 记下来、发一条越界的 `host_call`（清单白名单外的主机），再把宿主的答复带回结果里。
    #[tokio::test]
    async fn a_scripted_worker_completes_the_handshake_and_a_host_call_round_trip() {
        let stub = tempfile::tempdir().unwrap();
        let executable = compile_scripted_worker(stub.path());
        let (directory, store, _recorder) = recorder(false, "scripted-worker").await;
        let plugin = scripted_plugin(directory.path());
        let loader = PluginDefinitionLoader::for_test(directory.path()).unwrap();
        let worker = PluginWorker::new(&plugin, executable, loader, store, None, None);

        let result = worker
            .invoke(
                "resources.present",
                serde_json::json!({ "resources": [] }),
                CancellationToken::new(),
            )
            .await
            .expect("脚本化 worker 必须完成一次调用");

        assert_eq!(result["method"], "resources.present");
        let host = result["host"].as_str().expect("桩要带回宿主的答复");
        assert!(
            host.starts_with("error:") && host.contains("cannot access host 'evil.example.net'"),
            "越界的 host_call 必须被宿主按白名单回绝：{host}"
        );

        // 宿主交给运行时的参数就是它与 worker 之间的契约（改了参数、忘了同步 SDK，这里会红）。
        let argv = result["argv"]
            .as_array()
            .expect("桩要带回 argv")
            .iter()
            .filter_map(|argument| argument.as_str())
            .collect::<Vec<_>>();
        for expected in [
            "run",
            "--quiet",
            "--no-config",
            "--no-lock",
            "--no-npm",
            "--no-remote",
            "--no-prompt",
        ] {
            assert!(argv.contains(&expected), "argv 缺少 {expected}: {argv:?}");
        }
        assert!(
            argv.iter()
                .any(|argument| argument.starts_with("--import-map=")),
            "argv 必须带上 SDK 的 import map: {argv:?}"
        );
        assert_eq!(
            argv.iter()
                .filter(|argument| argument.starts_with("--allow-read="))
                .count(),
            2,
            "插件目录与 SDK 目录各要给一次读权限: {argv:?}"
        );
        assert!(
            argv.last()
                .is_some_and(|entry| entry.starts_with("file://")),
            "最后一个参数是入口文件的 file URL: {argv:?}"
        );
    }

    /// 用裸 `rustc` 把桩编成可执行文件。每个用例一个临时目录：并行跑时不会互相踩。
    fn compile_scripted_worker(root: &Path) -> std::path::PathBuf {
        let source = include_str!("../../tests/fixtures/plugin_worker_stub.rs");
        let source_path = root.join("plugin_worker_stub.rs");
        std::fs::write(&source_path, source).unwrap();
        let executable = root.join(if cfg!(windows) {
            "plugin_worker_stub.exe"
        } else {
            "plugin_worker_stub"
        });
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let status = std::process::Command::new(rustc)
            .arg("--edition")
            .arg("2021")
            .arg("-o")
            .arg(&executable)
            .arg(&source_path)
            .status()
            .expect("脚本化 worker 需要 rustc 才能编译");
        assert!(status.success(), "脚本化 worker 必须能编过");
        executable
    }

    /// 桩用的插件条目：白名单里只有 `example.com`，所以桩那条约 `evil.example.net` 的
    /// `host_call` 一定会被宿主按清单回绝。
    fn scripted_plugin(directory: &Path) -> PluginEntry {
        PluginEntry {
            directory: directory.to_path_buf(),
            entry: directory.join("main.ts"),
            fingerprint: String::new(),
            manifest: serde_json::from_value(serde_json::json!({
                "apiVersion": crate::plugin::manifest::PLUGIN_API_VERSION,
                "id": "dev.cursorbyok.tests.scripted",
                "name": "Scripted",
                "version": "1.0.0",
                "icon": "",
                "entry": "main.ts",
                "permissions": { "network": ["example.com"] },
            }))
            .unwrap(),
            definition: serde_json::from_value(serde_json::json!({
                "providers": [],
                "resources": [],
            }))
            .unwrap(),
            icon: String::new(),
        }
    }

    /// 成功路径用的 Antigravity 替身：`status` / `configure` 的
    /// 拒绝分支都不需要模型真的作答。
    struct IdleProvider;

    impl crate::provider::Provider for IdleProvider {
        fn stream(
            &self,
            _invocation: crate::model::ModelInvocation,
            _cancellation: CancellationToken,
        ) -> crate::provider::ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    async fn host_with_antigravity(
        store: Store,
        recorder: CallRecorder,
        actions: &[&str],
    ) -> (HostContext, AntigravityService) {
        let mut host = host_with_recorder(store.clone(), recorder).await;
        host.integration_ids = Arc::new(HashSet::from(["antigravity".into()]));
        host.integration_actions = Arc::new(HashMap::from([(
            "antigravity".into(),
            actions.iter().map(|action| (*action).into()).collect(),
        )]));
        let clients = crate::network::NetworkClients::new(store.clone());
        let service = AntigravityService::new(store, Arc::new(IdleProvider), clients);
        host.antigravity = Some(service.clone());
        (host, service)
    }

    /// `granted + declared` 的 action 必须真正走到 AntigravityService，而不是在权限层被拒。
    /// 断言返回的就是服务自己的状态（序列化一致），并且默认设置下没有启用副作用。
    #[tokio::test]
    async fn integration_status_reaches_the_real_service() {
        let (_directory, store, recorder) = recorder(false, "integration-success").await;
        let (host, service) = host_with_antigravity(store, recorder, &["status"]).await;

        let expected = service.status().await.unwrap();
        assert!(
            !expected.enabled,
            "默认设置必须保持关闭，成功路径不能偷偷启用网关"
        );
        let status = host
            .call(
                "invocation",
                "integration.call",
                serde_json::json!({ "integrationId": "antigravity", "actionId": "status" }),
            )
            .await
            .expect("已授权且已声明的 status 必须成功");
        assert_eq!(
            status,
            serde_json::to_value(&expected).unwrap(),
            "host 返回的必须是 AntigravityService::status 的状态"
        );
        assert_eq!(status["enabled"], false);
        assert!(status["models"].is_array());
    }

    /// 插件侧写入设置/启动 Hub 的入口已经没了：`configure` 与 `launch` 必须被宿主拒绕，
    /// 已保存设置保持不变。宿主只对外提供只读的 `status`。
    #[tokio::test]
    async fn integration_actions_only_expose_the_read_only_status() {
        let (_directory, store, recorder) = recorder(false, "integration-read-only").await;
        let before = store.antigravity_settings().await.unwrap();
        let (host, _service) =
            host_with_antigravity(store.clone(), recorder, &["status", "configure", "launch"])
                .await;

        for action in ["configure", "launch"] {
            let error = host
                .call(
                    "invocation",
                    "integration.call",
                    serde_json::json!({
                        "integrationId": "antigravity",
                        "actionId": action,
                        "input": serde_json::json!({ "port": 43120 }),
                    }),
                )
                .await
                .expect_err("插件侧不能写设置或启动 Hub");
            assert!(
                error
                    .to_string()
                    .contains("unsupported Antigravity integration action"),
                "拒绝原因要指明动作不受支持（{action}）：{error}"
            );
            assert_eq!(
                store.antigravity_settings().await.unwrap(),
                before,
                "被拒绝的 {action} 不能改动已保存设置"
            );
        }
    }

    /// 只在插件 definition 里声明了 action、但 manifest 权限没有授权该集成时，
    /// 调用必须被拒：action 声明不能替代权限授权。
    #[tokio::test]
    async fn integration_actions_do_not_replace_a_missing_manifest_grant() {
        let (_directory, store, recorder) = recorder(false, "integration-ungranted").await;
        let (mut host, service) = host_with_antigravity(store, recorder, &["status"]).await;
        host.integration_ids = Arc::new(HashSet::new());
        host.antigravity = Some(service);

        let error = host
            .call(
                "invocation",
                "integration.call",
                serde_json::json!({ "integrationId": "antigravity", "actionId": "status" }),
            )
            .await
            .expect_err("manifest 未授权的集成不能因为 definition 里有同名 action 而放行");
        assert!(
            error.to_string().contains("has not been granted"),
            "拒绝原因必须是权限，而不是 action 未知：{error}"
        );
    }

    /// 宿主网络请求共用一份客户端（连接池、TLS 会话、DNS 缓存都留着）；重建之后必须换成
    /// 新的一份，否则代理中途停掉时重试还是打同一个没人监听的端口。
    #[tokio::test]
    async fn the_host_network_client_is_reused_until_it_is_rebuilt() {
        let (_directory, store, recorder) = recorder(false, "client-reuse").await;
        let host = host_with_recorder(store, recorder).await;

        let first = host.http.get().await.unwrap();
        let again = host.http.get().await.unwrap();
        assert!(
            Arc::ptr_eq(&first, &again),
            "同一个出网路由下必须复用同一份客户端"
        );

        let rebuilt = host.http.rebuild().await.expect("rebuild must succeed");
        assert!(!Arc::ptr_eq(&first, &rebuilt), "重建必须换一份新的客户端");
        let after = host.http.get().await.unwrap();
        assert!(Arc::ptr_eq(&rebuilt, &after), "重建后取到的应是新那份");

        // 重建自己那份连接池不代表全局路由变了：推高代次会让所有握着实例的
        // 调用方一起重建（以前就是这么误伤的）。
        let generation = crate::network::route_generation();
        let _ = host.http.rebuild().await.expect("rebuild must succeed");
        assert_eq!(
            crate::network::route_generation(),
            generation,
            "重建本实例不应推高全局出网代次"
        );

        // 代理设置真的变了：下一次 get 必须换新一份，不能继续走旧路由。
        let before_change = host.http.get().await.unwrap();
        host.http
            .store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: ProxyMode::Direct,
                ..Default::default()
            })
            .await
            .unwrap();
        let after_change = host.http.get().await.unwrap();
        assert!(
            !Arc::ptr_eq(&before_change, &after_change),
            "出网路由变了必须换一份新客户端"
        );
    }

    /// 令牌端点常写成 `.../token/`，尾斜杠不该让它漏过识别：一旦漏掉，含
    /// refresh_token 的请求体会被当成普通请求记进调用记录。
    #[test]
    fn credential_endpoints_are_recognised_with_a_trailing_slash() {
        for url in [
            "https://auth.openai.com/oauth/token",
            "https://auth.openai.com/oauth/token/",
            "https://oauth2.googleapis.com/token//",
        ] {
            assert!(
                is_credential_endpoint(&serde_json::json!({ "url": url })),
                "{url} 是令牌端点"
            );
        }
        assert!(!is_credential_endpoint(&serde_json::json!({
            "url": "https://auth.openai.com/oauth/tokenizer"
        })));
    }

    /// 表单正文是 RFC 6749 的默认形式，同样带着可复用凭据。
    #[test]
    fn oauth_form_bodies_redact_credentials_before_recording() {
        let body = serde_json::json!(
            "grant_type=refresh_token&refresh_token=secret&client_id=app&code_verifier=verifier"
        );
        let redacted = redact_oauth_body(body);
        let pairs: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(redacted.as_str().unwrap().as_bytes())
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
        assert_eq!(pairs["refresh_token"], "[redacted]");
        assert_eq!(pairs["code_verifier"], "[redacted]");
        assert_eq!(pairs["client_id"], "app", "非凭据字段要留着");

        // 模型请求里的 `code` 可能只是工具参数，不能因为字段名相同就抹掉。
        let model = serde_json::json!("{\"code\":\"print(1)\"}");
        assert_eq!(redact_oauth_body(model.clone()), model);
    }

    /// 调用已不在飞时，宿主不能再替它发一次上游请求（否则插件眼中的“已取消”
    /// 调用会在后台真的跑一遍）。
    #[tokio::test]
    async fn network_calls_from_an_unknown_invocation_are_cancelled() {
        let (_directory, store, recorder) = recorder(false, "unknown-invocation").await;
        let host = host_with_recorder(store, recorder).await;
        let error = host
            .call("never-registered", "network.fetch", network_params())
            .await
            .expect_err("没有注册过的调用不能发请求");
        assert!(matches!(error, Error::Cancelled), "{error}");
    }

    /// 资源补丁只能写本次调用绑定的那一条，且立刻落盘（不等调用返回）。
    #[tokio::test]
    async fn resource_patches_write_the_bound_record_immediately() {
        let (directory, store, recorder) = recorder(false, "resource-patch").await;
        let mut host = host_with_recorder(store.clone(), recorder).await;
        let data =
            crate::plugin::data::PluginDataStore::for_test(directory.path().to_path_buf()).unwrap();
        let plugin_state = PluginStateStore::new(data);
        host.state = Some(plugin_state.clone());
        let record = plugin_state
            .upsert_resources(
                "test",
                "account",
                vec![super::super::state::ResourceDraft {
                    key: "a".into(),
                    private_data: serde_json::json!({ "token": "old" }),
                    state: None,
                }],
            )
            .await
            .unwrap();
        assert_eq!(record.added, 1);
        let stored = plugin_state.resources("test", "account").await.unwrap();
        let resource_id = stored[0].id.clone();

        // 未绑定资源的调用被拒绕。
        let error = host
            .call(
                "invocation",
                "resource.patch",
                serde_json::json!({ "patch": { "privateData": { "token": "x" } } }),
            )
            .await
            .expect_err("未绑定资源的调用不能写补丁");
        assert!(error.to_string().contains("no bound resource"), "{error}");

        if let Some(state) = host.invocations.lock().await.get("invocation") {
            assert!(state.resource_target.is_none(), "默认调用没有绑定资源");
        }

        host.invocations.lock().await.remove("invocation");
        host.invocations.lock().await.insert(
            "bound".into(),
            Arc::new(InvocationState {
                cancellation: CancellationToken::new(),
                recorder: None,
                recorder_claimed: AtomicBool::new(false),
                streams: Mutex::new(HashSet::new()),
                resource_target: Some(("account".to_owned(), resource_id.clone())),
            }),
        );
        host.call(
            "bound",
            "resource.patch",
            serde_json::json!({ "patch": { "privateData": { "token": "fresh" } } }),
        )
        .await
        .expect("绑定了资源就能写补丁");
        let stored = plugin_state.resources("test", "account").await.unwrap();
        assert_eq!(
            stored[0].private_data,
            serde_json::json!({ "token": "fresh" }),
            "补丁必须立刻落盘，不等调用返回"
        );
    }

    /// 取消和落盘可能同时发生：调用被取消后，插件仍应能把刚刷到的新凭据写完。
    #[tokio::test]
    async fn a_cancelled_invocation_can_persist_its_last_resource_patch() {
        let (directory, store, recorder) = recorder(false, "cancelled-resource-patch").await;
        let mut host = host_with_recorder(store, recorder).await;
        let data =
            crate::plugin::data::PluginDataStore::for_test(directory.path().to_path_buf()).unwrap();
        let plugin_state = PluginStateStore::new(data);
        host.state = Some(plugin_state.clone());
        plugin_state
            .upsert_resources(
                "test",
                "account",
                vec![super::super::state::ResourceDraft {
                    key: "a".into(),
                    private_data: serde_json::json!({ "token": "old" }),
                    state: None,
                }],
            )
            .await
            .unwrap();
        let resource_id = plugin_state.resources("test", "account").await.unwrap()[0]
            .id
            .clone();
        host.invocations.lock().await.insert(
            "bound".into(),
            Arc::new(InvocationState {
                cancellation: CancellationToken::new(),
                recorder: None,
                recorder_claimed: AtomicBool::new(false),
                streams: Mutex::new(HashSet::new()),
                resource_target: Some(("account".to_owned(), resource_id)),
            }),
        );

        let process = Mutex::new(None);
        assert!(cancel_invocation(&host, &process, "bound").await);
        host.call(
            "bound",
            "resource.patch",
            serde_json::json!({ "patch": { "privateData": { "token": "fresh" } } }),
        )
        .await
        .expect("取消后仍要允许本次调用落盘");
        let stored = plugin_state.resources("test", "account").await.unwrap();
        assert_eq!(
            stored[0].private_data,
            serde_json::json!({ "token": "fresh" })
        );
    }

    /// 旧代退出只能 fail 自己那份 `pending`，不能碰新代刚发出的请求。
    #[tokio::test]
    async fn a_retired_generation_does_not_fail_the_new_one() {
        let pending_old: Pending = Arc::new(Mutex::new(HashMap::new()));
        let pending_new: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (old_sender, mut old_receiver) = mpsc::unbounded_channel();
        let (new_sender, mut new_receiver) = mpsc::unbounded_channel();
        pending_old.lock().await.insert("old".into(), old_sender);
        pending_new.lock().await.insert("new".into(), new_sender);

        let failed = fail_pending(&pending_old, "generation retired").await;
        assert_eq!(failed, vec!["old".to_owned()]);
        assert!(pending_new.lock().await.contains_key("new"));

        assert!(matches!(
            old_receiver.recv().await,
            Some(WorkerStreamItem::Result(Err(_)))
        ));
        assert!(new_receiver.try_recv().is_err(), "新代的请求不受影响");
    }
}
