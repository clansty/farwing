//! 与 Java `capture-agent.dex` 之间的抽象命名空间 Unix Domain Socket 通信中心。
//! 负责拉起/守护代理进程（优先降权 UID 2000 shell，失败回退 UID 0 root），
//! 并分发显示信息、硬编视频帧、原始 PCM 音频、剪贴板事件以及控制命令。
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

// Agent -> Rust
const EVT_DISPLAY_INFO: u8 = 0x01;
const EVT_VIDEO_FRAME: u8 = 0x02;
const EVT_AUDIO_PCM: u8 = 0x03;
const EVT_CLIPBOARD_TEXT: u8 = 0x04;
const EVT_STATUS: u8 = 0x05;

// Rust -> Agent
const CMD_START_VIDEO: u8 = 0x10;
const CMD_STOP_VIDEO: u8 = 0x11;
const CMD_SET_BITRATE: u8 = 0x12;
const CMD_REQUEST_KEYFRAME: u8 = 0x13;
const CMD_START_AUDIO: u8 = 0x14;
const CMD_STOP_AUDIO: u8 = 0x15;
const CMD_TOUCH_FRAME: u8 = 0x16;
const CMD_KEY_EVENT: u8 = 0x17;
const CMD_TEXT_COMMIT: u8 = 0x18;
const CMD_MOUSE_EVENT: u8 = 0x19;
const CMD_SET_CLIPBOARD: u8 = 0x1A;
const CMD_SET_SCREEN_POWER: u8 = 0x1B;
const CMD_WAKE_SCREEN: u8 = 0x1C;
const CMD_SET_KEEP_AWAKE: u8 = 0x1D;
const CMD_PING: u8 = 0x1E;

pub(crate) const CAP_H264_HW: u32 = 1 << 0;
pub(crate) const CAP_HEVC_HW: u32 = 1 << 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct DisplaySnapshot {
    pub width: u32,
    pub height: u32,
    pub rotation: u32,
    pub fps: u32,
    pub hw_caps: u32,
}

