//! OpenUUYC 的 DRM/KMS 采屏辅助程序：以 `CAP_SYS_ADMIN` 权限按需运行。
//!
//! 它只做两件事：验证对端是否拥有当前座位上的活动图形会话（或处于登录界面的
//! `openuuyc` 服务进程），然后按对端指定的 DRM 连接器导出当前主平面的 DMA-BUF
//! 文件描述符。自身不解码像素、不联网、不注入输入。
mod peer;

use anyhow::{Context, Result};
use openuuyc_kms::drm::{DirectGrabber, ExportOutcome, has_cap_sys_admin};
use openuuyc_kms::protocol::{self, DEFAULT_SOCKET, Reply, Request};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SOCKET_MODE: u32 = 0o666;
const STOP_POLL: Duration = Duration::from_millis(200);
const MAX_CONNECTIONS: usize = 16;
const MAX_PER_UID: usize = 4;
/// 会话/权限复验周期：即使客户端长连接不挂断，用户登出或切走会话最多 2 秒即断开。
const REAUTH_INTERVAL: Duration = Duration::from_secs(2);
/// 无任何请求也没有活跃连接后自动退出，等待下次套接字激活拉起。
const IDLE_EXIT: Duration = Duration::from_secs(60);
const EXIT_ERROR: i32 = 1;

fn main() {
    let socket = match socket_path() {
        Ok(socket) => socket,
        Err(error) => fail(error),
    };
    let listener = match listen(&socket) {
        Ok(listener) => listener,
        Err(error) => fail(error),
    };
    let socket = listening_on(&listener).unwrap_or(socket);
    if has_cap_sys_admin() {
        note(&format!("已就绪，监听 {socket}（CAP_SYS_ADMIN 已开启）"));
    } else {
        note(&format!(
            "已就绪，监听 {socket}，但缺少 CAP_SYS_ADMIN：只能枚举连接器，无法导出 framebuffer"
        ));
    }

    watch_signals();
    let slots = Arc::new(Slots::new(MAX_CONNECTIONS, MAX_PER_UID));
    let mut connections = 0u64;
    let mut idle_since = Instant::now();
    loop {
        if stopping() {
            break;
        }
        if !wait_readable(&listener, STOP_POLL) {
            if slots.live() == 0 && idle_since.elapsed() >= IDLE_EXIT {
                note("空闲超时，退出");
                break;
            }
            continue;
        }
        idle_since = Instant::now();
        match listener.accept() {
            Ok((stream, _)) => {
                let credentials = match peer::credentials(&stream) {
                    Ok(credentials) => credentials,
                    Err(error) => {
                        note(&format!("新连接无法识别：{error:#}"));
                        continue;
                    }
                };
                let slot = match slots.acquire(credentials.uid) {
                    Ok(slot) => slot,
                    Err(full) => {
                        note(&format!("拒绝 uid {} 的连接：{}", credentials.uid, full));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                        let _ = protocol::send_reply(&stream, &Reply::error(full), &[]);
                        continue;
                    }
                };
                connections += 1;
                let id = connections;
                let spawned = std::thread::Builder::new()
                    .name(format!("kms-client-{id}"))
                    .spawn(move || {
                        let _slot = slot;
                        serve(id, stream, credentials);
                    });
                if let Err(error) = spawned {
                    note(&format!("无法处理连接 {id}：{error}"));
                }
            }
            Err(error) => {
                if stopping() {
                    break;
                }
                note(&format!("接受连接失败：{error}"));
                std::thread::sleep(STOP_POLL);
            }
        }
    }
    note("已退出");
}

fn serve(id: u64, stream: UnixStream, credentials: peer::Credentials) {
    let session = match peer::authorize(&credentials) {
        Ok(session) => session,
        Err(error) => {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = protocol::send_reply(&stream, &Reply::error(error), &[]);
            return;
        }
    };
    let _ = stream.set_read_timeout(Some(REAUTH_INTERVAL));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let mut last_auth = Instant::now();
    let mut grabber: Option<DirectGrabber> = None;
    let mut logged_grab = false;

    loop {
        if stopping() {
            break;
        }
        if last_auth.elapsed() >= REAUTH_INTERVAL {
            if let Err(error) = peer::authorize(&credentials) {
                note(&format!(
                    "连接 {id} 会话已失效，停止采集（uid={}：{error:#}）",
                    credentials.uid
                ));
                let _ = protocol::send_reply(&stream, &Reply::error(error), &[]);
                break;
            }
            last_auth = Instant::now();
        }
        let request = match protocol::recv_request(&stream) {
            Ok(Some(request)) => request,
            Ok(None) => break,
            Err(error) => {
                if let Some(io) = error.downcast_ref::<std::io::Error>()
                    && matches!(
                        io.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    )
                {
                    continue;
                }
                note(&format!("连接 {id} 读取失败：{error:#}"));
                break;
            }
        };
        if let Err(error) = peer::authorize(&credentials) {
            let _ = protocol::send_reply(&stream, &Reply::error(error), &[]);
            break;
        }
        last_auth = Instant::now();

        if grabber.is_none() {
            match DirectGrabber::open() {
                Ok(opened) => grabber = Some(opened),
                Err(error) => {
                    let _ = protocol::send_reply(&stream, &Reply::error(error), &[]);
                    continue;
                }
            }
        }
        let active = grabber.as_mut().expect("grabber initialized");
        let send_result = match request {
            Request::Ping => {
                let reply = Reply::Pong {
                    cards: active.card_count(),
                };
                protocol::send_reply(&stream, &reply, &[])
            }
            Request::Grab {
                connector,
                last_fb_id,
            } => {
                if !logged_grab {
                    logged_grab = true;
                    note(&format!(
                        "放行 pid={} uid={} gid={} 会话={session} 开始抓取 {connector}",
                        credentials.pid, credentials.uid, credentials.gid
                    ));
                }
                match active.grab(&connector, last_fb_id) {
                    Ok(ExportOutcome::Unchanged(fb_id)) => {
                        protocol::send_reply(&stream, &Reply::Unchanged { fb_id }, &[])
                    }
                    Ok(ExportOutcome::Frame(frame)) => {
                        let fds: Vec<i32> =
                            frame.objects.iter().map(|(fd, _)| fd.as_raw_fd()).collect();
                        let object_sizes: Vec<u64> =
                            frame.objects.iter().map(|(_, size)| *size).collect();
                        let reply = Reply::Frame {
                            fb_id: frame.fb_id,
                            width: frame.width,
                            height: frame.height,
                            format: frame.format,
                            modifier: frame.modifier,
                            rotation: frame.rotation,
                            object_sizes,
                            planes: frame.planes,
                        };
                        protocol::send_reply(&stream, &reply, &fds)
                    }
                    Err(error) => protocol::send_reply(&stream, &Reply::error(error), &[]),
                }
            }
        };
        if let Err(error) = send_result {
            note(&format!("连接 {id} 应答失败：{error:#}"));
            break;
        }
    }
}

