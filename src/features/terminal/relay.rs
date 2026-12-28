//! 本机终端窗口到 GUI 终端服务的桥。
//!
//! 终端窗口是另一个进程（系统终端模拟器里的 `OpenUUYC terminal ...`），
//! 被控端又只接受一条会话，所以窗口不能自己再连一次对端。GUI 进程在
//! `127.0.0.1` 上开一个带随机令牌的通道，CLI 先在这里列出、开终端、接上；
//! GUI 没跑时 CLI 会在自己进程里起同样的私有通道，代码路径完全一致。

use super::protocol::zeroize_string;
use super::service::{self, Attach, ClientInput, LockedError, ServiceOutput};
use crate::account::{client::AuthenticatedClient, edition::Edition};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MAX_REQUEST: u64 = 64 * 1024;
const MAX_FRAME: u32 = 1024 * 1024;
pub(crate) const FRAME_OUTPUT: u8 = 1;
pub(crate) const FRAME_INPUT: u8 = 2;
pub(crate) const FRAME_RESIZE: u8 = 3;
pub(crate) const FRAME_EXIT: u8 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Endpoint {
    pub(crate) port: u16,
    pub(crate) token: String,
}

struct Server {
    clients: Arc<Mutex<[Option<Arc<AuthenticatedClient>>; 2]>>,
    stop: CancellationToken,
    done: CancellationToken,
}

fn server() -> &'static Mutex<Option<Server>> {
    static SERVER: OnceLock<Mutex<Option<Server>>> = OnceLock::new();
    SERVER.get_or_init(Mutex::default)
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|error| error.into_inner())
}

fn runtime_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Some(path.join("openuuyc"));
    }
    let mut path = std::env::temp_dir();
    #[cfg(unix)]
    {
        // 没有 XDG_RUNTIME_DIR 时退回 /tmp，文件名带上用户号，别撞到别人。
        path.push(format!("openuuyc-{}", unsafe { libc::geteuid() }));
    }
    #[cfg(not(unix))]
    path.push("openuuyc");
    Some(path)
}

fn endpoint_path() -> Option<PathBuf> {
    runtime_dir().map(|directory| directory.join("terminal-controller.json"))
}

fn prepare_directory(path: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(path)?;
    Ok(())
}

fn write_endpoint(endpoint: &Endpoint) -> Result<()> {
    use std::io::Write;
    let path = endpoint_path().context("没有可用的运行时目录")?;
    let directory = path.parent().context("运行时目录无效")?;
    prepare_directory(directory)?;
    let temporary = path.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(&serde_json::to_vec(endpoint)?)?;
    file.flush()?;
    #[cfg(windows)]
    let _ = std::fs::remove_file(&path);
    std::fs::rename(temporary, path)?;
    Ok(())
}

fn remove_endpoint(endpoint: &Endpoint) {
    let Some(path) = endpoint_path() else { return };
    let current = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Endpoint>(&bytes).ok());
    if current
        .is_some_and(|current| current.port == endpoint.port && current.token == endpoint.token)
    {
        let _ = std::fs::remove_file(path);
    }
}

pub(crate) fn read_endpoint() -> Option<Endpoint> {
    let path = endpoint_path()?;
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// GUI 登录后调用；按版本槽位登记或更新活跃客户端，互不覆盖另一版本。
pub(crate) fn ensure(client: Arc<AuthenticatedClient>) {
    let edition = client.edition();
    let mut guard = lock(server());
    if let Some(current) = guard.as_ref()
        && !current.done.is_cancelled()
    {
        lock(&current.clients)[edition.index()] = Some(client);
        return;
    }
    let clients = Arc::new(Mutex::new([None, None]));
    lock(&clients)[edition.index()] = Some(client);
    let stop = CancellationToken::new();
    let done = CancellationToken::new();
    let task_done = done.clone();
    let task_stop = stop.clone();
    let task_clients = Arc::clone(&clients);
    tokio::spawn(async move {
        let _done = task_done.drop_guard();
        if let Err(error) = serve(task_clients, task_stop).await {
            tracing::warn!(error = %format!("{error:#}"), "terminal relay stopped");
        }
    });
    *guard = Some(Server {
        clients,
        stop,
        done,
    });
}

pub(crate) async fn shutdown_edition(edition: Edition) {
    let to_stop = {
        let mut guard = lock(server());
        if let Some(current) = guard.as_ref() {
            let mut clients = lock(&current.clients);
            clients[edition.index()] = None;
            if clients.iter().all(Option::is_none) {
                drop(clients);
                guard.take()
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(server) = to_stop {
        server.stop.cancel();
        server.done.cancelled().await;
    }
}

pub(crate) async fn shutdown_all() {
    let server = lock(server()).take();
    if let Some(server) = server {
        server.stop.cancel();
        server.done.cancelled().await;
    }
}

async fn serve(
    clients: Arc<Mutex<[Option<Arc<AuthenticatedClient>>; 2]>>,
    stop: CancellationToken,
) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("监听本机终端控制通道失败")?;
    let port = listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().to_string();
    let endpoint = Endpoint {
        port,
        token: token.clone(),
    };
    write_endpoint(&endpoint)?;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue; };
                let clients = Arc::clone(&clients);
                let token = token.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, Resolver::Gui(clients), token).await {
                        tracing::debug!(error = %format!("{error:#}"), "terminal relay request ended");
                    }
                });
            }
        }
    }
    remove_endpoint(&endpoint);
    Ok(())
}

