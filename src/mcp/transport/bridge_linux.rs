//! Linux same-UID Unix Domain Socket bridge between `OpenUUYC mcp` CLI processes
//! and the running OpenUUYC Control Center GUI process.

use crate::mcp::engine::{McpEngine, RequestDispatcher};
use crate::mcp::policy::PolicyConfig;
use crate::mcp::protocol::{
    ERR_CANCELLED, ERR_INTERNAL, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const MAX_BRIDGE_CLIENTS: u32 = 16;
const BACKGROUND_RECONNECT_INTERVAL: Duration = Duration::from_millis(1500);
const ON_DEMAND_RECONNECT_TIMEOUT: Duration = Duration::from_millis(2000);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ClientFrame {
    Hello {
        client_label: String,
        policy: PolicyConfig,
    },
    Request {
        seq: u64,
        request: JsonRpcRequest,
    },
    Cancel {
        seq: u64,
    },
    Goodbye,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ServerFrame {
    Welcome {
        server_pid: u32,
        account_ready: bool,
    },
    Response {
        seq: u64,
        response: Option<JsonRpcResponse>,
    },
    Progress {
        seq: u64,
        notification: JsonRpcNotification,
    },
    Notification {
        notification: JsonRpcNotification,
    },
    Rejected {
        reason: String,
    },
}

pub fn current_user_sid() -> Result<String> {
    let uid = unsafe { libc::geteuid() };
    Ok(format!("uid-{uid}"))
}

pub fn bridge_pipe_name() -> Result<String> {
    Ok(bridge_socket_path().to_string_lossy().into_owned())
}

fn bridge_socket_path() -> PathBuf {
    let uid = unsafe { libc::geteuid() };
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("openuuyc-mcp-bridge.sock");
    }
    PathBuf::from(format!("/tmp/openuuyc-mcp-bridge-{uid}.sock"))
}

fn verify_peer_same_uid(stream: &UnixStream) -> Result<()> {
    let fd = stream.as_raw_fd();
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if rc != 0 {
        bail!("getsockopt(SO_PEERCRED) failed: {}", std::io::Error::last_os_error());
    }
    let my_uid = unsafe { libc::geteuid() };
    if cred.uid != my_uid {
        bail!("拒绝跨用户 MCP 桥接连接（对端 uid={}，本机 uid={}）", cred.uid, my_uid);
    }
    Ok(())
}

pub struct BridgeServer {
    enabled: Arc<AtomicBool>,
    stop: CancellationToken,
    active_clients: Arc<AtomicU64>,
    socket_path: PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl BridgeServer {
    pub fn start(
        engine: Arc<McpEngine>,
        runtime: tokio::runtime::Handle,
        initial_enabled: bool,
    ) -> Result<Self> {
        Self::start_on_path(bridge_socket_path(), engine, runtime, initial_enabled)
    }

    fn start_on_path(
        socket_path: PathBuf,
        engine: Arc<McpEngine>,
        runtime: tokio::runtime::Handle,
        initial_enabled: bool,
    ) -> Result<Self> {
        if let Some(parent) = socket_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // 只在旧 socket 文件已无活跃监听者时清理残留文件。
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        let listener = {
            let _guard = runtime.enter();
            UnixListener::bind(&socket_path)
                .with_context(|| format!("绑定 MCP Unix socket 失败: {}", socket_path.display()))?
        };
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("设置 MCP socket 权限失败: {}", socket_path.display()))?;

        let enabled = Arc::new(AtomicBool::new(initial_enabled));
        let stop = CancellationToken::new();
        let active_clients = Arc::new(AtomicU64::new(0));

        let srv_enabled = Arc::clone(&enabled);
        let srv_stop = stop.clone();
        let srv_active = Arc::clone(&active_clients);
        let task = runtime.spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_stop.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            continue;
                        };
                        if let Err(error) = verify_peer_same_uid(&stream) {
                            tracing::warn!(%error, "rejected MCP bridge peer");
                            continue;
                        }
                        if !srv_enabled.load(Ordering::Acquire) {
                            let (_, mut writer) = stream.into_split();
                            let _ = write_frame(&mut writer, &ServerFrame::Rejected {
                                reason: "控制中心已关闭 MCP 协同桥接".into(),
                            }).await;
                            continue;
                        }
                        if srv_active.load(Ordering::Acquire) >= u64::from(MAX_BRIDGE_CLIENTS) {
                            let (_, mut writer) = stream.into_split();
                            let _ = write_frame(&mut writer, &ServerFrame::Rejected {
                                reason: "MCP 桥接并发客户端已达上限".into(),
                            }).await;
                            continue;
                        }
                        let engine = Arc::clone(&engine);
                        let enabled = Arc::clone(&srv_enabled);
                        let stop = srv_stop.clone();
                        let active = Arc::clone(&srv_active);
                        tokio::spawn(async move {
                            active.fetch_add(1, Ordering::AcqRel);
                            let _ = handle_client(stream, engine, enabled, stop).await;
                            active.fetch_sub(1, Ordering::AcqRel);
                        });
                    }
                }
            }
        });

        Ok(Self {
            enabled,
            stop,
            active_clients,
            socket_path,
            task: Some(task),
        })
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn active_clients(&self) -> u64 {
        self.active_clients.load(Ordering::Acquire)
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

async fn write_frame<T: Serialize>(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    frame: &T,
) -> Result<()> {
    let mut line = serde_json::to_vec(frame)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

async fn handle_client(
    stream: UnixStream,
    engine: Arc<McpEngine>,
    enabled: Arc<AtomicBool>,
    server_stop: CancellationToken,
) -> Result<()> {
    let (reader, writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ServerFrame>();
    let conn_stop = server_stop.child_token();
    let write_stop = conn_stop.clone();
    let write_task = tokio::spawn(async move {
        let mut writer = writer;
        loop {
            tokio::select! {
                _ = write_stop.cancelled() => break,
                frame = out_rx.recv() => {
                    let Some(frame) = frame else { break };
                    if write_frame(&mut writer, &frame).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let first_line = tokio::select! {
        _ = conn_stop.cancelled() => None,
        line = lines.next_line() => line?,
    };
    let Some(first_line) = first_line else {
        conn_stop.cancel();
        let _ = write_task.await;
        return Ok(());
    };
    let ClientFrame::Hello { policy, .. } = serde_json::from_str(&first_line)? else {
        let _ = out_tx.send(ServerFrame::Rejected {
            reason: "首帧必须为 hello".into(),
        });
        conn_stop.cancel();
        let _ = write_task.await;
        return Ok(());
    };
    let _ = out_tx.send(ServerFrame::Welcome {
        server_pid: std::process::id(),
        account_ready: engine.has_account(),
    });

    let mut notify_rx = engine.subscribe_notifications();
    let notify_tx = out_tx.clone();
    let notify_stop = conn_stop.clone();
    let notify_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = notify_stop.cancelled() => break,
                msg = notify_rx.recv() => {
                    let Ok(notification) = msg else { continue };
                    let _ = notify_tx.send(ServerFrame::Notification { notification });
                }
            }
        }
    });

    let inflight: Arc<Mutex<HashMap<u64, CancellationToken>>> = Default::default();
    let client_id = format!("uds-{}", std::process::id());
    let client_label = "uds-client".to_owned();
    loop {
        if !enabled.load(Ordering::Acquire) {
            break;
        }
        let next = tokio::select! {
            _ = conn_stop.cancelled() => break,
            res = lines.next_line() => res,
        };
        let Ok(Some(line)) = next else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<ClientFrame>(&line) else {
            continue;
        };
        match frame {
            ClientFrame::Hello { .. } => {}
            ClientFrame::Goodbye => break,
            ClientFrame::Cancel { seq } => {
                if let Some(tok) = inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&seq) {
                    tok.cancel();
                }
            }
            ClientFrame::Request { seq, request } => {
                let req_cancel = conn_stop.child_token();
                inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(seq, req_cancel.clone());
                let engine = Arc::clone(&engine);
                let out = out_tx.clone();
                let inflight = Arc::clone(&inflight);
                let policy = policy.clone();
                let cid = client_id.clone();
                let clabel = client_label.clone();
                tokio::spawn(async move {
                    let prog_out = out.clone();
                    let on_progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync> =
                        Arc::new(move |notification| {
                            let _ = prog_out.send(ServerFrame::Progress { seq, notification });
                        });
                    let response = engine
                        .handle_request(&cid, &clabel, &policy, request, req_cancel, on_progress)
                        .await;
                    inflight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&seq);
                    let _ = out.send(ServerFrame::Response { seq, response });
                });
            }
        }
    }

    conn_stop.cancel();
    engine.on_client_disconnected(&client_id).await;
    let _ = notify_task.await;
    let _ = write_task.await;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeReconnectMode {
    AutoFallbackStandalone,
    AttachOnly,
    RelaunchGuiHost,
}

type PendingMap = HashMap<
    u64,
    (
        oneshot::Sender<Option<JsonRpcResponse>>,
        Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
    ),
>;

struct ActiveConn {
    server_pid: u32,
    write_tx: mpsc::UnboundedSender<ClientFrame>,
    pending: Arc<Mutex<PendingMap>>,
    conn_stop: CancellationToken,
}

impl ActiveConn {
    fn shutdown(&self) {
        let _ = self.write_tx.send(ClientFrame::Goodbye);
        self.conn_stop.cancel();
    }
}

pub struct BridgeClientDispatcher {
    socket_path: PathBuf,
    client_label: String,
    policy: PolicyConfig,
    mode: BridgeReconnectMode,
    active: Arc<Mutex<Option<Arc<ActiveConn>>>>,
    reconnect_lock: tokio::sync::Mutex<()>,
    fallback_engine: tokio::sync::Mutex<Option<Arc<McpEngine>>>,
    notifications: broadcast::Sender<JsonRpcNotification>,
    next_seq: AtomicU64,
    last_server_pid: AtomicU32,
    stop: CancellationToken,
}

impl BridgeClientDispatcher {
    pub fn try_connect(
        client_label: &str,
        policy: &PolicyConfig,
        mode: BridgeReconnectMode,
        timeout: Duration,
    ) -> Result<Option<Arc<Self>>> {
        Self::try_connect_on_path(bridge_socket_path(), client_label, policy, mode, timeout)
    }

    pub fn new_auto(client_label: &str, policy: &PolicyConfig) -> Result<Arc<Self>> {
        let dispatcher = Self::construct(
            bridge_socket_path(),
            client_label.to_owned(),
            policy.clone(),
            BridgeReconnectMode::AutoFallbackStandalone,
        );
        let disp = Arc::clone(&dispatcher);
        tokio::spawn(async move {
            let _ = disp.try_dial_once(Duration::from_millis(350)).await;
            disp.background_reconnect_loop().await;
        });
        Ok(dispatcher)
    }

    fn try_connect_on_path(
        socket_path: PathBuf,
        client_label: &str,
        policy: &PolicyConfig,
        mode: BridgeReconnectMode,
        timeout: Duration,
    ) -> Result<Option<Arc<Self>>> {
        let dispatcher = Self::construct(socket_path, client_label.to_owned(), policy.clone(), mode);
        let connected = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(dispatcher.try_dial_once(timeout))
        })?;
        if connected {
            let disp = Arc::clone(&dispatcher);
            tokio::spawn(async move { disp.background_reconnect_loop().await });
            Ok(Some(dispatcher))
        } else {
            Ok(None)
        }
    }

    fn construct(
        socket_path: PathBuf,
        client_label: String,
        policy: PolicyConfig,
        mode: BridgeReconnectMode,
    ) -> Arc<Self> {
        let (notifications, _) = broadcast::channel(256);
        Arc::new(Self {
            socket_path,
            client_label,
            policy,
            mode,
            active: Default::default(),
            reconnect_lock: Default::default(),
            fallback_engine: Default::default(),
            notifications,
            next_seq: AtomicU64::new(1),
            last_server_pid: AtomicU32::new(0),
            stop: CancellationToken::new(),
        })
    }

    pub fn server_pid(&self) -> u32 {
        self.last_server_pid.load(Ordering::Acquire)
    }

    pub fn is_bridge_connected(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|c| !c.conn_stop.is_cancelled())
    }

    async fn try_dial_once(&self, timeout: Duration) -> Result<bool> {
        let stream = match tokio::time::timeout(timeout, UnixStream::connect(&self.socket_path)).await {
            Ok(Ok(s)) => s,
            Ok(Err(_)) | Err(_) => return Ok(false),
        };
        if verify_peer_same_uid(&stream).is_err() {
            return Ok(false);
        }
        let (reader, mut writer) = stream.into_split();
        let hello = ClientFrame::Hello {
            client_label: self.client_label.clone(),
            policy: self.policy.clone(),
        };
        if write_frame(&mut writer, &hello).await.is_err() {
            return Ok(false);
        }
        let mut lines = BufReader::new(reader).lines();
        let welcome = match tokio::time::timeout(timeout, lines.next_line()).await {
            Ok(Ok(Some(line))) => line,
            _ => return Ok(false),
        };
        let server_pid = match serde_json::from_str::<ServerFrame>(&welcome) {
            Ok(ServerFrame::Welcome { server_pid, .. }) => server_pid,
            Ok(ServerFrame::Rejected { reason }) => bail!("控制中心拒绝 MCP 协同连接：{reason}"),
            _ => return Ok(false),
        };

        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<ClientFrame>();
        let pending: Arc<Mutex<PendingMap>> = Default::default();
        let conn_stop = self.stop.child_token();
        let conn = Arc::new(ActiveConn {
            server_pid,
            write_tx,
            pending: Arc::clone(&pending),
            conn_stop: conn_stop.clone(),
        });

        let w_stop = conn_stop.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = w_stop.cancelled() => break,
                    frame = write_rx.recv() => {
                        let Some(frame) = frame else { break };
                        if write_frame(&mut writer, &frame).await.is_err() {
                            break;
                        }
                    }
                }
            }
            w_stop.cancel();
        });

        let r_pending = Arc::clone(&pending);
        let r_notify = self.notifications.clone();
        let r_active = Arc::clone(&self.active);
        let r_conn = Arc::clone(&conn);
        let r_stop = conn_stop.clone();
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    _ = r_stop.cancelled() => break,
                    res = lines.next_line() => res,
                };
                let Ok(Some(line)) = next else { break };
                let Ok(frame) = serde_json::from_str::<ServerFrame>(&line) else {
                    continue;
                };
                match frame {
                    ServerFrame::Response { seq, response } => {
                        if let Some((tx, _)) = r_pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&seq)
                        {
                            let _ = tx.send(response);
                        }
                    }
                    ServerFrame::Progress { seq, notification } => {
                        let cb = r_pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&seq)
                            .map(|(_, cb)| Arc::clone(cb));
                        if let Some(cb) = cb {
                            cb(notification);
                        }
                    }
                    ServerFrame::Notification { notification } => {
                        let _ = r_notify.send(notification);
                    }
                    ServerFrame::Welcome { .. } | ServerFrame::Rejected { .. } => {}
                }
            }
            r_stop.cancel();
            let mut active = r_active.lock().unwrap_or_else(|e| e.into_inner());
            if active
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &r_conn))
            {
                *active = None;
            }
            let drained: Vec<_> = r_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .collect();
            for (_, (tx, _)) in drained {
                let _ = tx.send(None);
            }
        });

        self.last_server_pid.store(server_pid, Ordering::Release);
        let old = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(conn);
        if let Some(old) = old {
            old.shutdown();
        }
        Ok(true)
    }

    async fn get_or_reconnect(&self) -> Option<Arc<ActiveConn>> {
        if let Some(conn) = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|c| !c.conn_stop.is_cancelled())
        {
            return Some(conn);
        }
        let _guard = self.reconnect_lock.lock().await;
        if let Some(conn) = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|c| !c.conn_stop.is_cancelled())
        {
            return Some(conn);
        }
        let _ = self.try_dial_once(ON_DEMAND_RECONNECT_TIMEOUT).await;
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|c| !c.conn_stop.is_cancelled())
    }

    async fn background_reconnect_loop(self: Arc<Self>) {
        while !self.stop.is_cancelled() {
            tokio::select! {
                _ = self.stop.cancelled() => break,
                _ = tokio::time::sleep(BACKGROUND_RECONNECT_INTERVAL) => {}
            }
            if !self.is_bridge_connected() {
                let _guard = self.reconnect_lock.lock().await;
                if !self.is_bridge_connected() {
                    let _ = self.try_dial_once(Duration::from_millis(400)).await;
                }
            }
        }
    }

    async fn fallback(&self) -> Result<Arc<McpEngine>> {
        let mut slot = self.fallback_engine.lock().await;
        if let Some(engine) = slot.as_ref() {
            return Ok(Arc::clone(engine));
        }
        let engine = McpEngine::new_standalone(self.policy.clone())?;
        *slot = Some(Arc::clone(&engine));
        Ok(engine)
    }

    pub async fn shutdown(&self) {
        self.stop.cancel();
        if let Some(conn) = self.active.lock().unwrap_or_else(|e| e.into_inner()).take() {
            conn.shutdown();
        }
        if let Some(engine) = self.fallback_engine.lock().await.take() {
            engine.shutdown().await;
        }
    }
}

