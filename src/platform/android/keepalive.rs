//! Android 锁屏长保活：
//! 1. 内核 sysfs WakeLock (`/sys/power/wake_lock` / `/sys/power/wake_unlock`)，阻止 SoC 深度休眠；
//! 2. Netlink `NETLINK_ROUTE` 监听 IP/默认路由变更，防抖后递增 `platform::suspend` 期次，
//!    触发 `presence.rs` 立即中止半开信令连接并跳过退避重连；
//! 3. 框架层 PowerManager.PARTIAL_WAKE_LOCK 与 WifiLock 由 `capture-agent.dex` 协同持有。
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const WAKE_LOCK_NAME: &str = "openuuyc_host";
const WAKE_LOCK_PATH: &str = "/sys/power/wake_lock";
const WAKE_UNLOCK_PATH: &str = "/sys/power/wake_unlock";

#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct KeepaliveSnapshot {
    pub enabled: bool,
    pub kernel_wakelock_held: bool,
    pub kernel_wakelock_supported: bool,
    pub netlink_active: bool,
    pub netlink_events: u64,
    pub last_netlink_bump_unix: Option<i64>,
}

struct State {
    enabled: AtomicBool,
    kernel_held: AtomicBool,
    kernel_supported: AtomicBool,
    netlink_active: AtomicBool,
    netlink_events: std::sync::atomic::AtomicU64,
    last_bump_unix: std::sync::atomic::AtomicI64,
}

static STATE: OnceLock<Arc<State>> = OnceLock::new();
static NETLINK_STARTED: AtomicBool = AtomicBool::new(false);

fn state() -> &'static Arc<State> {
    STATE.get_or_init(|| {
        let supported = std::path::Path::new(WAKE_LOCK_PATH).exists();
        Arc::new(State {
            enabled: AtomicBool::new(false),
            kernel_held: AtomicBool::new(false),
            kernel_supported: AtomicBool::new(supported),
            netlink_active: AtomicBool::new(false),
            netlink_events: std::sync::atomic::AtomicU64::new(0),
            last_bump_unix: std::sync::atomic::AtomicI64::new(0),
        })
    })
}

pub(crate) fn snapshot() -> KeepaliveSnapshot {
    let s = state();
    let last = s.last_bump_unix.load(Ordering::Acquire);
    KeepaliveSnapshot {
        enabled: s.enabled.load(Ordering::Acquire),
        kernel_wakelock_held: s.kernel_held.load(Ordering::Acquire),
        kernel_wakelock_supported: s.kernel_supported.load(Ordering::Acquire),
        netlink_active: s.netlink_active.load(Ordering::Acquire),
        netlink_events: s.netlink_events.load(Ordering::Acquire),
        last_netlink_bump_unix: (last > 0).then_some(last),
    }
}

pub(crate) fn is_enabled() -> bool {
    state().enabled.load(Ordering::Acquire)
}

/// 切换强保活：同时更新内核 sysfs WakeLock 和 Java Agent 内的 WakeLock + WifiLock。
pub(crate) fn set_enabled(enabled: bool) {
    let s = state();
    s.enabled.store(enabled, Ordering::Release);
    if enabled {
        let ok = std::fs::write(WAKE_LOCK_PATH, format!("{WAKE_LOCK_NAME}\n")).is_ok();
        s.kernel_held.store(ok, Ordering::Release);
        if ok {
            tracing::info!("已获取内核 sysfs WakeLock ({WAKE_LOCK_NAME})");
        } else if s.kernel_supported.load(Ordering::Acquire) {
            tracing::warn!("写入 {WAKE_LOCK_PATH} 失败");
        }
    } else {
        release_kernel_wakelock();
    }
    super::agent::set_keep_awake(enabled);
}

pub(crate) fn release_kernel_wakelock() {
    let s = state();
    if std::path::Path::new(WAKE_UNLOCK_PATH).exists() {
        let _ = std::fs::write(WAKE_UNLOCK_PATH, format!("{WAKE_LOCK_NAME}\n"));
    }
    s.kernel_held.store(false, Ordering::Release);
}

/// 启动后台 Netlink 监听线程，幂等。
pub(crate) fn start_netlink_monitor() {
    if NETLINK_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("android-netlink".into())
        .spawn(run_netlink_loop);
    if let Err(error) = spawned {
        NETLINK_STARTED.store(false, Ordering::Release);
        tracing::warn!(%error, "无法启动 Android Netlink 网络变化监听线程");
    }
}

fn run_netlink_loop() {
    let s = state();
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        tracing::warn!(
            err = %std::io::Error::last_os_error(),
            "打开 AF_NETLINK socket 失败，退化为仅依赖 TCP keepalive"
        );
        return;
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    // 监听 IPv4/IPv6 地址与默认路由变化（Wi-Fi/蜂窝切换、DHCP 续租换 IP 等）。
    const RTMGRP_IPV4_IFADDR: u32 = 0x10;
    const RTMGRP_IPV6_IFADDR: u32 = 0x100;
    const RTMGRP_IPV4_ROUTE: u32 = 0x40;
    const RTMGRP_IPV6_ROUTE: u32 = 0x400;
    addr.nl_groups =
        RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR | RTMGRP_IPV4_ROUTE | RTMGRP_IPV6_ROUTE;
    let bound = unsafe {
        libc::bind(
            fd,
            (&addr as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if bound < 0 {
        tracing::warn!(
            err = %std::io::Error::last_os_error(),
            "绑定 AF_NETLINK 组播组失败"
        );
        unsafe { libc::close(fd) };
        return;
    }
    // 使用 500ms 读超时实现 800ms 防抖：一次网络切换会连发多条路由/地址消息。
    let tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 500_000,
    };
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    s.netlink_active.store(true, Ordering::Release);
    tracing::info!("Android Netlink 网络变化监听已启动");

    let mut buf = [0u8; 4096];
    let mut pending_since: Option<Instant> = None;
    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n > 0 {
            if is_relevant_netlink_msg(&buf[..n as usize]) {
                pending_since.get_or_insert_with(Instant::now);
            }
        } else if n < 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if raw != libc::EAGAIN && raw != libc::EWOULDBLOCK && raw != libc::EINTR {
                tracing::warn!(%err, "Netlink recv 出错，退出监听线程");
                break;
            }
        }
        if let Some(since) = pending_since
            && since.elapsed() >= Duration::from_millis(800)
        {
            pending_since = None;
            let count = s.netlink_events.fetch_add(1, Ordering::AcqRel) + 1;
            let now_unix = chrono::Utc::now().timestamp();
            s.last_bump_unix.store(now_unix, Ordering::Release);
            tracing::info!(count, "检测到网络地址或路由变化，触发信令重连");
            crate::platform::suspend::bump_epoch("netlink_change");
        }
    }
    s.netlink_active.store(false, Ordering::Release);
    unsafe { libc::close(fd) };
}

fn is_relevant_netlink_msg(mut data: &[u8]) -> bool {
    const RTM_NEWROUTE: u16 = 24;
    const RTM_DELROUTE: u16 = 25;
    const RTM_NEWADDR: u16 = 20;
    const RTM_DELADDR: u16 = 21;
    while data.len() >= 16 {
        let nlmsg_len = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let nlmsg_type = u16::from_ne_bytes([data[4], data[5]]);
        if matches!(
            nlmsg_type,
            RTM_NEWADDR | RTM_DELADDR | RTM_NEWROUTE | RTM_DELROUTE
        ) {
            return true;
        }
        let aligned = (nlmsg_len + 3) & !3;
        if aligned == 0 || aligned > data.len() {
            break;
        }
        data = &data[aligned..];
    }
    false
}
