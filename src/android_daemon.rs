//! Android Root 被控守护进程与内嵌 WebUI HTTP API 服务。
//! 复用 OpenUUYC 的 account / protocol / transport / session / features::host 核心。
use crate::account::auth::{KeyringSessionStore, SessionStore};
use crate::account::client::AuthenticatedClient;
use crate::account::edition::Edition;
use crate::account::login::{self, LoginCommitGate, LoginProgress};
use crate::platform::android::{agent, keepalive};
use crate::session::device_session::{DeviceHandle, DeviceRuntime};
use crate::session::host_client::HostClient;
use crate::session::presence::{ActivePresence, PresenceEvent, PresenceState};
use anyhow::{Context, Result};
use qrcode::{Color as QrColor, EcLevel, QrCode};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const DEFAULT_WEBUI_ADDR: &str = "127.0.0.1:18765";
const MAX_LOG_LINES: usize = 300;
const EMBEDDED_WEBUI_HTML: &str = include_str!("../packaging/android/webroot/index.html");

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AndroidConfig {
    #[serde(default = "default_true")]
    allow_control: bool,
    #[serde(default = "default_true")]
    keep_awake: bool,
    #[serde(default = "default_true")]
    audio_enabled: bool,
    #[serde(default = "default_true")]
    clipboard_enabled: bool,
    #[serde(default = "default_true")]
    terminal_enabled: bool,
    #[serde(default = "default_edition")]
    edition: Edition,
    #[serde(default)]
    device_name: String,
}

fn default_true() -> bool {
    true
}
fn default_edition() -> Edition {
    Edition::Domestic
}

impl Default for AndroidConfig {
    fn default() -> Self {
        Self {
            allow_control: true,
            keep_awake: true,
            audio_enabled: true,
            clipboard_enabled: true,
            terminal_enabled: true,
            edition: Edition::Domestic,
            device_name: String::new(),
        }
    }
}

fn config_path() -> Result<PathBuf> {
    Ok(crate::platform::host_service::vault::root()?.join("android-config.json"))
}

fn load_config() -> AndroidConfig {
    config_path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_config(cfg: &AndroidConfig) -> Result<()> {
    let p = config_path()?;
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(p, serde_json::to_vec_pretty(cfg)?)?;
    Ok(())
}

/// 内存日志环缓冲，供 WebUI `/api/logs` 查看。
struct LogRing {
    lines: Mutex<VecDeque<String>>,
}

static LOG_RING: OnceLock<Arc<LogRing>> = OnceLock::new();

fn log_ring() -> &'static Arc<LogRing> {
    LOG_RING.get_or_init(|| {
        Arc::new(LogRing {
            lines: Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES)),
        })
    })
}