enum Resolver {
    Gui(Arc<Mutex<[Option<Arc<AuthenticatedClient>>; 2]>>),
    Private(service::Handle),
}

impl Resolver {
    async fn handle(&self, edition: Edition, device_id: &str) -> Result<service::Handle> {
        match self {
            Self::Gui(clients) => {
                let client = lock(clients)[edition.index()]
                    .as_ref()
                    .filter(|c| c.is_active())
                    .cloned()
                    .with_context(|| format!("{}尚未登录或已离线", edition.label()))?;
                service::start_for(client, device_id).await
            }
            Self::Private(handle) => {
                ensure!(handle.target == device_id, "这台设备的终端服务没有运行");
                Ok(handle.clone())
            }
        }
    }
}

async fn handle_connection(stream: TcpStream, resolver: Resolver, token: String) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    {
        let mut limited = (&mut reader).take(MAX_REQUEST);
        limited
            .read_line(&mut line)
            .await
            .context("读取终端控制请求失败")?;
    }
    ensure!(line.ends_with('\n'), "终端控制请求过长或不完整");
    let request: serde_json::Value =
        serde_json::from_str(line.trim()).context("终端控制请求不是 JSON")?;
    if request.get("token").and_then(serde_json::Value::as_str) != Some(token.as_str()) {
        let _ = write_json(
            &mut write_half,
            &serde_json::json!({"ok": false, "message": "令牌无效"}),
        )
        .await;
        bail!("终端控制令牌无效");
    }
    let edition = request
        .get("edition")
        .and_then(|value| serde_json::from_value::<Edition>(value.clone()).ok())
        .unwrap_or(Edition::Domestic);
    let device_id = request
        .get("device_id")
        .and_then(serde_json::Value::as_str)
        .context("终端控制请求缺少设备")?;
    let handle = resolver.handle(edition, device_id).await?;
    let action = request
        .get("action")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    match action {
        "list" => match handle.list().await {
            Ok(sessions) => {
                write_json(
                    &mut write_half,
                    &serde_json::json!({"ok": true, "sessions": sessions}),
                )
                .await?;
            }
            Err(error) => {
                write_error(&mut write_half, &error).await?;
            }
        },
        "shells" => match handle.shells().await {
            Ok(shells) => {
                write_json(
                    &mut write_half,
                    &serde_json::json!({"ok": true, "shells": shells}),
                )
                .await?;
            }
            Err(error) => {
                write_error(&mut write_half, &error).await?;
            }
        },
        "unlock" => {
            let mut password = request
                .get("password")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let res = handle.unlock(std::mem::take(&mut password)).await;
            zeroize_string(&mut password);
            match res {
                Ok(()) => {
                    write_json(&mut write_half, &serde_json::json!({"ok": true})).await?;
                }
                Err(error) => {
                    write_error(&mut write_half, &error).await?;
                }
            }
        }
        "kill" => {
            let session = request
                .get("session")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .context("终端结束请求缺少有效的 session 编号")?;
            match handle.kill(session).await {
                Ok(()) => {
                    write_json(&mut write_half, &serde_json::json!({"ok": true})).await?;
                }
                Err(error) => {
                    write_error(&mut write_half, &error).await?;
                }
            }
        }
        "rename" => {
            let session = request
                .get("session")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .context("终端重命名请求缺少有效的 session 编号")?;
            let name = request
                .get("name")
                .and_then(serde_json::Value::as_str)
                .context("终端重命名请求缺少新名称")?
                .to_owned();
            match handle.rename(session, name).await {
                Ok(()) => {
                    write_json(&mut write_half, &serde_json::json!({"ok": true})).await?;
                }
                Err(error) => {
                    write_error(&mut write_half, &error).await?;
                }
            }
        }
        "attach" => {
            let session = request
                .get("session")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            let name = request
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let shell = request
                .get("shell")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let cols = request
                .get("cols")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u16::try_from(value).ok())
                .unwrap_or(80);
            let rows = request
                .get("rows")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u16::try_from(value).ok())
                .unwrap_or(24);
            let elevated = request
                .get("elevated")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let attach = handle.attach(session, name, shell, cols, rows, elevated)?;
            let Attach {
                ready,
                input,
                output,
            } = attach;
            let attached = tokio::time::timeout(Duration::from_secs(45), ready)
                .await
                .context("等待对端打开终端超时")?
                .context("终端服务已停止")?;
            let attached = match attached {
                Ok(attached) => attached,
                Err(error) => {
                    write_error(&mut write_half, &error).await?;
                    return Ok(());
                }
            };
            write_json(
                &mut write_half,
                &serde_json::json!({
                    "ok": true,
                    "handle": attached.handle,
                    "name": attached.name,
                    "shell": attached.shell,
                }),
            )
            .await?;
            bridge(reader, write_half, input, output).await?;
        }
        other => bail!("未知的终端控制操作：{other}"),
    }
    Ok(())
}