impl Default for DisplaySnapshot {
    fn default() -> Self {
        Self {
            width: 1080,
            height: 2400,
            rotation: 0,
            fps: 60,
            hw_caps: CAP_H264_HW,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EncodedVideoPacket {
    pub codec: u8,
    pub keyframe: bool,
    pub rotation: u16,
    pub width: u32,
    pub height: u32,
    pub pts_us: i64,
    pub data: Arc<Vec<u8>>,
    pub received_at: Instant,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct AgentStatusSnapshot {
    pub connected: bool,
    pub uid: i32,
    pub pid: i32,
    pub display: DisplaySnapshot,
    pub screen_off: bool,
    pub video_frames: u64,
    pub audio_blocks: u64,
    pub restarts: u64,
    pub last_error: Option<String>,
}

type AudioCallback = Arc<dyn Fn(u32, u8, u8, &[u8]) + Send + Sync>;
type ClipboardCallback = Arc<dyn Fn(String) + Send + Sync>;

struct VideoSlot {
    queue: std::collections::VecDeque<EncodedVideoPacket>,
    closed: bool,
    waiting_keyframe: bool,
}

struct HubInner {
    dex_path: Mutex<Option<PathBuf>>,
    writer: Mutex<Option<UnixStream>>,
    display_tx: watch::Sender<DisplaySnapshot>,
    display_rx: watch::Receiver<DisplaySnapshot>,
    video: (Mutex<VideoSlot>, std::sync::Condvar),
    audio_cb: Mutex<Option<AudioCallback>>,
    clipboard_cb: Mutex<Option<ClipboardCallback>>,
    last_clipboard: Mutex<String>,
    connected: AtomicBool,
    agent_uid: AtomicI32,
    agent_pid: AtomicI32,
    screen_off: AtomicBool,
    video_frames: AtomicU64,
    audio_blocks: AtomicU64,
    restarts: AtomicU64,
    last_error: Mutex<Option<String>>,
    stop_flag: AtomicBool,
    restart_signal: AtomicBool,
    child: Mutex<Option<Child>>,
    active_video_cfg: Mutex<Option<(u8, i32, i32, i32, i32, u8)>>,
    last_keyframe_ms: AtomicU64,
    mono_origin: Instant,
}

static HUB: OnceLock<Arc<HubInner>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);

fn hub() -> &'static Arc<HubInner> {
    HUB.get_or_init(|| {
        let (display_tx, display_rx) = watch::channel(DisplaySnapshot::default());
        Arc::new(HubInner {
            dex_path: Mutex::new(None),
            writer: Mutex::new(None),
            display_tx,
            display_rx,
            video: (
                Mutex::new(VideoSlot {
                    queue: std::collections::VecDeque::with_capacity(16),
                    closed: false,
                    waiting_keyframe: false,
                }),
                std::sync::Condvar::new(),
            ),
            audio_cb: Mutex::new(None),
            clipboard_cb: Mutex::new(None),
            last_clipboard: Mutex::new(String::new()),
            connected: AtomicBool::new(false),
            agent_uid: AtomicI32::new(-1),
            agent_pid: AtomicI32::new(-1),
            screen_off: AtomicBool::new(false),
            video_frames: AtomicU64::new(0),
            audio_blocks: AtomicU64::new(0),
            restarts: AtomicU64::new(0),
            last_error: Mutex::new(None),
            stop_flag: AtomicBool::new(false),
            restart_signal: AtomicBool::new(false),
            child: Mutex::new(None),
            active_video_cfg: Mutex::new(None),
            last_keyframe_ms: AtomicU64::new(0),
            mono_origin: Instant::now(),
        })
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 定位 `capture-agent.dex`：环境变量优先，其次二进制同目录 `capture-agent.dex`。
pub(crate) fn resolve_dex_path() -> PathBuf {
    if let Some(p) = std::env::var_os("OPENUUYC_AGENT_DEX") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("capture-agent.dex");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from("/data/adb/modules/openuuyc_host/bin/capture-agent.dex")
}

/// 启动并守护 Agent 连接（幂等）。
pub(crate) fn start(dex_path: Option<PathBuf>) {
    let h = hub();
    if let Some(path) = dex_path {
        *lock(&h.dex_path) = Some(path);
    } else if lock(&h.dex_path).is_none() {
        *lock(&h.dex_path) = Some(resolve_dex_path());
    }
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    h.stop_flag.store(false, Ordering::Release);
    let spawned = std::thread::Builder::new()
        .name("android-agent-sup".into())
        .spawn(supervisor_loop);
    if let Err(error) = spawned {
        STARTED.store(false, Ordering::Release);
        tracing::error!(%error, "无法启动 Agent 守护线程");
    }
}

pub(crate) fn restart() {
    let h = hub();
    h.restart_signal.store(true, Ordering::Release);
    kill_child(h);
    *lock(&h.writer) = None;
}

pub(crate) fn shutdown() {
    let h = hub();
    h.stop_flag.store(true, Ordering::Release);
    let _ = send_frame(CMD_SET_SCREEN_POWER, &[0]);
    let _ = send_frame(CMD_SET_KEEP_AWAKE, &[0]);
    kill_child(h);
    *lock(&h.writer) = None;
}

pub(crate) fn is_connected() -> bool {
    hub().connected.load(Ordering::Acquire)
}

pub(crate) fn display() -> DisplaySnapshot {
    *hub().display_rx.borrow()
}

pub(crate) fn subscribe_display() -> watch::Receiver<DisplaySnapshot> {
    hub().display_rx.clone()
}

pub(crate) fn status_snapshot() -> AgentStatusSnapshot {
    let h = hub();
    AgentStatusSnapshot {
        connected: h.connected.load(Ordering::Acquire),
        uid: h.agent_uid.load(Ordering::Acquire),
        pid: h.agent_pid.load(Ordering::Acquire),
        display: display(),
        screen_off: h.screen_off.load(Ordering::Acquire),
        video_frames: h.video_frames.load(Ordering::Acquire),
        audio_blocks: h.audio_blocks.load(Ordering::Acquire),
        restarts: h.restarts.load(Ordering::Acquire),
        last_error: lock(&h.last_error).clone(),
    }
}

pub(crate) fn set_audio_callback(cb: Option<AudioCallback>) {
    *lock(&hub().audio_cb) = cb;
}

pub(crate) fn set_clipboard_callback(cb: Option<ClipboardCallback>) {
    *lock(&hub().clipboard_cb) = cb;
}

pub(crate) fn last_clipboard() -> String {
    lock(&hub().last_clipboard).clone()
}

pub(crate) fn clear_video_queue() {
    let (mutex, _) = &hub().video;
    let mut slot = lock(mutex);
    slot.queue.clear();
    slot.waiting_keyframe = false;
}

pub(crate) fn next_video_packet(timeout: Duration) -> Option<EncodedVideoPacket> {
    let (mutex, condvar) = &hub().video;
    let mut slot = lock(mutex);
    if let Some(pkt) = slot.queue.pop_front() {
        return Some(pkt);
    }
    let (mut slot, _) = condvar
        .wait_timeout_while(slot, timeout, |s| s.queue.is_empty() && !s.closed)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    slot.queue.pop_front()
}

fn send_frame(cmd: u8, payload: &[u8]) -> Result<()> {
    let h = hub();
    let mut guard = lock(&h.writer);
    let Some(stream) = guard.as_mut() else {
        bail!("Android 采集代理尚未连接");
    };
    let len = payload.len() as u32;
    let mut header = [0u8; 5];
    header[..4].copy_from_slice(&len.to_be_bytes());
    header[4] = cmd;
    if let Err(err) = stream.write_all(&header).and_then(|_| {
        if payload.is_empty() {
            Ok(())
        } else {
            stream.write_all(payload)
        }
    }).and_then(|_| stream.flush())
    {
        *guard = None;
        return Err(err).context("写入 Android 采集代理失败");
    }
    Ok(())
}

pub(crate) fn start_video(
    codec: u8,
    width: i32,
    height: i32,
    fps: i32,
    bitrate_bps: i32,
    proj_orientation: u8,
) -> Result<()> {
    let orient = proj_orientation & 3;
    *lock(&hub().active_video_cfg) = Some((codec, width, height, fps, bitrate_bps, orient));
    let mut buf = [0u8; 18];
    buf[0] = codec;
    buf[1..5].copy_from_slice(&width.to_be_bytes());
    buf[5..9].copy_from_slice(&height.to_be_bytes());
    buf[9..13].copy_from_slice(&fps.to_be_bytes());
    buf[13..17].copy_from_slice(&bitrate_bps.to_be_bytes());
    buf[17] = orient;
    send_frame(CMD_START_VIDEO, &buf)
}

pub(crate) fn stop_video() -> Result<()> {
    *lock(&hub().active_video_cfg) = None;
    clear_video_queue();
    send_frame(CMD_STOP_VIDEO, &[])
}

pub(crate) fn set_bitrate(bitrate_bps: i32) -> Result<()> {
    if let Some(cfg) = lock(&hub().active_video_cfg).as_mut() {
        cfg.4 = bitrate_bps;
    }
    send_frame(CMD_SET_BITRATE, &bitrate_bps.to_be_bytes())
}

pub(crate) fn request_keyframe() -> Result<()> {
    let h = hub();
    let now_ms = h.mono_origin.elapsed().as_millis() as u64 + 1;
    let prev = h.last_keyframe_ms.load(Ordering::Acquire);
    // 400ms 节流，防止 IDR 尚未产出前连续轰炸关键帧请求。
    if prev != 0 && now_ms.saturating_sub(prev) < 400 {
        return Ok(());
    }
    if h.last_keyframe_ms
        .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }
    send_frame(CMD_REQUEST_KEYFRAME, &[])
}

pub(crate) fn start_audio() -> Result<()> {
    send_frame(CMD_START_AUDIO, &[])
}

pub(crate) fn stop_audio() -> Result<()> {
    send_frame(CMD_STOP_AUDIO, &[])
}

/// 触控帧：action 1=down 2=move 3=up 4=cancel；points=(id, x_norm, y_norm, pressure)。
pub(crate) fn send_touch_frame(action: u8, points: &[(i32, f32, f32, f32)]) -> Result<()> {
    let count = points.len().min(10);
    let mut buf = Vec::with_capacity(2 + count * 16);
    buf.push(action);
    buf.push(count as u8);
    for &(id, x, y, p) in &points[..count] {
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(&x.to_be_bytes());
        buf.extend_from_slice(&y.to_be_bytes());
        buf.extend_from_slice(&p.to_be_bytes());
    }
    send_frame(CMD_TOUCH_FRAME, &buf)
}

pub(crate) fn send_key_event(keycode: i32, action: u8, meta: i32) -> Result<()> {
    let mut buf = [0u8; 9];
    buf[0..4].copy_from_slice(&keycode.to_be_bytes());
    buf[4] = action;
    buf[5..9].copy_from_slice(&meta.to_be_bytes());
    send_frame(CMD_KEY_EVENT, &buf)
}

pub(crate) fn send_text_commit(text: &str) -> Result<()> {
    send_frame(CMD_TEXT_COMMIT, text.as_bytes())
}

pub(crate) fn send_mouse_event(
    action: u8,
    x_norm: f32,
    y_norm: f32,
    button_state: i32,
    vscroll: f32,
    hscroll: f32,
) -> Result<()> {
    let mut buf = [0u8; 21];
    buf[0] = action;
    buf[1..5].copy_from_slice(&x_norm.to_be_bytes());
    buf[5..9].copy_from_slice(&y_norm.to_be_bytes());
    buf[9..13].copy_from_slice(&button_state.to_be_bytes());
    buf[13..17].copy_from_slice(&vscroll.to_be_bytes());
    buf[17..21].copy_from_slice(&hscroll.to_be_bytes());
    send_frame(CMD_MOUSE_EVENT, &buf)
}

pub(crate) fn set_clipboard(text: &str) -> Result<()> {
    *lock(&hub().last_clipboard) = text.to_owned();
    send_frame(CMD_SET_CLIPBOARD, text.as_bytes())
}

pub(crate) fn set_screen_power(off: bool) -> Result<()> {
    let res = send_frame(CMD_SET_SCREEN_POWER, &[u8::from(off)]);
    if res.is_ok() {
        hub().screen_off.store(off, Ordering::Release);
    }
    res
}

pub(crate) fn wake_screen() -> Result<()> {
    send_frame(CMD_WAKE_SCREEN, &[])
}

pub(crate) fn set_keep_awake(enabled: bool) {
    let _ = send_frame(CMD_SET_KEEP_AWAKE, &[u8::from(enabled)]);
}

fn bind_abstract_uds(name: &str) -> Result<UnixListener> {
    use std::os::unix::io::FromRawFd;
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        bail!("创建 UDS 失败: {}", std::io::Error::last_os_error());
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let name_bytes = name.as_bytes();
    if name_bytes.len() + 2 > addr.sun_path.len() {
        unsafe { libc::close(fd) };
        bail!("UDS 名称过长");
    }
    addr.sun_path[0] = 0; // Linux 抽象命名空间
    for (i, b) in name_bytes.iter().enumerate() {
        addr.sun_path[i + 1] = *b as libc::c_char;
    }
    let sock_len = (std::mem::size_of::<libc::sa_family_t>() + 1 + name_bytes.len()) as libc::socklen_t;
    let rc = unsafe {
        libc::bind(fd, (&addr as *const libc::sockaddr_un).cast(), sock_len)
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        bail!("绑定抽象 UDS @{name} 失败: {err}");
    }
    if unsafe { libc::listen(fd, 2) } < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        bail!("监听抽象 UDS 失败: {err}");
    }
    let listener = unsafe { UnixListener::from_raw_fd(fd) };
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn spawn_agent_process(dex_path: &Path, uds_name: &str, as_shell_uid: bool) -> Result<Child> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new("/system/bin/app_process");
    cmd.env("CLASSPATH", dex_path.as_os_str())
        .arg("/")
        .arg("--nice-name=openuuyc_agent")
        .arg("ren.onekb.openuuyc.agent.AgentMain")
        .arg(uds_name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if as_shell_uid {
        // Android 12+ 的 REMOTE_SUBMIX 与 ClipboardManager 对 com.android.shell (UID 2000) 有专门白名单，
        // 反而经常拒绝 UID 0；必须在 setgid/setuid 之前调用 setgroups（std 的 uid()/gid() 会在 pre_exec 之前执行）。
        const SHELL_GROUPS: [libc::gid_t; 12] = [
            2000, 1004, 1007, 1011, 1015, 1028, 3001, 3002, 3003, 3006, 3009, 3011,
        ];
        unsafe {
            cmd.pre_exec(|| {
                if libc::setgroups(SHELL_GROUPS.len() as _, SHELL_GROUPS.as_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setgid(2000) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setuid(2000) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn()
        .with_context(|| format!("启动 app_process (uid={}) 失败", if as_shell_uid { 2000 } else { 0 }))
}

fn kill_child(h: &HubInner) {
    if let Some(mut child) = lock(&h.child).take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn stage_dex_for_shell(src: &Path) -> Result<PathBuf> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    let dst = PathBuf::from("/data/local/tmp/openuuyc-capture-agent.dex");
    let tmp = PathBuf::from("/data/local/tmp/openuuyc-capture-agent.dex.tmp");
    std::fs::copy(src, &tmp).with_context(|| format!("复制 DEX 到 {} 失败", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    if let Ok(c_path) = CString::new(tmp.as_os_str().as_bytes()) {
        // 设为 shell:shell 避免 /data/adb(0700 root:root) 导致 UID 2000 读取 DEX 报 EACCES。
        unsafe { libc::chown(c_path.as_ptr(), 2000, 2000) };
    }
    std::fs::rename(&tmp, &dst).with_context(|| format!("重命名 DEX 到 {} 失败", dst.display()))?;
    Ok(dst)
}

fn supervisor_loop() {
    let h = hub();
    let uds_name = format!("openuuyc_agent_{}", std::process::id());
    let listener = match bind_abstract_uds(&uds_name) {
        Ok(l) => l,
        Err(error) => {
            *lock(&h.last_error) = Some(format!("{error:#}"));
            tracing::error!(%error, "Android Agent 监听器启动失败");
            return;
        }
    };

    let mut try_shell_uid = true;
    while !h.stop_flag.load(Ordering::Acquire) {
        h.restart_signal.store(false, Ordering::Release);
        let dex_path = lock(&h.dex_path)
            .clone()
            .unwrap_or_else(resolve_dex_path);
        if !dex_path.exists() {
            let msg = format!("找不到采集代理 DEX: {}", dex_path.display());
            *lock(&h.last_error) = Some(msg.clone());
            tracing::warn!("{msg}");
            std::thread::sleep(Duration::from_secs(3));
            continue;
        }

        // UID 2000 无法穿越 /data/adb(0700 root:root)，启动 shell Agent 前先原子复制到 /data/local/tmp。
        let launch_dex = if try_shell_uid {
            match stage_dex_for_shell(&dex_path) {
                Ok(p) => p,
                Err(error) => {
                    tracing::warn!(%error, "复制 DEX 到 /data/local/tmp 失败，改用原路径");
                    dex_path.clone()
                }
            }
        } else {
            dex_path.clone()
        };

        tracing::info!(
            dex = %launch_dex.display(),
            uds = %uds_name,
            uid = if try_shell_uid { 2000 } else { 0 },
            "正在启动 Android 采集代理"
        );
        let child = match spawn_agent_process(&launch_dex, &uds_name, try_shell_uid) {
            Ok(mut c) => {
                if let Some(stderr) = c.stderr.take() {
                    std::thread::Builder::new()
                        .name("agent-stderr".into())
                        .spawn(move || {
                            use std::io::BufRead;
                            let reader = std::io::BufReader::new(stderr);
                            for line in reader.lines().map_while(Result::ok) {
                                tracing::info!(target: "openuuyc::android_agent", "{line}");
                            }
                        })
                        .ok();
                }
                c
            }
            Err(error) => {
                *lock(&h.last_error) = Some(format!("{error:#}"));
                tracing::warn!(error = %format!("{error:#}"), "启动 Agent 失败");
                try_shell_uid = !try_shell_uid;
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        *lock(&h.child) = Some(child);

        // 等待 Agent 连回抽象 UDS（最长 4 秒）
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut accepted = None;
        while Instant::now() < deadline && !h.stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    accepted = Some(stream);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    tracing::warn!(%e, "UDS accept 错误");
                    break;
                }
            }
        }

        let Some(stream) = accepted else {
            tracing::warn!(
                uid = if try_shell_uid { 2000 } else { 0 },
                "Agent 在 4s 内未连回，准备切换 UID 重试"
            );
            kill_child(h);
            try_shell_uid = !try_shell_uid;
            h.restarts.fetch_add(1, Ordering::AcqRel);
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };

        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(None);
        let writer = match stream.try_clone() {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(%e, "clone Agent stream 失败");
                kill_child(h);
                continue;
            }
        };
        *lock(&h.writer) = Some(writer);
        *lock(&h.last_error) = None;
        h.connected.store(true, Ordering::Release);
        {
            let (m, _) = &h.video;
            lock(m).closed = false;
        }
        set_keep_awake(super::keepalive::is_enabled());
        // 若连接断开前已有视频采集会话，重连后自动恢复
        if let Some((c, w, hh, fps, br, orient)) = *lock(&h.active_video_cfg) {
            let _ = start_video(c, w, hh, fps, br, orient);
        }

        let _ = read_agent_stream(h, stream);

        h.connected.store(false, Ordering::Release);
        *lock(&h.writer) = None;
        {
            let (m, cv) = &h.video;
            let mut slot = lock(m);
            slot.closed = true;
            cv.notify_all();
        }
        kill_child(h);
        if !h.stop_flag.load(Ordering::Acquire) {
            h.restarts.fetch_add(1, Ordering::AcqRel);
            tracing::warn!("Android 采集代理断开，1.5s 后自动重启");
            std::thread::sleep(Duration::from_millis(1500));
        }
    }
}

fn read_agent_stream(h: &HubInner, mut stream: UnixStream) -> Result<()> {
    let mut header = [0u8; 5];
    let mut buf = Vec::with_capacity(256 * 1024);
    loop {
        stream.read_exact(&mut header)?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let evt = header[4];
        if len > 16 * 1024 * 1024 {
            bail!("Agent 上行帧过大: {len}");
        }
        buf.resize(len, 0);
        if len > 0 {
            stream.read_exact(&mut buf)?;
        }
        match evt {
            EVT_DISPLAY_INFO if len >= 20 => {
                let width = i32::from_be_bytes(buf[0..4].try_into().unwrap()).max(16) as u32;
                let height = i32::from_be_bytes(buf[4..8].try_into().unwrap()).max(16) as u32;
                let rotation = i32::from_be_bytes(buf[8..12].try_into().unwrap()).max(0) as u32;
                let fps = i32::from_be_bytes(buf[12..16].try_into().unwrap()).clamp(15, 144) as u32;
                let hw_caps = u32::from_be_bytes(buf[16..20].try_into().unwrap());
                let snap = DisplaySnapshot {
                    width,
                    height,
                    rotation,
                    fps,
                    hw_caps: if hw_caps == 0 { CAP_H264_HW } else { hw_caps },
                };
                h.display_tx.send_replace(snap);
                tracing::info!(?snap, "收到 Android 显示信息");
            }
            EVT_VIDEO_FRAME if len > 14 => {
                let codec = buf[0];
                let flags = buf[1];
                let keyframe = (flags & 1) != 0;
                let rotation = u16::from((flags >> 1) & 0x03) * 90;
                let width = u16::from_be_bytes([buf[2], buf[3]]) as u32;
                let height = u16::from_be_bytes([buf[4], buf[5]]) as u32;
                let pts_us = i64::from_be_bytes(buf[6..14].try_into().unwrap());
                let data = Arc::new(buf[14..].to_vec());
                h.video_frames.fetch_add(1, Ordering::Relaxed);
                let pkt = EncodedVideoPacket {
                    codec,
                    keyframe,
                    rotation,
                    width,
                    height,
                    pts_us,
                    data,
                    received_at: Instant::now(),
                };
                let (m, cv) = &h.video;
                let mut need_idr = false;
                {
                    let mut slot = lock(m);
                    if pkt.keyframe {
                        // 收到关键帧立即重置等待状态；若队列积压则只保留最新关键帧以压低延迟。
                        if slot.queue.len() >= 16 {
                            slot.queue.clear();
                        }
                        slot.waiting_keyframe = false;
                        slot.queue.push_back(pkt);
                        cv.notify_one();
                    } else if slot.waiting_keyframe {
                        // 等待关键帧期间丢弃所有依赖已失效参考链的 P 帧。
                    } else if slot.queue.len() >= 16 {
                        // 绝不 pop_front() 丢掉队头帧，否则队列内后继 P 帧会集体花屏。
                        slot.waiting_keyframe = true;
                        need_idr = true;
                    } else {
                        slot.queue.push_back(pkt);
                        cv.notify_one();
                    }
                }
                if need_idr {
                    let _ = request_keyframe();
                }
            }
            EVT_AUDIO_PCM if len > 6 => {
                let sr = i32::from_be_bytes(buf[0..4].try_into().unwrap()).max(8000) as u32;
                let ch = buf[4];
                let fmt = buf[5];
                h.audio_blocks.fetch_add(1, Ordering::Relaxed);
                if let Some(cb) = lock(&h.audio_cb).clone() {
                    cb(sr, ch, fmt, &buf[6..]);
                }
            }
            EVT_CLIPBOARD_TEXT => {
                if let Ok(text) = std::str::from_utf8(&buf) {
                    let owned = text.to_owned();
                    *lock(&h.last_clipboard) = owned.clone();
                    if let Some(cb) = lock(&h.clipboard_cb).clone() {
                        cb(owned);
                    }
                }
            }
            EVT_STATUS => {
                if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&buf) {
                    if let Some(uid) = json.get("uid").and_then(|v| v.as_i64()) {
                        h.agent_uid.store(uid as i32, Ordering::Release);
                    }
                    if let Some(pid) = json.get("pid").and_then(|v| v.as_i64()) {
                        h.agent_pid.store(pid as i32, Ordering::Release);
                    }
                    if let Some(off) = json.get("screen_off").and_then(|v| v.as_bool()) {
                        h.screen_off.store(off, Ordering::Release);
                    }
                }
            }
            _ => {}
        }
    }
}

/// 仅供 `capture.rs` 检查 OsStr 路径编码等。
#[allow(dead_code)]
fn _keep_os_str_import(p: &Path) -> &[u8] {
    p.as_os_str().as_bytes()
}