struct RingWriter;
impl std::io::Write for RingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let mut lines = log_ring().lines.lock().unwrap_or_else(|e| e.into_inner());
        for line in text.lines() {
            if !line.is_empty() {
                if lines.len() >= MAX_LOG_LINES {
                    lines.pop_front();
                }
                lines.push_back(line.to_owned());
            }
        }
        let _ = std::io::stderr().write_all(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

#[derive(Clone, Debug, Default, Serialize)]
struct QrLoginState {
    active: bool,
    status: String,
    svg: Option<String>,
    error: Option<String>,
}

struct ActiveHost {
    client: HostClient,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

struct DaemonState {
    config: Mutex<AndroidConfig>,
    online: Mutex<String>,
    warning: Mutex<Option<String>>,
    account_name: Mutex<Option<String>>,
    device_id: Mutex<Option<String>>,
    qr_state: Mutex<QrLoginState>,
    qr_cancel: Mutex<Option<CancellationToken>>,
    device_runtime: Mutex<Option<DeviceRuntime>>,
    device_handle: Mutex<Option<DeviceHandle>>,
    active_host: Mutex<Option<ActiveHost>>,
    sms_gate: tokio::sync::Mutex<login::sms::SmsGate>,
    commit_gate: LoginCommitGate,
}

impl DaemonState {
    fn new(config: AndroidConfig) -> Arc<Self> {
        Arc::new(Self {
            config: Mutex::new(config),
            online: Mutex::new("离线".into()),
            warning: Mutex::new(None),
            account_name: Mutex::new(None),
            device_id: Mutex::new(None),
            qr_state: Mutex::new(QrLoginState::default()),
            qr_cancel: Mutex::new(None),
            device_runtime: Mutex::new(None),
            device_handle: Mutex::new(None),
            active_host: Mutex::new(None),
            sms_gate: tokio::sync::Mutex::new(login::sms::SmsGate::default()),
            commit_gate: LoginCommitGate::default(),
        })
    }

    fn apply_host_settings(&self, client: &HostClient, cfg: &AndroidConfig) {
        let _ = client.host.set_allowed(cfg.allow_control);
        let mut snap = client.host.status();
        let _ = snap;
        let _ = client.host.set_clipboard_settings(crate::features::host::clipboard::Settings {
            enabled: cfg.clipboard_enabled,
            files: false,
        });
        let _ = client.host.set_terminal_allowed(cfg.terminal_enabled);
        let _ = client.host.set_audio_device(None);
        let _ = cfg.audio_enabled;
    }

    async fn ensure_device(&self) -> Result<DeviceHandle> {
        if let Some(h) = self.device_handle.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(h);
        }
        let edition = self.config.lock().unwrap_or_else(|e| e.into_inner()).edition;
        let runtime = DeviceRuntime::start(edition)?;
        let handle = runtime.handle();
        *self.device_runtime.lock().unwrap_or_else(|e| e.into_inner()) = Some(runtime);
        *self.device_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
        Ok(handle)
    }

    async fn stop_host(&self) {
        let active = self
            .active_host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(active) = active {
            active.cancel.cancel();
            active.client.host.retire();
            let _ = active.task.await;
            active.client.close().await;
        }
        *self.online.lock().unwrap_or_else(|e| e.into_inner()) = "离线".into();
    }

    async fn try_start_host(self: &Arc<Self>) -> Result<bool> {
        self.stop_host().await;
        let cfg = self.config.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let store = KeyringSessionStore::for_edition(cfg.edition)?;
        let Some(saved) = store.load()? else {
            *self.account_name.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *self.device_id.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return Ok(false);
        };
        *self.account_name.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(saved.nickname().to_owned());

        let device = self.ensure_device().await?;
        let auth = Arc::new(
            AuthenticatedClient::from_saved_session_with_device(device)
                .context("恢复已保存登录态失败")?,
        );
        *self.device_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(auth.device_id());
        let client = HostClient::from(auth);
        self.apply_host_settings(&client, &cfg);

        // 必须由后台任务完整持有 ActivePresence（其内部有 DropGuard），
        // 否则函数返回时 DropGuard 会立即取消刚建立的在线房间。
        let presence = ActivePresence::start(client.clone());
        let cancel = CancellationToken::new();
        let watcher_cancel = cancel.clone();
        let state = Arc::clone(self);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = watcher_cancel.cancelled() => break,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
                }
                while let Ok(evt) = presence.events.try_recv() {
                    match evt {
                        PresenceEvent::State(s) => {
                            let label = match s {
                                PresenceState::Connecting => "正在连接",
                                PresenceState::Online => "在线",
                                PresenceState::Reconnecting => "正在重连",
                                PresenceState::Offline => "离线",
                            };
                            *state.online.lock().unwrap_or_else(|e| e.into_inner()) = label.into();
                            if matches!(s, PresenceState::Online) {
                                *state.warning.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            }
                        }
                        PresenceEvent::Warning(w) => {
                            *state.warning.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
                        }
                        _ => {}
                    }
                }
                if presence.task.is_finished() {
                    *state.online.lock().unwrap_or_else(|e| e.into_inner()) = "离线".into();
                    break;
                }
            }
            presence.close().await;
        });
        *self.active_host.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveHost {
            client,
            cancel,
            task,
        });
        Ok(true)
    }

    fn status_json(&self) -> serde_json::Value {
        let cfg = self.config.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let host_status = self
            .active_host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|h| h.client.host.status());
        let logged_in = self
            .account_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "logged_in": logged_in,
            "account_name": *self.account_name.lock().unwrap_or_else(|e| e.into_inner()),
            "device_id": *self.device_id.lock().unwrap_or_else(|e| e.into_inner()),
            "online": *self.online.lock().unwrap_or_else(|e| e.into_inner()),
            "warning": *self.warning.lock().unwrap_or_else(|e| e.into_inner()),
            "config": cfg,
            "host": host_status,
            "agent": agent::status_snapshot(),
            "keepalive": keepalive::snapshot(),
        })
    }
}