struct Slots {
    total: usize,
    per_uid: usize,
    by_uid: Mutex<BTreeMap<u32, usize>>,
}

impl Slots {
    fn new(total: usize, per_uid: usize) -> Self {
        Self {
            total,
            per_uid,
            by_uid: Mutex::new(BTreeMap::new()),
        }
    }

    fn acquire(self: &Arc<Self>, uid: u32) -> Result<Slot, String> {
        let mut by_uid = self.by_uid.lock().unwrap_or_else(|e| e.into_inner());
        if by_uid.values().sum::<usize>() >= self.total {
            return Err(format!("KMS 辅助程序忙：同时连接数已达上限（{MAX_CONNECTIONS}）"));
        }
        let mine = by_uid.entry(uid).or_default();
        if *mine >= self.per_uid {
            return Err(format!("KMS 辅助程序忙：该用户已开满 {MAX_PER_UID} 条连接"));
        }
        *mine += 1;
        Ok(Slot {
            slots: Arc::clone(self),
            uid,
        })
    }

    fn live(&self) -> usize {
        self.by_uid
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .sum()
    }
}

struct Slot {
    slots: Arc<Slots>,
    uid: u32,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut by_uid = self.slots.by_uid.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = by_uid.get_mut(&self.uid) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                by_uid.remove(&self.uid);
            }
        }
    }
}

fn wait_readable(listener: &UnixListener, timeout: Duration) -> bool {
    let mut pollfd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pollfd` 指向本栈变量且数量为 1。
    let ready = unsafe { libc::poll(&mut pollfd, 1, timeout.as_millis() as libc::c_int) };
    ready > 0 && pollfd.revents & libc::POLLIN != 0
}

fn socket_path() -> Result<String> {
    let mut args = std::env::args().skip(1);
    match args.next() {
        None => Ok(DEFAULT_SOCKET.to_owned()),
        Some(arg) if arg == "--socket" => args.next().context("--socket 后面要跟路径"),
        Some(other) => anyhow::bail!("无法识别的参数：{other}"),
    }
}

fn listen(path: &str) -> Result<UnixListener> {
    if activated() {
        note("由 systemd 套接字激活启动");
        // SAFETY: `LISTEN_FDS/LISTEN_PID` 表明父进程已把监听套接字放到 fd 3 上。
        return Ok(unsafe {
            use std::os::fd::FromRawFd;
            UnixListener::from_raw_fd(3)
        });
    }
    let path = std::path::Path::new(path);
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("无法创建 {}", directory.display()))?;
    }
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(error).context("无法清理旧的套接字");
        }
        _ => {}
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("无法监听 {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))
        .context("无法设置套接字权限")?;
    Ok(listener)
}

fn listening_on(listener: &UnixListener) -> Option<String> {
    Some(listener.local_addr().ok()?.as_pathname()?.display().to_string())
}

fn activated() -> bool {
    let pid = std::env::var("LISTEN_PID")
        .ok()
        .and_then(|v| v.parse::<u32>().ok());
    let fds = std::env::var("LISTEN_FDS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok());
    pid == Some(std::process::id()) && fds.unwrap_or(0) >= 1
}

static STOPPING: AtomicBool = AtomicBool::new(false);

fn stopping() -> bool {
    STOPPING.load(Ordering::Acquire)
}

fn watch_signals() {
    extern "C" fn on_signal(_: libc::c_int) {
        STOPPING.store(true, Ordering::Release);
    }
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: signal handler 仅写一个原子布尔量，异步信号安全。
        unsafe {
            libc::signal(signal, on_signal as *const () as libc::sighandler_t);
        }
    }
}

fn note(message: &str) {
    eprintln!("openuuyc-kms: {message}");
}

fn fail(error: anyhow::Error) -> ! {
    note(&format!("{error:#}"));
    std::process::exit(EXIT_ERROR)
}