async fn write_error(writer: &mut (impl AsyncWrite + Unpin), error: &anyhow::Error) -> Result<()> {
    let locked = error.downcast_ref::<LockedError>().is_some();
    write_json(
        writer,
        &serde_json::json!({
            "ok": false,
            "locked": locked,
            "message": format!("{error:#}"),
        }),
    )
    .await
}

async fn write_json(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &serde_json::Value,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn bridge(
    mut reader: BufReader<impl AsyncRead + Unpin + Send>,
    mut writer: impl AsyncWrite + Unpin + Send + 'static,
    input: mpsc::Sender<ClientInput>,
    mut output: mpsc::UnboundedReceiver<ServiceOutput>,
) -> Result<()> {
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();
    let mut output_task = tokio::spawn(async move {
        let mut done_tx = Some(done_tx);
        while let Some(output) = output.recv().await {
            match output {
                ServiceOutput::Data(data) => write_frame(&mut writer, FRAME_OUTPUT, &data).await?,
                ServiceOutput::Error(message) => {
                    let line = format!("\r\n\x1b[31m{message}\x1b[0m\r\n");
                    write_frame(&mut writer, FRAME_OUTPUT, line.as_bytes()).await?;
                }
                ServiceOutput::Exit(_) => {
                    let _ = write_frame(&mut writer, FRAME_EXIT, &[]).await;
                    if let Some(done) = done_tx.take() {
                        let _ = done.send(());
                    }
                    return Ok::<_, std::io::Error>(());
                }
            }
        }
        if let Some(done) = done_tx.take() {
            let _ = done.send(());
        }
        Ok(())
    });
    loop {
        tokio::select! {
            biased;
            _ = &mut done_rx => break,
            frame = read_frame(&mut reader) => {
                let Ok((kind, payload)) = frame else { break; };
                match kind {
                    FRAME_INPUT => {
                        if input.send(ClientInput::Data(payload)).await.is_err() {
                            break;
                        }
                    }
                    FRAME_RESIZE if payload.len() >= 4 => {
                        let cols = u16::from_le_bytes([payload[0], payload[1]]);
                        let rows = u16::from_le_bytes([payload[2], payload[3]]);
                        if input.send(ClientInput::Resize(cols, rows)).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    output_task.abort();
    let _ = (&mut output_task).await;
    Ok(())
}

pub(crate) async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    kind: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = [0u8; 5];
    header[0] = kind;
    header[1..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await
}

pub(crate) async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header).await?;
    let length = u32::from_le_bytes(header[1..].try_into().expect("四字节"));
    if length > MAX_FRAME {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "终端通道帧过大",
        ));
    }
    let mut payload = vec![0u8; length as usize];
    reader.read_exact(&mut payload).await?;
    Ok((header[0], payload))
}

/// CLI 自己起的私有通道；端口和令牌只在本进程里传递。
pub(crate) struct PrivateRelay {
    pub(crate) port: u16,
    pub(crate) token: String,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl PrivateRelay {
    pub(crate) async fn shutdown(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

pub(crate) async fn start_private(handle: service::Handle) -> Result<PrivateRelay> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("监听本机终端控制通道失败")?;
    let port = listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().to_string();
    let stop = CancellationToken::new();
    let task_stop = stop.clone();
    let task_token = token.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = task_stop.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue; };
                    let resolver = Resolver::Private(handle.clone());
                    let token = task_token.clone();
                    tokio::spawn(async move {
                        if let Err(error) = handle_connection(stream, resolver, token).await {
                            tracing::debug!(error = %format!("{error:#}"), "private terminal relay request ended");
                        }
                    });
                }
            }
        }
    });
    Ok(PrivateRelay {
        port,
        token,
        stop,
        task,
    })
}

/// 直接连 GUI 的通道；没有控制中心时返回 `None`，由调用方决定是否自己起。
pub(crate) async fn connect_gui() -> Option<(u16, String)> {
    let endpoint = read_endpoint()?;
    TcpStream::connect(("127.0.0.1", endpoint.port))
        .await
        .ok()?;
    Some((endpoint.port, endpoint.token))
}