pub fn main() -> Result<()> {
    init_tracing();
    tracing::info!("OpenUUYC Android Host v{} 启动", env!("CARGO_PKG_VERSION"));

    let bind_addr: SocketAddr = std::env::var("OPENUUYC_WEBUI_ADDR")
        .unwrap_or_else(|_| DEFAULT_WEBUI_ADDR.into())
        .parse()
        .context("解析 OPENUUYC_WEBUI_ADDR 失败")?;

    let cfg = load_config();
    keepalive::set_enabled(cfg.keep_awake);
    keepalive::start_netlink_monitor();
    agent::start(None);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()?;

    rt.block_on(async move {
        let state = DaemonState::new(cfg);
        if let Err(err) = state.try_start_host().await {
            tracing::warn!(%err, "自动恢复登录态失败，请在 WebUI 中重新登录");
            *state.warning.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{err:#}"));
        }

        let listener = TcpListener::bind(bind_addr)
            .await
            .with_context(|| format!("绑定 WebUI 端口 {bind_addr} 失败"))?;
        tracing::info!("WebUI 已监听 http://{bind_addr}");

        let stop = CancellationToken::new();
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate())?;
            let mut sigint = signal(SignalKind::interrupt())?;
            let stop_c = stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = sigterm.recv() => {},
                    _ = sigint.recv() => {},
                }
                stop_c.cancel();
            });
        }

        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let st = Arc::clone(&state);
                            tokio::spawn(async move {
                                let _ = handle_http(stream, st).await;
                            });
                        }
                        Err(e) => {
                            tracing::warn!(%e, "WebUI accept 错误");
                        }
                    }
                }
            }
        }

        tracing::info!("收到退出信号，正在清理资源");
        state.stop_host().await;
        agent::shutdown();
        keepalive::release_kernel_wakelock();
        Ok(())
    })
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("RUST_LOG")
        .unwrap_or_else(|_| EnvFilter::new("info,webrtc=warn,webrtc_ice=warn,turn=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(|| RingWriter)
        .with_ansi(false)
        .try_init();
}

async fn handle_http(mut stream: TcpStream, state: Arc<DaemonState>) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return send_response(&mut stream, "400 Bad Request", "text/plain", b"header too large").await;
        }
    };
    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_str.lines();
    let req_line = lines.next().unwrap_or_default();
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/");

    let content_len = lines
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0)
        .min(256 * 1024);
    let body_start = header_end + 4;
    while buf.len() - body_start < content_len {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = &buf[body_start..(body_start + content_len).min(buf.len())];

    if method == "OPTIONS" {
        return send_response(&mut stream, "204 No Content", "text/plain", b"").await;
    }

    match (method, path) {
        ("GET", "/" | "/index.html") => {
            send_response(&mut stream, "200 OK", "text/html; charset=utf-8", EMBEDDED_WEBUI_HTML.as_bytes()).await
        }
        ("GET", "/api/status") => {
            let data = serde_json::to_vec(&state.status_json())?;
            send_response(&mut stream, "200 OK", "application/json", &data).await
        }
        ("GET", "/api/logs") => {
            let lines: Vec<String> = log_ring()
                .lines
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .cloned()
                .collect();
            let data = serde_json::to_vec(&serde_json::json!({ "lines": lines }))?;
            send_response(&mut stream, "200 OK", "application/json", &data).await
        }
        ("GET", "/api/login/qr/status") => {
            let qr = state.qr_state.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let data = serde_json::to_vec(&qr)?;
            send_response(&mut stream, "200 OK", "application/json", &data).await
        }
        ("POST", "/api/login/qr/start") => {
            start_qr_login(Arc::clone(&state));
            send_json(&mut stream, serde_json::json!({ "ok": true })).await
        }
        ("POST", "/api/login/sms/send") => {
            let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            let country = req.get("country").and_then(|v| v.as_str()).unwrap_or("86");
            let mobile = req.get("mobile").and_then(|v| v.as_str()).unwrap_or("");
            let res = async {
                let phone = login::sms::PhoneNumber::parse(country, mobile)?;
                let mut gate = state.sms_gate.lock().await;
                gate.begin_request(std::time::Instant::now(), true)?;
                drop(gate);
                let device = state.ensure_device().await?;
                let outcome = login::sms::request_code(device, phone.clone()).await;
                if outcome.dispatched {
                    state.sms_gate.lock().await.dispatched(phone);
                }
                outcome.result?;
                anyhow::Ok(())
            }
            .await;
            match res {
                Ok(()) => send_json(&mut stream, serde_json::json!({ "ok": true })).await,
                Err(e) => send_json(&mut stream, serde_json::json!({ "ok": false, "error": format!("{e:#}") })).await,
            }
        }
        ("POST", "/api/login/sms/verify") => {
            let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            let country = req.get("country").and_then(|v| v.as_str()).unwrap_or("86");
            let mobile = req.get("mobile").and_then(|v| v.as_str()).unwrap_or("");
            let code = req.get("code").and_then(|v| v.as_str()).unwrap_or("");
            let res = async {
                let phone = login::sms::PhoneNumber::parse(country, mobile)?;
                state.sms_gate.lock().await.validate_submission(&phone, code, true)?;
                let device = state.ensure_device().await?;
                let prepared = login::sms::prepare_login(
                    device,
                    state.commit_gate.clone(),
                    phone,
                    code.to_owned(),
                    |_| {},
                )
                .await?;
                prepared.commit()?;
                state.try_start_host().await?;
                anyhow::Ok(())
            }
            .await;
            match res {
                Ok(()) => send_json(&mut stream, serde_json::json!({ "ok": true })).await,
                Err(e) => send_json(&mut stream, serde_json::json!({ "ok": false, "error": format!("{e:#}") })).await,
            }
        }
        ("POST", "/api/logout") => {
            state.stop_host().await;
            let edition = state.config.lock().unwrap_or_else(|e| e.into_inner()).edition;
            let _ = KeyringSessionStore::for_edition(edition).and_then(|s| s.clear());
            *state.account_name.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *state.device_id.lock().unwrap_or_else(|e| e.into_inner()) = None;
            send_json(&mut stream, serde_json::json!({ "ok": true })).await
        }
        ("POST", "/api/settings") => {
            let patch: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            let cfg = {
                let mut c = state.config.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(v) = patch.get("allow_control").and_then(|v| v.as_bool()) {
                    c.allow_control = v;
                }
                if let Some(v) = patch.get("keep_awake").and_then(|v| v.as_bool()) {
                    c.keep_awake = v;
                    keepalive::set_enabled(v);
                }
                if let Some(v) = patch.get("audio_enabled").and_then(|v| v.as_bool()) {
                    c.audio_enabled = v;
                }
                if let Some(v) = patch.get("clipboard_enabled").and_then(|v| v.as_bool()) {
                    c.clipboard_enabled = v;
                }
                if let Some(v) = patch.get("terminal_enabled").and_then(|v| v.as_bool()) {
                    c.terminal_enabled = v;
                }
                let _ = save_config(&c);
                c.clone()
            };
            if let Some(active) = state.active_host.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                state.apply_host_settings(&active.client, &cfg);
            }
            send_json(&mut stream, serde_json::json!({ "ok": true, "config": cfg })).await
        }
        ("POST", "/api/action") => {
            let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            let action = req.get("action").and_then(|v| v.as_str()).unwrap_or("");
            match action {
                "reconnect" => {
                    crate::platform::suspend::bump_epoch("webui_manual_reconnect");
                }
                "restart_agent" => {
                    agent::restart();
                }
                "screen_off" => {
                    let _ = agent::set_screen_power(true);
                }
                "screen_on" => {
                    let _ = agent::set_screen_power(false);
                }
                "wake" => {
                    let _ = agent::wake_screen();
                }
                "disconnect" => {
                    if let Some(active) = state.active_host.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                        && let Some(id) = active.client.host.status().disconnect_target()
                    {
                        let _ = active.client.host.disconnect_session(id);
                    }
                }
                _ => {
                    return send_json(&mut stream, serde_json::json!({ "ok": false, "error": "未知操作" })).await;
                }
            }
            send_json(&mut stream, serde_json::json!({ "ok": true })).await
        }
        _ => send_response(&mut stream, "404 Not Found", "text/plain", b"not found").await,
    }
}