#[async_trait::async_trait]
impl RequestDispatcher for BridgeClientDispatcher {
    async fn handle_request(
        &self,
        client_id: &str,
        client_label: &str,
        policy: &PolicyConfig,
        request: JsonRpcRequest,
        cancel: CancellationToken,
        on_progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
    ) -> Option<JsonRpcResponse> {
        let id = request.id.clone();
        let conn = self.get_or_reconnect().await;

        let Some(conn) = conn else {
            return match self.mode {
                BridgeReconnectMode::AutoFallbackStandalone => match self.fallback().await {
                    Ok(engine) => {
                        engine
                            .handle_request(client_id, client_label, policy, request, cancel, on_progress)
                            .await
                    }
                    Err(err) => id.map(|id| {
                        JsonRpcResponse::err(id, ERR_INTERNAL, format!("MCP 回退启动失败：{err:#}"), None)
                    }),
                },
                BridgeReconnectMode::AttachOnly | BridgeReconnectMode::RelaunchGuiHost => {
                    id.map(|id| {
                        JsonRpcResponse::err(id, ERR_INTERNAL, "未连接到运行中的 OpenUUYC 控制中心", None)
                    })
                }
            };
        };

        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        conn.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seq, (tx, on_progress));
        if conn
            .write_tx
            .send(ClientFrame::Request { seq, request })
            .is_err()
        {
            conn.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&seq);
            return id.map(|id| JsonRpcResponse::err(id, ERR_INTERNAL, "MCP 桥接连接已断开", None));
        }

        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = conn.write_tx.send(ClientFrame::Cancel { seq });
                conn.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&seq);
                id.map(|id| JsonRpcResponse::err(id, ERR_CANCELLED, "请求已取消", None))
            }
            res = rx => match res {
                Ok(resp) => resp,
                Err(_) => id.map(|id| JsonRpcResponse::err(id, ERR_INTERNAL, "MCP 桥接响应中断", None)),
            }
        }
    }

    fn subscribe_notifications(&self) -> broadcast::Receiver<JsonRpcNotification> {
        self.notifications.subscribe()
    }

    async fn on_client_disconnected(&self, client_id: &str) {
        if let Some(engine) = self.fallback_engine.lock().await.as_ref() {
            engine.on_client_disconnected(client_id).await;
        }
    }
}