fn start_qr_login(state: Arc<DaemonState>) {
    if let Some(old) = state.qr_cancel.lock().unwrap_or_else(|e| e.into_inner()).take() {
        old.cancel();
    }
    let cancel = CancellationToken::new();
    *state.qr_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(cancel.clone());
    *state.qr_state.lock().unwrap_or_else(|e| e.into_inner()) = QrLoginState {
        active: true,
        status: "正在生成二维码…".into(),
        svg: None,
        error: None,
    };

    tokio::spawn(async move {
        let device = match state.ensure_device().await {
            Ok(d) => d,
            Err(e) => {
                *state.qr_state.lock().unwrap_or_else(|e| e.into_inner()) = QrLoginState {
                    active: false,
                    status: "初始化失败".into(),
                    svg: None,
                    error: Some(format!("{e:#}")),
                };
                return;
            }
        };
        let state_cb = Arc::clone(&state);
        let fut = login::prepare_login_with_progress(device, move |p| {
            let mut st = state_cb.qr_state.lock().unwrap_or_else(|e| e.into_inner());
            match p {
                LoginProgress::QrReady(url) => {
                    let svg_str = QrCode::with_error_correction_level(url.as_bytes(), EcLevel::L)
                        .ok()
                        .map(|c| render_qr_svg(&c));
                    st.svg = svg_str;
                    st.status = "请使用 UU 远程 App 扫码".into();
                }
                LoginProgress::WaitingForScan => st.status = "等待扫码…".into(),
                LoginProgress::Scanned => st.status = "已扫码，请在手机上确认".into(),
                LoginProgress::CanceledRefreshing => st.status = "已取消，正在刷新二维码…".into(),
                LoginProgress::Confirmed => st.status = "已确认，正在上线…".into(),
                LoginProgress::ValidatingSavedSession => st.status = "正在校验已有登录态…".into(),
                _ => {}
            }
        });
        tokio::select! {
            _ = cancel.cancelled() => {},
            res = fut => {
                match res.and_then(|p| p.commit()) {
                    Ok(_) => {
                        let _ = state.try_start_host().await;
                        *state.qr_state.lock().unwrap_or_else(|e| e.into_inner()) = QrLoginState {
                            active: false,
                            status: "登录成功".into(),
                            svg: None,
                            error: None,
                        };
                    }
                    Err(e) => {
                        *state.qr_state.lock().unwrap_or_else(|e| e.into_inner()) = QrLoginState {
                            active: false,
                            status: "登录失败".into(),
                            svg: None,
                            error: Some(format!("{e:#}")),
                        };
                    }
                }
            }
        }
    });
}

async fn send_json(stream: &mut TcpStream, val: serde_json::Value) -> Result<()> {
    let data = serde_json::to_vec(&val)?;
    send_response(stream, "200 OK", "application/json", &data).await
}

fn render_qr_svg(code: &QrCode) -> String {
    let width = code.width();
    let quiet = 4usize;
    let total = width + quiet * 2;
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {total} {total}\" width=\"220\" height=\"220\" shape-rendering=\"crispEdges\"><rect width=\"{total}\" height=\"{total}\" fill=\"#fff\"/><path fill=\"#000\" d=\""
    );
    let colors = code.to_colors();
    for y in 0..width {
        for x in 0..width {
            if colors[y * width + x] == QrColor::Dark {
                svg.push_str(&format!("M{},{}h1v1h-1z", x + quiet, y + quiet));
            }
        }
    }
    svg.push_str("\"/></svg>");
    svg
}

async fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Content-Type\r\nAccess-Control-Allow-Methods: GET,POST,OPTIONS\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}