#[async_trait::async_trait]
impl RequestDispatcher for Arc<BridgeClientDispatcher> {
    async fn handle_request(
        &self,
        client_id: &str,
        client_label: &str,
        policy: &PolicyConfig,
        request: JsonRpcRequest,
        cancel: CancellationToken,
        on_progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
    ) -> Option<JsonRpcResponse> {
        (**self)
            .handle_request(client_id, client_label, policy, request, cancel, on_progress)
            .await
    }

    fn subscribe_notifications(&self) -> broadcast::Receiver<JsonRpcNotification> {
        (**self).subscribe_notifications()
    }

    async fn on_client_disconnected(&self, client_id: &str) {
        (**self).on_client_disconnected(client_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn uds_bridge_roundtrip_and_permissions() {
        let path = std::env::temp_dir().join(format!(
            "openuuyc-mcp-bridge-test-{}.sock",
            std::process::id()
        ));
        let engine = McpEngine::new_gui_hosted_with_policy(Default::default(), Default::default());
        let server =
            BridgeServer::start_on_path(path.clone(), engine, tokio::runtime::Handle::current(), true)
                .expect("start UDS bridge");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let client = BridgeClientDispatcher::construct(
            path.clone(),
            "test".into(),
            Default::default(),
            BridgeReconnectMode::AttachOnly,
        );
        assert!(client.try_dial_once(Duration::from_secs(2)).await.unwrap());
        assert!(client.is_bridge_connected());
        client.shutdown().await;
        drop(server);
        assert!(!path.exists());
    }
}
